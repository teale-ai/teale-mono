---
title: "Quickstart: Chat"
description: "Chat in the Teale app with an open model on your own computer, or with a network model that is paid in credits."
---

# Quickstart: Chat

You can chat with a model that runs on your own computer, or with one that runs on another machine in the Teale Network. You do not need to sign in for either.

## 1. Load a local model

Open **supply**. Use the recommended model, or pick another one from the catalog, and wait until it is downloaded and loaded.

Skip this step if you only want to use a network model.

## 2. Open the chat

Open the **teale** tab. The chat is below the device and network overview.

## 3. Pick a model

| In the list | Where it runs | What it costs |
|---|---|---|
| Your loaded model, marked **FREE** | On your device. On a Mac, parts of a complex request can go to connected peers | Nothing for work done wholly on your device |
| Network models, with their input and output rates | On another machine | Credits. Requests through the gateway spend from your device wallet |

The list shows your loaded model, and network models that are loaded on a connected machine. A model in the list can still be busy or unavailable. A model that is downloaded but not loaded is not in it. If the chosen model is gone, the app switches to another, which can be a network model.

## 4. Send a message

Type a message and press Enter. Shift+Enter adds a new line.

- With your local model, the request stays on the device if your computer does all the work. On a Mac that is connected to peers, parts of a complex request can go to other machines: see [what can leave your Mac](../api/chat-completions.md#what-can-leave-your-mac).
- A network model receives your request in plain text on the machine that serves it, with the earlier messages of the same chat. Do not send what you would not send to a third party.

## Next steps

- [Manage models](../guides/manage-models.md)
- [Quickstart: API](quickstart-api.md)
- [Wallet and payments](../guides/wallet-and-payments.md)
