# Trusted audio supplier failover

The gateway can try a second enrolled supplier when a PIN requester's preferred supplier is unavailable. The route applies only to free `audio.transcribe.v1` requests for `teale/audio-auto`. Chat, public discovery and paid providers cannot supply a replacement.

## Configure a grant

Keep the existing `TEALE_AUDIO_PILOT` JSON. Its supplier ID and exchange public key form the primary for every route. Its pilot credential has the existing expiry and can use only that primary, with one active pilot note. Set an ordered `fallback_suppliers` array on each requester that may send audio to additional suppliers in `TEALE_AUDIO_PIN`. Omitting the array gives that requester the primary alone. Adding a supplier to the PIN or to a different requester's array does not authorize this grant to use it.

This example uses synthetic identifiers, a placeholder verifier and a placeholder public key. Replace them with the requester's existing SHA-256 grant verifier and the exact device IDs and exchange public keys from trusted enrollment. Keep the private gateway identity and bearer credentials in their existing secret storage.

```json
{
  "pin_id": "00000000-0000-4000-8000-000000000001",
  "per_supplier_limit": 1,
  "requesters": [
    {
      "device_id": "3333333333333333333333333333333333333333333333333333333333333333",
      "grant_sha256": "4444444444444444444444444444444444444444444444444444444444444444",
      "fallback_suppliers": [
        {
          "supplier_id": "5555555555555555555555555555555555555555555555555555555555555555",
          "supplier_public_hex": "6666666666666666666666666666666666666666666666666666666666666666"
        }
      ]
    }
  ]
}
```

Use at most four distinct suppliers across the PIN, including the primary. A route can list up to three distinct backups. Use lowercase 64-character hex for backup IDs and keys. A device must have one key across all routes. Requesters and suppliers must be distinct devices. Duplicate verifiers, unknown fields, duplicate route entries, reused supplier keys and invalid limits disable audio at startup.

The gateway checks that the requester is an active client in the configured PIN with model serving and exit sharing disabled. Each candidate must be an active serving device in that same PIN with the exact configured exchange key. The relay advert supplies capability and health information. The Noise session authenticates the configured key.

## Capacity and failure handling

Each speech segment starts at the primary and visits eligible backups in their configured order. The gateway runs one attempt at a time. It skips an ineligible pair before selection. After selection it checks the exact pair before sending PCM, while waiting, and before accepting a result. Loss of the selected authorization aborts the note. If no configured pair is authorized, the request is denied.

The gateway admits at most 32 simultaneous Whisper notes across all grants, including uploads and decoder cleanup, and at most 32 explicit Mandarin notes. The pilot keeps its own limit of one note. Active relay sessions stay capped at one per supplier, across services, and per service at two when that service's routes reach more than one supplier, else at one. `per_supplier_limit` defaults to 1 and must be 1. The Mac receiver replaces its existing session when the same gateway opens another. The pool can accommodate a higher limit once receivers support concurrent sessions from one gateway. A pilot note, or a note over 4 MiB, is admitted at once or refused with HTTP 503; a smaller note of a PIN requester can wait its turn (below). Because a note holds its whole upload (up to 64 MiB) in memory, at most two notes over 4 MiB are in progress for each counter (the Whisper counter, or the explicit Mandarin counter), pilot notes included, and a third is refused at once with HTTP 503 `unavailable`, before its body is read. An exhausted route returns HTTP 503.

A segment that is about to be asked at a supplier whose session another segment holds, or whose service is at its session cap, waits for a turn instead of moving on. Turns are given first come, first served. The segment takes the first supplier in route order whose turn is free. When none is free, it takes the first that becomes free. It keeps its turn while it asks the same supplier again and gives it back before it waits for another one, so it never holds one supplier while it waits for another. A wait does not count toward the segment's 60 seconds, or the Qwen step's 30. Each wait ends after 120 seconds at most. The ask then ends as an ask at a busy supplier did before turns: a Whisper segment fails with HTTP 503 and a Qwen step gives way to Whisper. Anything that ends a segment also ends its wait: caller loss, grant or pair revocation, the note deadline, or the judge dropping the Qwen ask. A segment that leaves the line never takes a turn. A supplier that does not advertise the service, or that the scheduler's load check refuses, is still skipped at once. An authenticated `busy` reply still advances the route at once. A note logs `audio note: waited for a Mac` at info the first time one of its segments waits. A wait that ends after 120 seconds logs `audio window: no turn` at warn. Both messages have fixed text and no fields.

### A note that finds no free slot waits its turn

Every note first tries for a slot at once; a note that gets one is handled as before. A PIN requester's note of at most 4 MiB (`content-length`) that finds no free slot takes a place in a short line instead of being refused: at most 8 notes wait for one counter (the Whisper counter, or the explicit Mandarin counter), and at most 2 of them belong to one grant. It reads its whole upload into memory with the usual checks, then waits for the slot, first come, first served; a slot that is given back goes to the first note in line before any newcomer can take it. From its arrival to its slot, upload included, a note waits at most 30 seconds, and then gets HTTP 503 `unavailable`. While it waits, revocation, `SIGUSR1`, the end of its membership and the caller leaving end it as they end an admitted note, and give its place back at once. The note's overall deadline counts from its arrival. The line gives order, not capacity: the notes in progress are still at most the 32 above. A pilot note, a larger note, or a note that finds the line full is refused at once, as before.

Three static lines count the line: `audio note: waited` at info (a note that did not get its slot at once and later got it), `audio note: line full` at warn (refused because the line, or the box's share of it, was full, because a note too large to wait found no free slot, or because two notes over 4 MiB were already in progress), and `audio note: wait ended` at warn (30 seconds passed). The pilot logs none of them, except `audio note: line full` when its note over 4 MiB finds two already in progress.

All attempts for one segment share 60 seconds. If another candidate follows, connection and handshake setup get at most five seconds. The last candidate gets the remaining time. The existing overall note deadline still applies. Offline suppliers, failed relay opens and setup timeouts, all before any audio is sent, advance the route. After the audio is sent, an authenticated, matching `busy` refusal advances the route; the receiver sends it before it starts transcription. A request lost in flight is resent once, as described below. An empty result can start another ask. These outcomes end the segment: a failed handshake or a supplier that rejects the gateway's key, a hello that is invalid or not free, invalid input, any other supplier error, and the segment's own deadline. Caller loss or revocation drops the active session and sends best-effort cancellation for outstanding work.

The gateway requests automatic transcription in any language the model detects. The answer's `language` is the detected code from the first segment with speech, or `null` if the note has no speech.

The gateway turns each carriage return, line feed, tab, line separator and paragraph separator into one space. It keeps a zero-width joiner or non-joiner only when the characters immediately before and after it are both alphanumeric. It drops joiners elsewhere and all other control and format characters. When it drops one or more of these characters from a window, it logs `audio transcript: invisible characters removed` once, with no fields.

The gateway trims whitespace at both ends of each window. A window left empty contributes neither text nor a language. The gateway joins the remaining windows in order with one space, except in a PIN that lists `qwen_suppliers` (below). The limits are 16,768 bytes per window before cleaning and 1,048,576 bytes for the joined note.

Only one result per segment enters the note, in segment order. A later terminal failure discards partial text. A new HTTP submission is a new note. The gateway and relay remain shared availability dependencies.

For a supplier refusal that maps to HTTP 422, the gateway logs only the structured error code on `audio job refused by supplier` and emits one static `audio rejected: supplier reply` line. Invalid setup replies also use that static line. A nonblank result must carry a code of two or three lowercase ASCII letters. A malformed code produces HTTP 422 and the fieldless line `audio rejected: language`. Local request encoding, window validation, container validation and decoder exit failures have their own static lines. HTTP framing errors need no static line. The transcript aggregation guard can log `audio rejected: transcript` on HTTP 503.

## Resend after a request lost in flight

A resend is one more dispatch of the same audio window, at most once per window. It happens only when the gateway has sent the window's audio and then lost the request without an authenticated final reply: the relay session failed or closed, the supplier left or withdrew its audio advert, the reply could not be authenticated or decoded, or the attempt ran out of its own time. The resend goes to the next eligible supplier in the route's order. If there is none, it goes back to the same supplier when that supplier is still eligible. Every route has the resend, including the pilot and requesters without backups, where it can only go to the primary.

While the resend is still unused, an attempt waits at most 20 seconds for its reply once the audio is sent. The last attempt gets what is left of the segment's 60 seconds. A supplier that stalls therefore costs 20 seconds, not the whole minute. Heartbeats and other messages from the supplier do not extend either limit.

A matching terminal reply already queued before transport loss, departure or advert withdrawal wins, including when the gateway notices the loss on a later poll. The gateway checks when a packet entered the inbox against the attempt cutoff. A later malformed frame cannot replace a completed result. An authenticated hello that violates the free service policy ends outstanding work with the same refusal as an invalid setup hello.

The abandoned attempt gets its cancellation and its relay session is closed. Anything it sends later arrives on a closed session and is dropped, so a segment yields at most one result and its text enters the note once.

A result with text and every supplier error except `busy` are final for the segment. An authenticated empty result follows the separate re-ask rule below. `busy` moves on to the next supplier as before and does not use up the resend. Authentication, grant, cost and revocation failures are never retried. Caller cancellation and grant or pair revocation stop everything at once.

The resend is safe for audio because transcription changes nothing and costs nothing. A supplier that receives the same window twice has at worst transcribed it twice; the caller still gets one result.

Each lost request writes one static log line. `audio request lost in flight: resending` means the gateway now tries the window once more, on the next eligible supplier or the same one; if none of them can take it, the segment fails with HTTP 503 and no second line. `audio request lost in flight: not resent` means the resend was already used, and the segment fails with HTTP 503.

## When the supplier hears no speech

The gateway screens each window before sending it. Sometimes the supplier returns empty or blank text for a window that passed the screen, even though the same model can hear words on a second pass. The gateway can ask for that window again so words in the middle of a note are preserved. This workaround retires when the Mac app fixes the inconsistent empty answers.

Set `empty_reasks` in the existing `TEALE_AUDIO_PILOT` JSON. It applies to all pilot and PIN routes. The default allows two extra asks. Set it to 1 for one extra ask or 0 to accept the first empty answer. Values outside 0 through 2 disable audio at startup.

The gateway tries the supplier that answered while its original audio advert is still active. If the supplier withdraws and advertises again, or has no capacity, the gateway tries later authorized suppliers in order. Revoking the answering pair before the next send ends the note.

All asks share the window's original minute. The gateway needs more than two seconds left to open a new ask and to send its audio. That allows about one second for the model and one for relay overhead. If no supplier can take the re-ask in time, the previous empty answer stands. A re-ask whose session fails before its audio is sent also leaves the empty answer standing. Once the audio is sent, the usual rules for errors, busy suppliers and lost requests apply. Each ask waits at most 20 seconds for its reply while the resend is available. A reply timeout can spend that one resend for the entire window. After it is spent, later attempts get the time left in the minute.

Asks run one at a time under the same note admission and cost limit. The first result with text enters the note once. If every answer is empty, the gateway skips the window and continues.

Count `audio empty window: asking again` for the number of additional asks sent. Count `audio empty window: recovered text` for the number of initially empty windows that yielded text on a later ask. A window can generate two ask lines and at most one recovery line. Both messages have fixed text and no fields.

## Qwen first for every voice note

An optional `qwen_suppliers` array in `TEALE_AUDIO_PIN` lists Qwen Macs, in order, that every requester's ordinary voice note asks first, in any language. It is shared by all `requesters` entries and is not itself a requester. The pilot credential never uses it. Without the array, or with an empty array, nothing changes: every note is routed, joined and logged as before.

```json
{
  "pin_id": "00000000-0000-4000-8000-000000000001",
  "requesters": [
    {
      "device_id": "3333333333333333333333333333333333333333333333333333333333333333",
      "grant_sha256": "4444444444444444444444444444444444444444444444444444444444444444"
    }
  ],
  "qwen_suppliers": [
    {
      "supplier_id": "7777777777777777777777777777777777777777777777777777777777777777",
      "supplier_public_hex": "8888888888888888888888888888888888888888888888888888888888888888"
    }
  ]
}
```

List at most four entries, each like a `fallback_suppliers` entry and none twice. The whole-file rules still hold: one key per device across every list, at most four distinct suppliers in the file, no requester device as a supplier, no key reused. The primary and any fallback may also stand in the list with the same key. A Mac serves one audio profile at a time and its advert decides which route can use it, so an operator moves a Mac between Whisper and Qwen by restarting the app with or without `TEALE_AUDIO_PROFILE`. A Whisper route never sends Whisper audio to a Mac that advertises only Qwen; it moves on to its next supplier.

For each speech window of a requester's note, the gateway asks the list in order with the language left to the model. A Mac is a candidate only when the requester is an active member of the PIN paired with it under the exact configured key, as for a fallback, and when its current advert says `"languages":["auto","zh"]`. A Mac with the older advert `["zh"]` still serves the explicit Mandarin route but never an automatic window. The failover, the single resend and the empty re-asks above apply inside this step, which gets at most 30 seconds per window.

The window's result is Qwen's when it has text in one of the 30 languages the Mac may name. When Qwen hears no speech after its re-asks, the window is skipped and Whisper is not asked. When the caller is gone or the note has ended, nothing more is sent. Every other outcome asks the requester's Whisper route exactly as before, once: no candidate, every Mac busy, a lost request, the 30 seconds over, any supplier error, a refused hello, or a result with an unlisted language. Each such window logs `audio qwen window: whisper fallback`. The Qwen session is closed before Whisper is asked, and a late Qwen answer is never used.

### Whisper judges each note's language first

Qwen can name a wrong listed language for a language it does not know, so in a PIN with the list the rule above applies only once Whisper has judged the note. A note starts unjudged. Each unjudged speech window is asked at the list (30 seconds) and at the requester's Whisper route (its own 60 seconds) at the same time, and its result waits for both:

- Whisper has text in a language Qwen knows (the 30 codes, or `tl`, Whisper's name for Filipino): from this window on the note follows the rule above. This window's result is Qwen's when usable, else Whisper's answer already in hand, with the fallback line; Whisper is not asked again. When Qwen heard no speech, Whisper's text is used without the line.
- Whisper has text in any other language: this window and every later one are Whisper's alone. The Qwen ask ends at once and a late Qwen answer is never used. The note logs `audio language judge: whisper only` once, at info.
- Whisper hears no speech: the note stays unjudged; the window is Qwen's when usable, else skipped.
- Whisper gives no answer (no candidate, busy, lost, timed out, any error): the note stays unjudged and the gateway logs `audio language judge: unavailable` at warn. The window is Qwen's when usable, skipped when Qwen heard no speech, and otherwise fails as a Whisper failure does.

Each of an unjudged window's two asks takes its own turn at its own supplier, as in [Capacity and failure handling](#capacity-and-failure-handling), and neither holds one supplier while it waits for another. With one Mac of each engine, notes that start in the same moment are therefore judged one after the other at the Whisper Mac. The Qwen Mac takes their Qwen asks in turn, in the same order.

The verdict belongs to one note. The first speech window of every note is therefore transcribed twice, and a note that changes language later is not judged again. After `SIGUSR2` nothing is judged and every window goes to Whisper. The pilot and the explicit Mandarin route are never judged.

In a PIN with the list, two windows are joined with nothing between them when the character before or after the join is Han, Hiragana, Katakana, Thai, Lao, Khmer or Myanmar script, CJK punctuation (U+3000 to U+303F) or a full-width form (U+FF00 to U+FFEF); otherwise with one space. This holds whichever engine answered, so a Chinese note that Whisper answers is also joined without spaces. The explicit Mandarin route still joins its windows directly. At the end of each note with speech, the gateway logs one of `audio note: qwen`, `audio note: whisper` or `audio note: mixed`, by the engines that gave its speech windows. The reply keeps its four keys; its `language` is still the first speech window's label.

Automatic notes count as pooled, two at a time, when the file lists more than one distinct supplier across the primary, the fallbacks and `qwen_suppliers`. Qwen relay sessions, explicit and automatic together, are capped at two when the list has more than one entry or an explicit route lists more than one supplier, and at one otherwise. One supplier still takes one session at a time.

Switches and the way back:

- `SIGUSR1` is unchanged: it ends every audio grant.
- `GET /health` reports `"audio":"on"` while the audio grants built at start are live, and `"audio":"off"` when none were built (settings missing or refused) or `SIGUSR1` has ended them. Its status code and other fields do not depend on it.
- `SIGUSR2` ends the explicit Qwen grants and, from the same moment, sends no automatic window to Qwen until the gateway restarts. Windows already at a Qwen Mac may finish. The list, not the switch, decides how windows are joined and logged: after `SIGUSR2` a note in a PIN with the list is still joined by script and still logs `audio note: whisper`.
- Removing `qwen_suppliers` and restarting the gateway restores the previous behaviour.
- A Mac restarted without `TEALE_AUDIO_PROFILE` advertises Whisper again; the gateway needs no change.

## Verify and roll back

Run the following commands from the monorepo in the dependency-equipped gateway development environment. The routing tests use in-process relay events, an in-memory PIN database, synthetic PCM, and disposable identities.

```sh
cargo test --locked -p teale-gateway --lib audio_pool
cargo test --locked -p teale-gateway --lib audio_dispatch
cargo test --locked -p teale-gateway --lib audio_relay
```

Set `empty_reasks` to 0 to accept the first empty result. To restore the single-supplier route, remove every `fallback_suppliers` array and the optional `per_supplier_limit`, then restart the gateway with its original configuration. The resend has no setting: with the original configuration a lost request is still resent once, to the same supplier. Only an older gateway build removes it. For immediate grant revocation, the existing Unix `SIGUSR1` handler revokes audio grants in the running process, and `SIGUSR2` the Qwen use alone, as described above. Restarting recreates grants from configuration, so remove or rotate revoked credentials before restart. An older gateway requires the original field set.
