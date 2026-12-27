---
title: Chat Completions
description: "Generate a chat completion in the OpenAI format, on your own computer or on a network model, with or without streaming."
---

# Chat Completions

`POST /v1/chat/completions` takes a chat in the OpenAI format and returns the answer. Text only: images are not supported yet.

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

On a Mac, two kinds of request can leave your computer:

- **A model that is not loaded.** The app can pass the request on to the Teale Network, where it costs credits.
- **`teale-auto`.** The app chooses among the models it can reach, which can include other connected machines.

## On the gateway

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

`teale/auto` picks the smallest available model that fits the request. Gateway chat uses the selected model's input and output rates.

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
