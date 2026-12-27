---
title: Account and Sign-In
description: "What a Teale account adds: sign in with an email code, link several devices, use the account wallet and create API keys."
---

# Account and Sign-In

You do not need an account to load models, to chat, or to use network models with the credits in your device wallet.

## What an account adds

- one list of all your devices
- an account wallet shared by them
- API keys for your own programs
- creating a private network in the app

## Sign in

1. Open the **account** tab.
2. Enter your email address and choose **Send email code**.
3. Enter the code from the email and choose **Verify code**.

The app then links this device to the account.

## Devices

The list shows every linked device with its ID and balance. For each one you can send credits to it, sweep its balance into the account wallet, or remove it from the account. Before you send, check [the unit of the amount](wallet-and-payments.md#credits-or-usd).

## API keys

Under **direct gateway api keys** you can create a key for programs that call `https://gateway.teale.com`. Such a key:

- starts with `tk_live_`
- is shown once, when you create it
- spends from the account wallet
- works until you revoke it

See [Quickstart: API](../getting-started/quickstart-api.md).

## Sign out

You can sign out in the same tab. The device wallet and your local models stay as they are.

## Next steps

- [Wallet and payments](wallet-and-payments.md)
- [App overview](app-overview.md)
