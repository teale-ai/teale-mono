---
title: List Models
description: "Returns the list of models available on this node and its connected peers. This endpoint is OpenAI-compatible."
---

# GET /v1/models

Lists the models you can ask for. A model in the list can still be busy or unavailable.

## On a Mac

```bash
curl http://127.0.0.1:11435/v1/models
```

The list holds:

- `teale-auto`, which leaves the choice to the app
- your loaded model
- models on other machines the app is connected to or has discovered
- models on the gateway

The field `owned_by` tells them apart:

```json
{
  "object": "list",
  "data": [
    { "id": "teale-auto", "object": "model", "created": 1798329600, "owned_by": "teale" },
    { "id": "nousresearch/hermes-3-llama-3.1-8b", "object": "model", "created": 1798329600, "owned_by": "local" },
    { "id": "qwen/qwen3.6-35b-a3b", "object": "model", "created": 1798329600, "owned_by": "gateway" }
  ]
}
```

The model marked `local` is the one loaded on your computer. Parts of a complex request to it can still go to connected peers: see [what can leave your Mac](chat-completions.md#what-can-leave-your-mac).

## On Windows and Linux

- `GET /v1/models` on the model address (port `11436` by default) lists your loaded model.
- `GET /v1/app/network/models` on port `11437` lists the network models with context length, number of machines, speed and rates.

## On the gateway

```bash
curl https://gateway.teale.com/v1/models
```

This list needs no key. It shows the rates for input and output in US dollars per token. It changes as machines load other models.
