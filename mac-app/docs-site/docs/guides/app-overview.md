---
title: App Overview
description: "What each tab of the Teale app does on macOS, Windows and Linux: chat, supply, demand, networks, wallet and account."
---

# App Overview

The Teale apps for macOS, Windows and Linux show the same screen.

## The simple view

The app opens on a short page with your earnings, a switch for **supply inference** and your private networks. Choose **Open settings and advanced tabs** to see the tabs below.

## teale

An overview of your device and of the network, and the chat. The model list in the chat shows your loaded model, and the network models that are loaded on a connected machine, with their rates. A model in the list can still be busy or unavailable.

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

A private inference network joins devices that belong together, such as those of a team. Create one, or join with its network PIN. An administrator then has to approve the new device. To create a network in the app, link the device to an account first.

- Use inside the network is counted in tokens. It costs no credits.
- Requests from your private network come first by default. A setting gives requests from the public network the same priority. Performance depends on the machines available and the requests waiting.
- Noise protects a peer connection after a successful handshake. The initiator needs the responding peer's public key.
- The device that answers a request receives it in plain text.

## wallet

The device wallet: device ID, balance, a form to send credits, and the ledger with **Export CSV**. Check the unit before you send: the form reads the amount in credits or in USD, as set under **Display**. See [Wallet and payments](wallet-and-payments.md#credits-or-usd).

## account

Optional. Sign in with an email code to manage several devices, use the account wallet and create API keys. See [Account and sign-in](account-and-sign-in.md).

## Settings

The gear at the top right holds three settings:

| Setting | Choices |
|---|---|
| Language | English, Spanish, Portuguese (Brazil), Filipino (Philippines), Simplified Chinese |
| Display | Credits or USD. This changes how amounts are shown, and the unit in which both **Send** forms read the amount you enter |
| Privacy | Off, WAN auto or Always |

### The privacy filter

The filter looks for names, email addresses, phone numbers, addresses, account numbers and secrets in your messages. It replaces what it finds with placeholders before a request leaves for the network, and puts the original words back into the answer. Not every request passes through it:

- **WAN auto** filters what the app sends through the gateway. On a Mac it also filters what goes to a peer over the internet, but not what goes to a Mac on your local network.
- **Always**, on a Mac, also filters requests to your local model and to Macs on your local network. On Windows and Linux it does the same as **WAN auto**.
- **Your own programs** bypass the filter when they call `https://gateway.teale.com` directly.

The filter needs a helper program on your computer. If the helper is missing, only the requests that need the filter stop with an error. The others go out unfiltered.

The filter can miss things. The machine that serves a network request still receives everything else in plain text.
