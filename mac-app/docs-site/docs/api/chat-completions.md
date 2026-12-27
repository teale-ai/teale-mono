---
title: Chat Completions
description: "Generate a chat completion in the OpenAI format, on your own computer or on a network model, with or without streaming."
---

# Chat Completions

`POST /v1/chat/completions` takes a chat in the OpenAI format and returns the answer. Use text messages. Whether a model can read an image depends on the program that runs it.

## On your computer

```bash
curl http://127.0.0.1:11435/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{
    "model": "nousresearch/hermes-3-llama-3.1-8b",
    "messages": [
      { "role": "user", "content": "Say hello from Teale." }
    ],
    "stream": true
  }'
```

Use the name of the model you have loaded. On Windows and Linux, use port `11436`, or the one shown in the **demand** tab.

Work done wholly on your own computer is free.

### What can leave your Mac

On a Mac, three kinds of request can leave your computer:

- **A complex request, even to a model you name and have loaded.** If the Mac is connected to peers, the app can split a request with several tasks and send parts of it to them.
- **A model that is not loaded.** The app can send the request to a peer, or pass it on to the Teale Network, where it costs credits.
- **`teale-auto`.** The app chooses among the models it can reach, which can include other connected machines.

Peers are other machines the app connects to, on your local network or over the internet. Work done by a Mac on your local network can be debited from a separate ledger on your Mac. If both Macs belong to the same account, the amount is refunded there.

To stay on the device, name the model you have loaded and switch both kinds of peer connection off:

```bash
curl -X PATCH http://127.0.0.1:11435/v1/app/settings \
  -H "Content-Type: application/json" \
  -d '{"cluster_enabled": false, "wan_enabled": false}'
```

## On the gateway

This sends your text to a network provider and spends credits from your account wallet:

```bash
curl https://gateway.teale.com/v1/chat/completions \
  -H "Authorization: Bearer $TEALE_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "teale/auto",
    "messages": [
      { "role": "user", "content": "Say hello from the Teale Network." }
    ],
    "stream": true
  }'
```

`teale/auto` picks the smallest model that fits the request from a group of available models. Requests from coding agents, or with tools, can get a group of their own, and support for tools can vary. Gateway chat uses the selected model's input and output rates. See [what a request costs](../guides/wallet-and-payments.md#what-a-request-costs).

A network model receives your request in plain text on the machine that serves it. Do not send what you would not send to a third party.

## Streaming

With `"stream": true` the answer arrives in lines that begin with `data:`. The last one is `data: [DONE]`.

## Errors from the gateway

| Status | Meaning |
|---|---|
| 402 | Not enough credits. The answer holds `balance` and `required` |
| 404 | The gateway does not know this model |
| 503 | No connected machine can answer with this model now, or all of them are busy |

Once a stream has started, a later failure arrives as an `error` event in the stream.
