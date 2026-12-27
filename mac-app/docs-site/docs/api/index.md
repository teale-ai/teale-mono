---
title: API Reference
sidebar_label: Overview
description: "The local HTTP API of the Teale app: chat completions and model listing in the OpenAI format, plus endpoints that control the app itself."
---

# API Reference

## Addresses

| What | Address | Key |
|---|---|---|
| macOS app: models, chat and app control | `http://127.0.0.1:11435` | None by default |
| Windows and Linux: models and chat | `http://127.0.0.1:11436` by default | None |
| Windows and Linux: app control | `http://127.0.0.1:11437` | None |
| Teale gateway: network models | `https://gateway.teale.com` | Your API key |

On Windows and Linux the model address is in the **demand** tab and in the field `demand.local_base_url` of [`GET /v1/app`](app-snapshot.md).

## Models and chat

| Endpoint | On your computer | On the gateway |
|---|---|---|
| [`GET /health`](health.md) | Yes | Yes |
| [`GET /v1/models`](models.md) | Yes | Yes |
| [`POST /v1/chat/completions`](chat-completions.md) | Yes | Yes |
| [`POST /v1/messages`](messages.md) | No | Yes |

## App control

| Endpoint | What it does |
|---|---|
| [`GET /v1/app`](app-snapshot.md) | State of the app |
| [`POST /v1/app/models/...`](app-models.md) | Download, load and unload a model |
| [Wallet endpoints](app-wallet.md) | Balance, sending credits, account |

## Keys

### Gateway keys

Create a key in the **account** tab under **direct gateway api keys**. It starts with `tk_live_`, spends from the account wallet and works until you revoke it.

The app itself uses another key that changes regularly. It appears as `network_bearer_token` in the app state. Do not build on it.

### Local keys on a Mac

By default the Mac app answers only programs on the same computer and needs no key. If a request does carry a key, the app checks it and refuses one it does not know. This matters for clients that always send a key, such as the OpenAI libraries.

Create a local key:

```bash
curl http://127.0.0.1:11435/v1/app/apikeys \
  -H "Content-Type: application/json" \
  -d '{"name": "my-app"}'
```

The answer holds the key in the field `key`. It starts with `sk-teale-`. Later lists show it shortened.

### Opening the Mac app to your local network

The setting `allow_network_access` lets other computers on your network reach the Mac app. The connection is plain HTTP. Use it only in a network you trust.

1. [Create a local key](#local-keys-on-a-mac). You need it afterwards for every request.
2. Change the setting with the command below.
3. Restart Teale. Only then does the change take effect.

```bash
curl -X PATCH http://127.0.0.1:11435/v1/app/settings \
  -H "Content-Type: application/json" \
  -d '{"allow_network_access": true}'
```
