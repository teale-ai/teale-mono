---
title: Anthropic Messages API
sidebar_label: Anthropic Messages
description: "Use network models from Claude Code or other software made for the Anthropic Messages API, through the Teale gateway."
---

# POST /v1/messages

The gateway accepts requests in the Anthropic Messages format. The answer comes from an open model on the Teale Network, not from Claude.

This endpoint exists on the gateway only:

```text
https://gateway.teale.com/v1/messages
```

Send your [gateway key](index.md#gateway-keys) as `Authorization: Bearer <key>` or as `x-api-key: <key>`.

## Example

This sends your text to a network provider and spends credits from your account wallet:

```bash
curl https://gateway.teale.com/v1/messages \
  -H "Authorization: Bearer $TEALE_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "teale/auto",
    "max_tokens": 256,
    "messages": [
      { "role": "user", "content": "Say hello from Teale." }
    ]
  }'
```

## Claude Code

With these settings Claude Code sends your text to a network provider and spends credits from your account wallet:

```bash
export ANTHROPIC_BASE_URL=https://gateway.teale.com
export ANTHROPIC_AUTH_TOKEN="$TEALE_API_KEY"
```

Do not add `/v1` to that address.

## Claude Desktop

The **account** tab of the Teale app shows these settings for Claude Desktop. Enter your gateway key as its API key. Claude Desktop then sends your text to a network provider and spends credits from your account wallet.

```text
inferenceProvider = gateway
inferenceGatewayBaseUrl = https://gateway.teale.com
inferenceGatewayAuthScheme = bearer
inferenceGatewayHeaders = ["X-Teale-Prefer-Linked-Device: true"]
disabledBuiltinTools = ["WebSearch"]
```

## Prefer your own machine

With the header `X-Teale-Prefer-Linked-Device: true`, the gateway first tries devices linked to your account that can serve the model. If there is none, the request goes to another machine on the network.

## What is supported

- `model`, `system`, `messages`, `max_tokens` (required), `temperature`, `top_p`, `stop_sequences`, `stream`
- your own `tools`, and `tool_choice`
- message content of the types `text`, `tool_use` and `tool_result`

Other content, such as images, is refused with an error. So are Anthropic's server tools, such as web search.

## Streaming

With `"stream": true` the gateway sends the events `message_start`, `content_block_start`, `content_block_delta`, `content_block_stop`, `message_delta` and `message_stop`, and `error` if something fails.

## Privacy and cost

A network model receives your request in plain text on the machine that serves it. Do not send what you would not send to a third party. The request is paid at the selected model's input and output rates.
