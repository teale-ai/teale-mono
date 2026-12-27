---
title: App Overview
description: "What each tab of the Teale app does on macOS, Windows and Linux: chat, supply, demand, networks, wallet and account."
---

# App Overview

The Teale apps for macOS, Windows and Linux show the same screen.

## The simple view

The app opens on a short page with your earnings, a switch for **supply inference** and your private networks. Choose **Open settings and advanced tabs** to see the tabs below.

## teale

An overview of your device and of the network, and the chat. The model list in the chat shows your loaded model and the network models that can answer now, with their rates.

## supply

Everything about the models on your computer:

- the state of the device, its memory and the loaded model
- the recommended model and the catalog
- download progress
- a button that unloads the model

It also shows an earning rate. That rate is an estimate: see [what the app shows](../getting-started/quickstart-earn.md#what-the-app-shows).

## demand

Addresses and examples for your own programs:

- **local inference**: the local address and a ready-made request
- **teale network models**: a table with context length, number of devices, speed and rates for each model
- **teale network**: the gateway address and a ready-made request

The key shown here belongs to the app and changes regularly. For your own programs, create an API key in the **account** tab.

## networks

A private inference network joins devices that belong together, such as those of a team. Create one, or join with its network PIN. An administrator then has to approve the new device.

- Use inside the network is counted in tokens. It costs no credits.
- Requests from your private network come first by default. A setting gives requests from the public network the same priority. Performance depends on the machines available and the requests waiting.
- Noise protects a peer connection after a successful handshake. The initiator needs the responding peer's public key.
- The device that answers a request receives it in plain text.

## wallet

The device wallet: device ID, balance, a form to send credits, and the ledger with **Export CSV**. See [Wallet and payments](wallet-and-payments.md).

## account

Optional. Sign in with an email code to manage several devices, use the account wallet and create API keys. See [Account and sign-in](account-and-sign-in.md).

## Settings

The gear at the top right holds three settings:

| Setting | Choices |
|---|---|
| Language | English, Spanish, Portuguese (Brazil), Filipino (Philippines), Simplified Chinese |
| Display | Credits or USD. This changes only how amounts are shown |
| Privacy | Off, WAN auto or Always |

### The privacy filter

The filter looks for names, email addresses, phone numbers, addresses, account numbers and secrets in your messages. It replaces what it finds with placeholders before a request leaves for the network, and puts the original words back into the answer. **WAN auto** does this for network requests only.

It needs a helper program on your computer. If the helper is not available, a network request stops with an error.

The filter can miss things. The machine that serves a network request still receives everything else in plain text.
