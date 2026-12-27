---
title: Frequently Asked Questions
sidebar_label: FAQ
description: "Common questions about the Teale app: which open models fit your computer, whether it works offline, and how to use it from OpenAI-compatible tools."
---

# Frequently Asked Questions

## Which models can I run?

That depends on your computer's memory. See [which models fit](guides/manage-models.md#which-models-fit-on-a-mac).

## Does Teale work without internet?

Yes, with a local model that is already downloaded. Network models, sign-in and the wallet need the internet.

## Do I need an account?

No. You need one only to manage several devices, to use the account wallet and to create API keys in the app.

## Is my data private?

It is when the model runs on your own computer: local requests stay on the device. A network model receives your request in plain text on the machine that serves it. Do not send what you would not send to a third party.

A successful Noise handshake encrypts that peer connection in transit. Without a Noise session, the relay can read ordinary messages. Direct connections and relayed audio require Noise.

## Can I use tools made for the OpenAI API?

Yes, for text. Set the tool's base URL to the local address or to the gateway. See [Quickstart: API](getting-started/quickstart-api.md).

## Why does the model list change?

It shows only what can answer now: your loaded model, and network models that are loaded on a connected machine.

## How does pricing work?

Gateway chat uses the selected model's input and output rates. A local model is free.

## How much can I earn?

Nothing yet with a new machine. Today the network sends work only to machines on a list Teale keeps, so a new machine will not serve other people or earn credits yet. See [Quickstart: Earn](getting-started/quickstart-earn.md).

## Can I send or withdraw USDC?

The app sends credits, not USDC. Withdrawals can be requested, with conditions: see [Withdraw](guides/wallet-and-payments.md#withdraw).

## To whom can I send credits?

To a device or to an account, by its full wallet ID.

## Which languages does the app have?

English, Spanish, Portuguese (Brazil), Filipino (Philippines) and Simplified Chinese.

## Why does macOS block the app at first?

The Mac release is signed with a Developer ID but not notarized. See [what to do](getting-started/install-mac.md#if-macos-blocks-the-first-start).
