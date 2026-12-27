# Teale Relay

This is the WAN relay service for Teale.

It handles:

- peer registration
- peer discovery
- offer/answer forwarding
- relayed `ClusterMessage` transport for inference when direct WAN transport fails

## Local Run

```bash
cd relay
bun run start
```

Health check:

```bash
curl http://127.0.0.1:8080/health
```

WebSocket endpoint:

```text
ws://127.0.0.1:8080/ws
```

## What the relay refuses

Everything a registration stores is checked before it is stored or told to
anyone. A refused registration is not stored: an earlier one on the same
connection stays as it was, except for its `lastSeen`, which moves with every
message on that connection.

- `invalid_register`: `displayName`, `publicKey` and `wgPublicKey` are text when
  present (`wgPublicKey` may be null), `capabilities` is an object, its
  `loadedModels` and `swappableModels` are lists of text, and all text is valid
  Unicode.
- `registration_too_large`: the message, one of these fields, the depth of the
  capabilities, the number of models or a model name is over its limit.
- `message_too_large`: a message to another peer (`offer`, `answer`,
  `iceCandidate`, `relayOpen`, `relayReady`, `relayData`, `relayClose`) is over
  16 levels deep. It is not forwarded.
- `invalid_message`: the message cannot be handled.

A WebSocket message over 16 MiB ends the connection. A message to another peer
has no other size limit here; what a client can receive is its own limit.
`LIMITS` in `server.ts` holds every limit, with what clients send today.

## Tests

```bash
cd relay
bun test
```

The test workflow (`.github/workflows/relay.yml`) runs the Bun version the image
runs (`Dockerfile`). Change both together; the workflow fails when they differ.

## Fly Deploy

1. Install `flyctl`
2. Pick an app name and update `app` in `fly.toml`
3. From `relay/`, launch or deploy:

```bash
fly launch --no-deploy
fly deploy
```

4. Confirm health:

```bash
curl https://relay.teale.com/health
```

The production relay is deployed at `wss://relay.teale.com/ws` and is the default in both apps.

## Platform Note

Use Fly, not Vercel, for this relay. Teale needs a long-lived WebSocket server, and Vercel Functions do not support acting as a WebSocket server.

## Forensics: durable event log (#221)

Fly's log retention for this app is effectively a ~1 minute ring buffer, so
`flyctl logs` cannot answer "what happened to node X at 09:04" after the fact.
The relay appends low-volume control-plane events (process start, register /
replace / refresh, close, peer_not_found, refused registrations and
messages, drops, backpressure samples, and a 60s stats snapshot) to
`/app/logs/events.jsonl` on the machine rootfs, rotating at 4MB with one
generation kept. The rootfs survives process restarts (the common failure mode)
and is only reset on machine replacement or a new image deploy.

Query paths:

- Live process: `GET /events?since=<iso|epoch_s>&kind=<kind>&node=<id-prefix>&limit=<n>`
  (node IDs truncated to 16 chars, matching `/peers`). `/health` includes an
  `eventlog` status block (ring size, oldest/newest timestamps, write failures).
- Post-restart: on boot the tail of the file is replayed into memory, so
  `/events` serves seamless history across restarts. Full (untruncated) history
  stays on disk: `flyctl ssh console -a teale-relay -C 'cat /app/logs/events.jsonl'`.
