---
title: Model Management
description: "Endpoints for loading, downloading, and unloading models on the node."
---

# Model Management

These endpoints control the models on your own computer. Use port `11435` on macOS and port `11437` on Windows and Linux.

The names differ by system. [`GET /v1/app`](app-snapshot.md) lists them in the field `models`.

| System | Example name |
|---|---|
| macOS | `hermes-3-llama-3.1-8b-4bit` |
| Windows and Linux | `nousresearch/hermes-3-llama-3.1-8b` |

## Download

```bash
curl http://127.0.0.1:11435/v1/app/models/download \
  -H "Content-Type: application/json" \
  -d '{"model": "hermes-3-llama-3.1-8b-4bit"}'
```

## Load

Loads a downloaded model into memory. Only then can it answer.

```bash
curl http://127.0.0.1:11435/v1/app/models/load \
  -H "Content-Type: application/json" \
  -d '{"model": "hermes-3-llama-3.1-8b-4bit"}'
```

On macOS you can add `"download_if_needed": true` to do both in one step.

## Unload

```bash
curl -X POST http://127.0.0.1:11435/v1/app/models/unload
```

## Answer

Each call returns the state of the app, as `GET /v1/app` does.
