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

With any backup configured, the gateway admits at most two simultaneous notes across all grants, including uploads and decoder cleanup. It caps active relay sessions at two across the pool and one per supplier. `per_supplier_limit` defaults to 1 and must be 1. The Mac receiver replaces its existing session when the same gateway opens another. The pool can accommodate a higher limit once receivers support concurrent sessions from one gateway. Without backups the original aggregate limit of one applies. Admission is immediate. A saturated gateway or an exhausted route returns HTTP 503.

All attempts for one segment share 60 seconds. If another candidate follows, connection and handshake setup get at most five seconds. The last candidate gets the remaining time. The existing overall note deadline still applies. Offline suppliers, failed relay opens and setup timeouts, all before any audio is sent, advance the route. After the audio is sent, an authenticated, matching `busy` refusal advances the route; the receiver sends it before it starts transcription. A request lost in flight is resent once, as described below. Every other outcome ends the segment: a failed handshake or a supplier that rejects the gateway's key, a hello that is invalid or not free, invalid input, any other supplier error, and the segment's own deadline. Caller loss or revocation drops the active session and sends best-effort cancellation for outstanding work.

Only one result per segment enters the note, in segment order. A later terminal failure discards partial text. A new HTTP submission is a new note. The gateway and relay remain shared availability dependencies.

For a supplier refusal that maps to HTTP 422, the gateway logs the structured supplier code and one static `audio rejected: supplier reply` line. Invalid setup replies also use that static line. Local request encoding, unsupported transcript language, window validation, container validation and decoder exit failures have their own static lines. HTTP framing errors need no static line. The transcript aggregation guard can log `audio rejected: transcript` on HTTP 503.

## Resend after a request lost in flight

A resend is one more dispatch of the same audio window, at most once per window. It happens only when the gateway has sent the window's audio and then lost the request without an authenticated final reply: the relay session failed or closed, the supplier left or withdrew its audio advert, the reply could not be authenticated or decoded, or the attempt ran out of its own time. The resend goes to the next eligible supplier in the route's order. If there is none, it goes back to the same supplier when that supplier is still eligible. Every route has the resend, including the pilot and requesters without backups, where it can only go to the primary.

While the resend is still unused, an attempt waits at most 20 seconds for its reply once the audio is sent. The last attempt gets what is left of the segment's 60 seconds. A supplier that stalls therefore costs 20 seconds, not the whole minute. Heartbeats and other messages from the supplier do not extend either limit.

A matching terminal reply already queued before transport loss, departure or advert withdrawal wins, including when the gateway notices the loss on a later poll. The gateway checks when a packet entered the inbox against the attempt cutoff. A later malformed frame cannot replace a completed result. An authenticated hello that violates the free service policy ends outstanding work with the same refusal as an invalid setup hello.

The abandoned attempt gets its cancellation and its relay session is closed. Anything it sends later arrives on a closed session and is dropped, so a segment yields at most one result and its text enters the note once.

A supplier's result, its no-speech answer and every supplier error except `busy` are final for the segment and are never resent. `busy` moves on to the next supplier as before and does not use up the resend. Authentication, grant, cost and revocation failures are never retried. Caller cancellation and grant or pair revocation stop everything at once.

The resend is safe for audio because transcription changes nothing and costs nothing. A supplier that receives the same window twice has at worst transcribed it twice; the caller still gets one result.

Each lost request writes one static log line. `audio request lost in flight: resending` means the gateway now tries the window once more, on the next eligible supplier or the same one; if none of them can take it, the segment fails with HTTP 503 and no second line. `audio request lost in flight: not resent` means the resend was already used, and the segment fails with HTTP 503.

## Verify and roll back

Run the following commands from the monorepo in the dependency-equipped gateway development environment. The routing tests use in-process relay events, an in-memory PIN database, synthetic PCM, and disposable identities.

```sh
cargo test --locked -p teale-gateway --lib audio_pool
cargo test --locked -p teale-gateway --lib audio_dispatch
cargo test --locked -p teale-gateway --lib audio_relay
```

To restore the single-supplier route, remove every `fallback_suppliers` array and the optional `per_supplier_limit`, then restart the gateway with its original configuration. The resend has no setting: with the original configuration a lost request is still resent once, to the same supplier. Only an older gateway build removes it. For immediate grant revocation, the existing Unix `SIGUSR1` handler revokes audio grants in the running process. Restarting recreates grants from configuration, so remove or rotate revoked credentials before restart. An older gateway requires the original field set.
