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

Field types: `requestId` string (a UUID; the gateway sends it lower-case; the
Mac echoes it byte for byte), `model` string, `language` string (`auto` or a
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
| `invalid_request` | `requestId` is not a UUID |
| `unsupported_model` | `model` is not `whisper-large-v3-turbo` |
| `unsupported_language` | `language` is neither `auto` nor a 2-3 letter code Whisper knows |
| `too_large` | `pcm` decodes (or would decode) to more than 960,000 bytes |
| `invalid_audio` | `pcm` is not base64, is empty, or has an odd byte count |
| `model_unavailable` | the Whisper model is not loaded on this Mac |
| `busy` | another audio job is running (one at a time) |
| `cancelled` | reply to `audioCancel` for the running job |
| `encryption_required` | an `audioRequest` arrived on an unencrypted relay session |
| `internal` | the runner failed |

`audioCancel` for a request id that is not running (finished, unknown, or
another peer's) is ignored: no reply.

## 2. How the messages travel (the existing relay session, no new route)

1. The gateway opens a relay session to the Mac as today (`relayOpen`, the Mac
   answers `relayReady`).
2. The gateway starts Teale's Noise handshake on that session
   (`Noise_IK_25519_ChaChaPoly_BLAKE2s`, `mac-app/Sources/WANKit/Noise/`): the
   first `relayData.data` is `0x01 ‖ message1`. The responder static key is
   the Mac's key-agreement key (its `wgPublicKey`).
3. The Mac completes the handshake and AUTHENTICATES the initiator: the static
   key revealed in message 1 must be the `wgPublicKey` the relay registry
   lists for the initiating node ID, or a key in the Mac's configured trust
   list (`TEALE_RELAY_TRUSTED_WG_KEYS`, comma-separated 64-hex X25519 public
   keys, or the user default `teale.relay.trustedWGKeys`). Otherwise it sends
   nothing and closes the session.
4. The Mac replies `0x02 ‖ message2`; the session is now encrypted.
5. If the Whisper model is loaded, the Mac's FIRST encrypted message is
   `audioHello`. If the model loads later, the Mac sends `audioHello` on each
   encrypted session then.
6. Every later `relayData.data` in either direction is ONE encrypted JSON
   object: `[8-byte little-endian counter][ChaCha20-Poly1305 ciphertext + 16-byte tag]`,
   empty associated data (`NoiseSession.encrypt`). No length prefix.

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

## 3. Proof

(filled in below as each step runs)
