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

No. You need one only to manage several devices, to use the account wallet, to create API keys in the app and to create a private network.

## Is my data private?

It is when your own computer does all the work. On a Mac that is connected to peers, parts of a complex request can go to other machines, even if you name the model you have loaded: see [what can leave your Mac](api/chat-completions.md#what-can-leave-your-mac). A network model receives your request in plain text on the machine that serves it. Do not send what you would not send to a third party.

How a connection between two machines is protected depends on its kind:

- **Direct connections over the internet, and audio through the relay,** require Noise encryption.
- **Other messages through the relay** are encrypted after a successful Noise handshake. Without a Noise session, the relay can read them.
- **Macs in a cluster on a local network** use TLS if the cluster has a passcode. Without a passcode they use plain TCP, which is not encrypted.

## Can I use tools made for the OpenAI API?

Yes, for text. Set the tool's base URL to the local address or to the gateway. See [Quickstart: API](getting-started/quickstart-api.md).

## Why does the model list change?

It shows your loaded model, and network models that are loaded on a connected machine. Machines connect, leave and load other models. A model in the list can still be busy or unavailable.

## How does pricing work?

Gateway chat uses the selected model's input and output rates. Work done wholly on your own computer is free. See [what a request costs](guides/wallet-and-payments.md#what-a-request-costs).

## How much can I earn?

Nothing yet with a new machine. Today the network sends work only to machines on a list Teale keeps, so a new machine will not serve other people or earn credits yet. See [Quickstart: Earn](getting-started/quickstart-earn.md).

## Can I send or withdraw USDC?

The app sends credits, not USDC. Withdrawals can be requested, with conditions: see [Withdraw](guides/wallet-and-payments.md#withdraw).

## To whom can I send credits?

To a device or to an account. Use the full wallet ID. The gateway also accepts an email address, a phone number or a GitHub name if exactly one account matches it.

## Which languages does the app have?

English, Spanish, Portuguese (Brazil), Filipino (Philippines) and Simplified Chinese.

## Why does macOS block the app at first?

The Mac release is signed with a Developer ID but not notarized. See [what to do](getting-started/install-mac.md#if-macos-blocks-the-first-start).
