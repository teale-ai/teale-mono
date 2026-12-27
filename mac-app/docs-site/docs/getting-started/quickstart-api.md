---
title: "Quickstart: API"
description: "Call a model from your own code: the local address of the Teale app on Mac, Windows and Linux, and the gateway for network models."
---

# Quickstart: API

There are two places to send a request. Both accept the OpenAI chat format.

**A model on your computer.** Free when your computer does all the work, and no key by default.

- macOS: `http://127.0.0.1:11435/v1`
- Windows and Linux: `http://127.0.0.1:11436/v1` by default

**A network model.** Paid in credits, with your API key.

- `https://gateway.teale.com/v1`

On Windows and Linux the **demand** tab shows the local address in use.

## Call your local model

[Load a model](../guides/manage-models.md) first. Then ask the app for its name:

```bash
curl http://127.0.0.1:11435/v1/models
```

Use that name in the request:

```bash
curl http://127.0.0.1:11435/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{
    "model": "nousresearch/hermes-3-llama-3.1-8b",
    "messages": [{"role": "user", "content": "Hello!"}],
    "stream": true
  }'
```

:::note

On a Mac, a request can leave your computer, even if you name the model you have loaded: parts of a complex request can go to connected peers. If you name a model that is not loaded, the app can pass the request on to the Teale Network, where it costs credits. With `teale-auto`, the app chooses among the models it can reach, which can include other connected machines. To stay on the device, name the model you have loaded and switch peer connections off: see [what can leave your Mac](../api/chat-completions.md#what-can-leave-your-mac).

:::

## Call a network model

1. Sign in with an email code in the **account** tab.
2. Under **direct gateway api keys**, create a key. The app shows it once.
3. Keep it in an environment variable, not in your code.

This sends your text to a network provider and spends credits from your account wallet:

```bash
curl https://gateway.teale.com/v1/chat/completions \
  -H "Authorization: Bearer $TEALE_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "teale/auto",
    "messages": [{"role": "user", "content": "Hello from the Teale Network"}],
    "stream": true
  }'
```

`teale/auto` picks the smallest model that fits your request from a group of available models. Requests from coding agents, or with tools, can get a group of their own, and support for tools can vary. To choose one yourself, take a name from the live list at `https://gateway.teale.com/v1/models`. The list changes as machines load other models.

You can also get a key without the app. The [guide in the source repository](https://github.com/teale-ai/teale-mono/blob/main/docs/consuming-inference.md) shows how.

A network model receives your request in plain text on the machine that serves it. Do not send what you would not send to a third party.

## Python

```bash
pip install openai
```

This sends your text to a network provider and spends credits from your account wallet:

```python
import os
from openai import OpenAI

client = OpenAI(
    base_url="https://gateway.teale.com/v1",
    api_key=os.environ["TEALE_API_KEY"],
)

response = client.chat.completions.create(
    model="teale/auto",
    messages=[{"role": "user", "content": "Hello!"}],
)

print(response.choices[0].message.content)
```

To use your local model instead, change `base_url` to the local address and `model` to the name of your loaded model. The key differs by system:

- **macOS.** The OpenAI client always sends a key, and the Mac app refuses a key it did not make. [Create a local key](../api/index.md#local-keys-on-a-mac) and use that one.
- **Windows and Linux.** The local model server asks for no key. Any text will do.

## Claude Code

The gateway accepts the Anthropic Messages format, so Claude Code can use it. This sends your text to a network provider and spends credits from your account wallet:

```bash
export ANTHROPIC_BASE_URL=https://gateway.teale.com
export ANTHROPIC_AUTH_TOKEN="$TEALE_API_KEY"
```

Do not add `/v1` to that address. See [Anthropic Messages API](../api/messages.md).

## Next steps

- [API reference](../api/index.md)
- [Manage models](../guides/manage-models.md)
- [Wallet and payments](../guides/wallet-and-payments.md)
