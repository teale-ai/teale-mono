---
slug: /
title: Teale Docs
sidebar_label: Overview
description: "Teale is a distributed AI inference network. These docs show how to install the app, run an open model on your own computer and call the local API."
---

# Teale

Teale is a distributed AI inference network: it runs open models on computers people already own and serves them through one API.

These docs cover the Teale apps for macOS, Windows and Linux and the APIs they use.

## What you can do today

- **Run a model on your own computer** and chat with it. Work done wholly on your computer is free and stays there. On a Mac that is connected to peers, parts of a complex request can go to other machines: see [what can leave your Mac](api/chat-completions.md#what-can-leave-your-mac).
- **Use a network model.** Requests to the network go through a central gateway. It picks a connected machine that has the model loaded or can load it, or an outside provider if one is set up for that model. Gateway chat uses the selected model's input and output rates and is paid in credits.
- **Call both from your own code**, in the OpenAI format. The gateway also accepts the Anthropic Messages format.
- **See and send credits** in the wallet, and sign in with an email code to manage several devices.

## What to know first

- **What the network sees.** A network model receives your request in plain text on the machine that serves it. Do not send what you would not send to a third party.
- **Earning is not open to new machines yet.** Today the network sends work only to machines on a list Teale keeps, so a new machine will not serve other people or earn credits yet.

## Install

- [Install on Mac](getting-started/install-mac.md)
- [Install on Windows](getting-started/install-windows.md)
- [Install on Linux](getting-started/install-linux.md)

## Start here

- [Quickstart: Chat](getting-started/quickstart-chat.md)
- [Quickstart: API](getting-started/quickstart-api.md)
- [Quickstart: Earn](getting-started/quickstart-earn.md)

## Learn the app

- [App overview](guides/app-overview.md)
- [Manage models](guides/manage-models.md)
- [Wallet and payments](guides/wallet-and-payments.md)
- [Account and sign-in](guides/account-and-sign-in.md)

## API reference

- [All endpoints](api/index.md)
- [Chat completions](api/chat-completions.md)
- [Anthropic Messages](api/messages.md)
- [App snapshot](api/app-snapshot.md)
- [Model management](api/app-models.md)
- [Wallet](api/app-wallet.md)
