# audio.transcribe.v1 on the Mac app: wire format and proof

## 1. The exact JSON the Swift code encodes

Each audio message is one `ClusterMessage` case. The case's associated values
are **labeled**, so Swift's synthesized `Codable` writes the fields directly
under the case key, with **no `_0` wrapper**. Byte-exact output of
`JSONEncoder` with `.sortedKeys` (asserted in
`mac-app/Tests/WANKitTests/AudioTranscribeTests.swift`,
`testEncodeEveryAudioMessageExactly`):

```json
{"audioHello":{"capability":"audio.transcribe.v1","languages":["pt","en"],"maxCost":0,"model":"whisper-large-v3-turbo"}}
{"audioRequest":{"language":"auto","model":"whisper-large-v3-turbo","pcm":"AQD/fw==","requestId":"6f9619ff-8b86-d011-b42d-00c04fc964ff"}}
{"audioResult":{"language":"pt","requestId":"6f9619ff-8b86-d011-b42d-00c04fc964ff","text":"olá"}}
{"audioError":{"code":"busy","requestId":"6f9619ff-8b86-d011-b42d-00c04fc964ff"}}
{"audioCancel":{"requestId":"6f9619ff-8b86-d011-b42d-00c04fc964ff"}}
```

What the WAN transports actually send (plain `JSONEncoder()`, as for every other
`ClusterMessage`): the same JSON objects. Two harmless differences: the key
order is not fixed, and `/` inside strings is written `\/` (valid JSON; serde
reads it as `/`). From the test run:

```
WIRE {"audioHello":{"capability":"audio.transcribe.v1","model":"whisper-large-v3-turbo","maxCost":0,"languages":["pt","en"]}}
WIRE {"audioRequest":{"pcm":"AQD\/fw==","model":"whisper-large-v3-turbo","language":"auto","requestId":"6f9619ff-8b86-d011-b42d-00c04fc964ff"}}
WIRE {"audioResult":{"language":"pt","text":"olá","requestId":"6f9619ff-8b86-d011-b42d-00c04fc964ff"}}
WIRE {"audioError":{"requestId":"6f9619ff-8b86-d011-b42d-00c04fc964ff","code":"busy"}}
WIRE {"audioCancel":{"requestId":"6f9619ff-8b86-d011-b42d-00c04fc964ff"}}
```

Field types: `requestId` string (a canonical lower-case UUID; any other form
is refused with `invalid_request_id`; the Mac echoes it byte for byte), `model` string, `language` string (`auto` or a
code), `pcm` string (standard base64 with padding), `text` string, `code`
string, `capability` string, `languages` array of strings, `maxCost` integer.

Decoding on the Mac accepts the flat form above and, as a tolerance, the same
payload wrapped in `_0` (`{"audioRequest":{"_0":{...}}}`), which is how the
Rust `ClusterMessage::to_value` wraps the older cases. Prefer the flat form.

`pcm`: mono, 16 kHz, signed 16-bit little-endian PCM; 1 to 960,000 decoded
bytes, even count.

### Error codes (`audioError.code`)

| code | when |
|---|---|
| `invalid_request_id` | `requestId` is not a UUID in canonical lower-case form (the reply carries it lower-cased) |
| `unsupported_model` | `model` is not `whisper-large-v3-turbo` |
| `unsupported_language` | `language` is neither `auto` nor a 2-3 letter code Whisper knows |
| `too_large` | `pcm` decodes (or would decode) to more than 960,000 bytes |
| `invalid_audio` | `pcm` is not base64, is empty, or has an odd byte count |
| `model_unavailable` | the Whisper model is not loaded on this Mac |
| `busy` | another audio job is running (one at a time) |
| `cancelled` | reply to `audioCancel` for the running job |
| `encryption_required` | an `audioRequest` arrived on an unencrypted relay session |
| `not_authorized` | an `audioRequest` arrived on a session the trusted gateway did not open and authenticate (a direct link, another peer) |
| `timeout` | the job ran past 120 s; it was cancelled (the slot frees when the runner has returned) |
| `internal` | the runner failed |

`audioCancel` for a request id that is not running (finished, unknown, or
another peer's) is ignored: no reply.

## 2. How the messages travel (the existing relay session, no new route)

1. The gateway opens a relay session to the Mac as today (`relayOpen`, the Mac
   answers `relayReady`).
2. The gateway starts Teale's Noise handshake on that session
   (`Noise_IK_25519_ChaChaPoly_BLAKE2s`, `mac-app/Sources/WANKit/Noise/`): the
   first `relayData.data` is `0x01 ‖ message1`. The responder static key is
   the Mac's key-agreement key: the `wgPublicKey` the Mac already publishes in
   its relay `register`.
3. The Mac completes the handshake and AUTHENTICATES the initiator: the static
   key revealed in message 1 must be in the Mac's configured trust list
   (`TEALE_RELAY_TRUSTED_WG_KEYS`, comma-separated 64-hex X25519 public keys,
   or the user default `teale.relay.trustedWGKeys`): the gateway's Noise key.
   Otherwise it sends no reply and the session stays as it was (unencrypted,
   no audio).
4. The Mac replies `0x02 ‖ message2`; the session is now encrypted. While the
   handshake runs, the Mac's other sends on that session wait, and a second
   initiation is dropped.
5. If the Whisper model is loaded, the Mac's FIRST encrypted message is
   `audioHello` (sent inside the handshake, before any waiting send). If the
   model loads later, the Mac sends `audioHello` on each authenticated session
   then.
6. Every later `relayData.data` in either direction is ONE encrypted JSON
   object: `[8-byte little-endian counter][ChaCha20-Poly1305 ciphertext + 16-byte tag]`,
   empty associated data (`NoiseSession.encrypt`). No length prefix.

The Mac subscribes the session's listener BEFORE the handshake can send
`audioHello`, and a session keeps messages that arrive before any listener
(up to 16) for its first one: a request sent right after `audioHello` is
never lost.

One job at a time, strictly: the runner stays owned by its request until it
has returned, also after `audioCancel`, a disconnect or a timeout (a request
meanwhile gets `busy`); each request gets exactly one reply.

Audio is served ONLY on such a session (the gateway's key, the gateway's
handshake). On a direct link or any other session an `audioRequest` gets
`not_authorized` and never reaches Whisper.

The Mac keeps one relay session per node (existing behaviour): a new
`relayOpen` from the gateway with another session id ends the old session,
and a job running on it stops without a reply (there is nowhere to send one).
Send the next audio job after the previous result, or on the same session.

An established session never re-handshakes (a Noise_IK message 1 can be
replayed); a stray `0x01` is dropped like any undecryptable packet, and a
gateway that lost its keys opens a fresh session.

The Rust node already carries a Noise implementation (`node/src/pin/noise.rs`).

### The two fixes in `RelayPeerConnection.swift`

- (a) Audio on the legacy unencrypted relay path is refused: an audio message
  that arrives before (or without) the Noise handshake is never delivered to
  the WAN manager, so it never reaches Whisper; an `audioRequest` gets
  `audioError` `encryption_required`. The Mac never sends an audio message on an
  unencrypted session either. Non-audio legacy plaintext traffic is unchanged.
- (b) A decode failure logs only the byte count and the error kind
  (`DecodingError.keyNotFound` and so on), on both the encrypted and the
  plaintext path; never any preview of the (decrypted) bytes.

### The advertisement

- `audioHello` as above, on the encrypted session, only while the model is loaded.
- Additive optional field `audioCapabilities` (omitted when not serving) in the
  same two places `loadedModels` is advertised: the relay registration
  `NodeCapabilities` and the WAN `HeartbeatPayload`:

```
"audioCapabilities":[{"capability":"audio.transcribe.v1","languages":["pt","en"],"model":"whisper-large-v3-turbo"}]
```

Rust structs without the field ignore it (no `deny_unknown_fields`).

## 3. Proof (all local; no relay, no gateway, no live traffic)

Machine: Apple M3 Ultra, macOS 27.0, Xcode 27.2, Swift 6.4.2. Commands run in
`mac-app/`. `$SCRATCH` is a scratch folder outside the repository.

### 3.1 Runner choice

WhisperKit (argmaxinc), pinned `.upToNextMinor(from: "0.14.1")`: it runs
Whisper large-v3-turbo on Core ML inside the app's own process, it built and
loaded here first try, and 0.14.x depends on swift-transformers 0.1.x, so the
app's existing pins (swift-transformers 0.1.24, swift-argument-parser 1.4.0)
stay as they are. WhisperKit 1.x would have forced swift-transformers down to
0.1.15 and argument-parser up to 1.8.2. mlx-swift has no Whisper model;
writing one was not possible in the time.

### 3.2 Build

The default build system cannot build the app on this Mac, before or after
this change: mlx-swift's Metal shaders need Xcode's Metal Toolchain
component, which is not installed here (nothing was installed for this work).

```
$ swift build --product Teale            # at the base commit, before any change
error: error: cannot execute tool 'metal' due to missing Metal Toolchain; use: xcodebuild -downloadComponent MetalToolchain
error: Build failed
```

The native build system skips the Metal compile (as `mac-app/CLAUDE.md`
notes for SwiftPM) and builds the whole package, the `Teale` app target and
every test target:

```
$ swift build --build-system native --build-tests
...
exit 0
```

### 3.3 Unit tests

```
$ swift test --build-system native --filter 'AudioTranscribeTests|RelayAudioSessionTests|WhisperRunnerTests'
AudioTranscribeTests.testAdvertFieldsEncodeOnlyWhenServing passed
AudioTranscribeTests.testCancelFromAnotherPeerOrUnknownIdIsIgnored passed
AudioTranscribeTests.testCancelStopsJobAndRepliesCancelled passed
AudioTranscribeTests.testDecodeAudioMessageWrappedInUnderscoreZero passed
AudioTranscribeTests.testDecodeEveryAudioMessage passed
AudioTranscribeTests.testDecodeWireDoesNotChangeOtherMessages passed
AudioTranscribeTests.testDisconnectMatchesTheJobsConnection passed
AudioTranscribeTests.testDisconnectStopsJobWithoutReply passed
AudioTranscribeTests.testEncodeEveryAudioMessageExactly passed
AudioTranscribeTests.testJobTimeoutFreesTheSlot passed
AudioTranscribeTests.testLimits passed
AudioTranscribeTests.testLogsCarryNoAudioOrTranscript passed
AudioTranscribeTests.testRefusalsReplyWithAudioError passed
AudioTranscribeTests.testRequestReturnsResultWithSameRequestId passed
AudioTranscribeTests.testSecondRequestWhileRunningIsBusy passed
AudioTranscribeTests.testTrustedRelayKeysComeFromConfiguration passed
AudioTranscribeTests.testWANManagerAdvertisesOnlyWhileReceiverInstalled passed
AudioTranscribeTests.testWANManagerWithoutModelRepliesModelUnavailable passed
RelayAudioSessionTests.testAudioOnUnauthenticatedSessionNeverRuns passed
RelayAudioSessionTests.testAudioOnUnencryptedPathIsRefused passed
RelayAudioSessionTests.testClosedSessionIsReleased passed
RelayAudioSessionTests.testDecodeFailureLogsNoPreview passed
RelayAudioSessionTests.testFullSizeSegmentOverEncryptedSession passed
RelayAudioSessionTests.testGatewayHandshakeThenAudioHelloThenEncryptedJob passed
RelayAudioSessionTests.testSendsWaitForTheResponderHandshake passed
RelayAudioSessionTests.testStrayHandshakePacketDoesNotBreakEstablishedSession passed
RelayAudioSessionTests.testUntrustedInitiatorIsRefused passed
WhisperRunnerTests.testConfigurationIsOffUnlessSwitchedOn passed
WhisperRunnerTests.testConfigurationReadsEnvironment passed
WhisperRunnerTests.testFloatSamplesFromPCM16LE passed
WhisperRunnerTests.testUnloadedRunnerRefusesWithModelUnavailable passed
FULLSIZE pcm_bytes=960000 request_json_bytes=1300129 encrypted_bytes=1300153 relay_frame_bytes=1760761
```

What they cover: the exact JSON of every message (encode, decode, and the
`_0`-wrapped decode); the limits (960,000 bytes accepted; 960,002 bytes
`too_large`; odd byte counts 3 and 959,999, empty, bad and truncated base64
`invalid_audio`; wrong model `unsupported_model`; non-UUID id
`invalid_request`; `pt-BR` `unsupported_language`); result with the same
request id; busy; cancel (reply `cancelled`, job stops, no result after);
cancel from another peer or for an unknown id ignored; disconnect (job stops,
nothing sent; only the job's own connection stops it); a job that never
returns times out (`timeout`) and frees the slot; logs never carry the
audio, base64 or transcript; no model loaded gives `model_unavailable`; the
advert appears only while a receiver is installed; trusted keys come from
configuration.

The relay-session tests drive `RelayPeerConnection` with a local Noise_IK
initiator standing in for the gateway, with throwaway `WANNodeIdentity` keys
made at test time (nothing committed): handshake, then `audioHello` as the
first encrypted message, then an encrypted `audioRequest` answered by an
encrypted `audioResult`; an untrusted initiator key gets no reply and the
session is left as it was; a send issued during the handshake leaves
encrypted, after `audioHello`; audio on an unauthenticated session never
runs; a closed session is released (no reference cycle); audio on the
plaintext path is refused with
`encryption_required` and never delivered, while non-audio plaintext still is;
the Mac never sends audio unencrypted; decode failures on both paths log only
the length and the error kind; a stray or replayed `0x01` on an established
session does not break it; a full 960,000-byte segment crosses the encrypted
session (its relay frame is 1,760,761 bytes: over URLSession's 1 MiB default,
which is why `RelayClient` now sets `maximumMessageSize` to 4 MiB).

Whole package, to check nothing else moved:

```
$ swift test --build-system native
	 Executed 238 tests, with 4 tests skipped and 0 failures (0 unexpected) in 3.363 (3.383) seconds
```

(The 4 skipped are the real-model tests of 3.6, which need the environment below.)

### 3.4 The synthetic Brazilian Portuguese clips (macOS voices, nothing real)

```
$ say -v Luciana -o luciana.aiff "Bom dia! Eu gostaria de saber o horário de funcionamento da loja amanhã. Muito obrigado."
$ afconvert -f WAVE -d LEI16@16000 -c 1 luciana.aiff luciana-16k.wav
$ <copy the WAV data chunk to a raw file>      # a 30-line helper on the dev Mac, not part of the app
format tag=1 channels=1 rate=16000 bits=16 bytes=201456 seconds=6.30
$ shasum -a 256 luciana-16k-s16le.raw
2f829a70c18b6df216e7a634dda84b24aa1d8ba7d3fe072633682613f5cfc27d  luciana-16k-s16le.raw

$ say -v Luciana -o long.aiff "Olá, boa tarde. Estou mandando esta mensagem de voz para confirmar o pedido de amanhã. Precisamos de vinte caixas de papel, dez canetas azuis e três pastas de arquivo. A entrega pode ser feita depois das duas horas da tarde, no endereço de sempre. Se houver algum problema com o estoque, por favor me avise ainda hoje. Também gostaria de saber se o pagamento pode ser feito por transferência bancária. Muito obrigado pela atenção e tenha um ótimo dia."
$ afconvert -f WAVE -d LEI16@16000 -c 1 long.aiff long-16k.wav
format tag=1 channels=1 rate=16000 bits=16 bytes=1006034 seconds=31.44
$ head -c 960000 long-16k-s16le.raw > long-30s-s16le.raw     # exactly the 960,000-byte limit, 30.00 s
$ shasum -a 256 long-30s-s16le.raw
af3d9928120c4e372ad9d2f0846357d36a69bba555412aa0f16f45b7fccf3aa1  long-30s-s16le.raw
```

### 3.5 Model weights

`huggingface.co/argmaxinc/whisperkit-coreml`, folder
`openai_whisper-large-v3-v20240930_turbo`: 24 files, 1,638,464,446 bytes
(AudioEncoder 1.27 GB, TextDecoder 344 MB, the rest small). WhisperKit also
fetches the tokenizer files of `openai/whisper-large-v3` (a few MB) into its
download base on first load. Here the folder was pre-staged (48 s download)
and passed as `TEALE_WHISPER_MODEL_FOLDER`.

### 3.6 End to end through the receiver's handler, real model

```
$ env TEALE_AUDIO_E2E_PCM=$SCRATCH/luciana-16k-s16le.raw \
      TEALE_AUDIO_E2E_PCM_LONG=$SCRATCH/long-30s-s16le.raw \
      TEALE_WHISPER_MODEL_FOLDER=$SCRATCH/models/argmaxinc/whisperkit-coreml/openai_whisper-large-v3-v20240930_turbo \
      TEALE_WHISPER_DOWNLOAD_BASE=$SCRATCH \
      swift test --build-system native --filter WhisperEndToEndTests
Test Case '-[WhisperRunnerTests.WhisperEndToEndTests testCancelRealJob]' passed (2.227 seconds).
Test Case '-[WhisperRunnerTests.WhisperEndToEndTests testDisconnectRealJob]' passed (1.026 seconds).
Test Case '-[WhisperRunnerTests.WhisperEndToEndTests testFullSizeSegment]' passed (5.755 seconds).
Test Case '-[WhisperRunnerTests.WhisperEndToEndTests testPortugueseClipEndToEndOverEncryptedRelaySession]' passed (1.201 seconds).
	 Executed 4 tests, with 0 failures (0 unexpected) in 10.209 (10.209) seconds
E2E model load: 1004 ms (variant openai_whisper-large-v3-v20240930_turbo, compute gpu)
[WAN] relay session 84E4B6B0 with 0472f2405754c6b3... encrypted (Noise_IK responder)
[WAN] sent audioHello on session 84E4B6B0
E2E first encrypted message from the Mac: {"audioHello":{"model":"whisper-large-v3-turbo","capability":"audio.transcribe.v1","maxCost":0,"languages":["pt","en"]}}
[Audio] requestId=b8bb1483-0c80-49b0-b64c-8652b17b1689 bytes=201456 code=started
[Audio] requestId=b8bb1483-0c80-49b0-b64c-8652b17b1689 bytes=201456 duration_ms=597 code=ok language=pt
E2E request pcm_bytes=201456 audio_s=6.30 request_json_bytes=292475 encrypted_bytes=292499
E2E audioResult in 648 ms (realtime factor 0.103)
E2E reply JSON: {"audioResult":{"requestId":"b8bb1483-0c80-49b0-b64c-8652b17b1689","text":"Bom dia. Eu gostaria de saber o horário de funcionamento da loja amanhã. Muito obrigado.","language":"pt"}}
E2E language=pt given: audioResult in 544 ms
[Audio] requestId=f0deeb90-c22c-4a5e-a2c5-ee5c38b2b533 bytes=960000 duration_ms=5726 code=ok language=pt
E2E full-size pcm_bytes=960000 audio_s=30.00: audioResult in 5752 ms (realtime factor 0.192)
E2E full-size language=pt text=Olá, boa tarde. Estou mandando esta mensagem de voz para confirmar o pedido de amanhã. Precisamos de 20 caixas de papel, 10 canetas azuis e 3 pastas de arquivo. A entrega pode ser feita depois das 2 horas da tarde, no endereço de sempre. Se houver algum problema com o estoque, por favor me avise ainda hoje. Também gostaria de saber se o pagamento pode ser feito por transferência bancária.
[Audio] requestId=8bc527cc-1b84-48ef-bc67-f8f9fe914bef bytes=201456 code=started
[Audio] requestId=73fd2241-8429-4aed-ac3f-c1170cc88a90 bytes=201456 duration_ms=0 code=busy running=8bc527cc-1b84-48ef-bc67-f8f9fe914bef
[Audio] requestId=8bc527cc-1b84-48ef-bc67-f8f9fe914bef bytes=201456 code=cancelled reason=audioCancel
[Audio] requestId=8bc527cc-1b84-48ef-bc67-f8f9fe914bef bytes=201456 duration_ms=9 code=stopped
E2E cancel: busy for the second request; audioError cancelled; job stopped and slot free 170 ms after audioCancel
[Audio] requestId=9aeb00f5-34c9-41c6-8bfb-870b8bd78749 bytes=201456 code=cancelled reason=disconnect
E2E disconnect: job stopped 1025 ms after the peer left; nothing sent
```

The main test runs the whole Mac path on one relay session: a local Noise_IK
initiator with throwaway keys stands in for the gateway; the Mac
authenticates its key (configured as trusted for the test), replies, sends
`audioHello`; the gateway stand-in sends the clip as an encrypted
`audioRequest` (lower-case UUID); `WANManager.handleAudioMessage(_:on:fromPeer:)`
(the same function `handleMessage` calls) routes it to the receiver and the
WhisperKit runner; the `audioResult` comes back encrypted. The transcript
holds every spoken word and the detected language is `pt`. (The 30 s clip's
last 1.44 s, "Muito obrigado pela atenção e tenha um ótimo dia", were cut by
the 960,000-byte trim.)

Timings: the very first load on this Mac compiled the Core ML models in
22.5 s (macOS caches that); later loads 1.0 to 4.5 s, including a one-second
warm-up inference the runner does before it advertises (without it the first
request paid ~7 s). Warm: 6.3 s of speech in 0.55 to 0.75 s; 30 s in 5.8 to
6.4 s (several runs).

## 4. Rollout on a supply Mac

1. Build the app from this branch as usual (SwiftPM resolves WhisperKit 0.14.1;
   `Package.resolved` gains that one pin).
2. Switch it on: `defaults write com.teale.app teale.audioTranscribe.enabled -bool YES`
   (or `TEALE_AUDIO_TRANSCRIBE=1` in the app's environment).
3. Weights: on first start the app downloads the 1.64 GB model into
   `~/Library/Application Support/Teale/whisperkit/` (plus the tokenizer), then
   loads it (first load ~20 s of Core ML compile, then cached), warms up, and
   only then advertises. To pre-stage instead, copy the folder and set
   `TEALE_WHISPER_MODEL_FOLDER`. Optional `TEALE_WHISPER_COMPUTE=ane` runs it
   on the Neural Engine instead of the GPU.
4. Trust the gateway's Noise key on each Mac: `defaults write com.teale.app
   teale.relay.trustedWGKeys <64-hex X25519 public key>` (or
   `TEALE_RELAY_TRUSTED_WG_KEYS`; comma-separated for several gateways).
   Without it the Mac answers no handshake and serves no audio.
5. Gateway side: open the relay session as today, send `0x01 ‖ message1`, wait
   for `0x02 ‖ message2`, read `audioHello`, then send one encrypted
   `audioRequest` at a time.

## 5. Independent read before READY

A separate reviewer read the first two commits (code only). Its findings and
what changed in `2518ce6`:

1. Audio was servable on direct links, and the relay check accepted any node
   whose registered key matched its own node ID. Now audio is served only on
   a relay session the configured gateway key opened; otherwise
   `not_authorized`.
2. `AppState.initializeAsync` runs at app start and on every window open, so
   the Whisper loader ran twice. It now runs once; the receiver state in
   `WANManager` is behind a lock.
3. A new relay session from the same node ends the old one and its job
   (existing one-session-per-node behaviour): documented in section 2, not
   changed.
4. The responder hook captured the connection strongly (a cycle per session).
   It now captures weakly and the hooks are cleared on close; a test checks
   the session is released.
5. A send during the responder handshake could leave in plaintext and a
   second initiation could race. Sends now wait for the handshake, a second
   initiation is dropped, and `audioHello` is sent inside the handshake.
6. A failed key check closed the whole session. It now just sends no reply.

Also added: a 120 s job timeout, so a runner that never returns cannot hold
the one-job slot.

## 6. Round 2 (Codex read r1 at da58681e: BLOCK, 2 MAJOR, 2 MINOR, 1 NOTE)

Fixed in 055c0ed. The read's repros are `Tests/WANKitTests/AudioRound2Tests.swift`;
the same file run in a checkout of da58681e and at 055c0ed:

```
at da58681e: swift test --build-system native --filter AudioRound2Tests
Test Case '-[WANKitTests.AudioRound2Tests testAudioTestsPrintNoPayloads]' failed
Test Case '-[WANKitTests.AudioRound2Tests testFirstRequestAfterHelloBeforeListenerIsDelivered]' failed
Test Case '-[WANKitTests.AudioRound2Tests testTimedOutRunnerKeepsTheSlotAndRetryIsNotErased]' failed
Test Case '-[WANKitTests.AudioRound2Tests testUpperCaseRequestIdIsRefusedInLowerCase]' failed
	 Executed 4 tests, with 24 failures (0 unexpected)

at 055c0ed:
Test Case '-[WANKitTests.AudioRound2Tests testAudioTestsPrintNoPayloads]' passed
Test Case '-[WANKitTests.AudioRound2Tests testFirstRequestAfterHelloBeforeListenerIsDelivered]' passed
Test Case '-[WANKitTests.AudioRound2Tests testTimedOutRunnerKeepsTheSlotAndRetryIsNotErased]' passed
Test Case '-[WANKitTests.AudioRound2Tests testUpperCaseRequestIdIsRefusedInLowerCase]' passed
```

1. MAJOR, first request after audioHello lost: listener subscribed before the
   responder is configured; pre-listener messages kept for the first
   subscriber. Test: testFirstRequestAfterHelloBeforeListenerIsDelivered.
2. MAJOR, timeout and retry: completions matched by an internal attempt
   number; the runner stays owned until it returns; one reply per attempt.
   Test: testTimedOutRunnerKeepsTheSlotAndRetryIsNotErased.
3. MINOR, request id case: refused with `invalid_request_id`, echoed
   lower-cased (an off-spec sender learns on its first request; nothing the
   Mac sends is upper-case). Test: testUpperCaseRequestIdIsRefusedInLowerCase.
4. MINOR, payload prints in tests: removed, also from assertion messages.
   Test: testAudioTestsPrintNoPayloads.
5. NOTE: the lock in `setAudioReceiver` moved into a synchronous helper; the
   two "unavailable from asynchronous contexts" warnings of da58681e are gone.

At 055c0ed: `swift build --build-system native` exit 0; `swift test
--build-system native` 242 tests, 4 skipped (the real-model ones), 0
failures; the real-model suite 4 of 4: model load 3.6 s, 6.3 s clip in
0.69 s (language pt, 15 words), 30 s segment in 6.0 s (pt, 70 words),
cancel frees the slot in 36 ms, disconnect stops the job in 1.0 s.
