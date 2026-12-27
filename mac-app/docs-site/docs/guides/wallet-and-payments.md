---
title: Wallet and Payments
description: "How the wallet in the Teale app shows your credit balance and past transactions, and how to send credits to someone else."
---

# Wallet and Payments

Use of the network is paid in credits. One million credits equal one US dollar. Work done wholly on your own computer costs nothing. If other Macs on your local network help, a separate ledger can be debited: see [what can leave your Mac](../api/chat-completions.md#what-can-leave-your-mac).

## Two wallets

- The **device wallet** belongs to one computer. It works without signing in. A new one starts with 100,000 credits ($0.10).
- The **account wallet** belongs to your account and can be used from all linked devices. You see it in the **account** tab after [signing in](account-and-sign-in.md).

**Sweep** moves the balance of a linked device into the account wallet.

:::warning

The key of the device wallet is a file on your computer. Whoever holds it holds the wallet, and if the file is lost, so is direct access to the wallet. Move the credits before you erase the computer or delete Teale's folder.

If the computer is still linked to an account, another device on that account can sweep its balance into the account wallet.

:::

## What a request costs

Gateway chat uses the selected model's input and output rates. The rates are in the model list of the chat, in the **demand** tab and at `https://gateway.teale.com/v1/models`. A completed request costs at least one credit.

**When a machine on the network answers,** the gateway checks first what you can spend: your balance, or the limit of the key you use. If that does not cover your text and the start of an answer, it refuses the request.

**When an outside provider answers,** that provider's own rates can apply, and the gateway settles the cost only after the answer. It never takes more than your balance. An outside provider is used only if one is set up for the model, and then if no machine on the network has the model loaded or if your request puts that provider first.

## Credits or USD

The gear at the top right switches between credits and USD. This changes how amounts are shown. It also changes how both **Send** forms, in **wallet** and in **account**, read the amount you enter.

:::warning

Check the unit before you send. Entering `1` sends 1 credit in Credits mode and 1,000,000 credits ($1) in USD mode.

:::

## Send credits

1. Open **wallet**, or **account** to send from the account wallet.
2. Enter the recipient's full wallet ID: the 64-character device ID, or the full account wallet ID.
3. Check whether the app is set to credits or to USD. The amount is read in that unit.
4. Enter the amount and send.

The gateway also accepts an email address, a phone number or a GitHub name if exactly one account matches it. The full wallet ID is the safer choice.

Your own device ID is in the **wallet** tab. You can give it to others: it lets them send you credits, not spend yours.

The app sends credits only. It shows USDC as an asset, but USDC transfers are not available yet.

## Add credits

The **account** tab shows the address of Teale's treasury on Solana and a memo that belongs to your account. A transfer of USDC to that address must carry this memo. Send only whole cents: a transfer with a fraction of a cent fails the check.

The gateway books the credits after someone has reported the transaction to it and the transfer has been checked on Solana. The report must come from a device that is linked to that account, and the app has no button for it. Make sure first that you can make the report. The steps are in section 5 of the [guide in the source repository](https://github.com/teale-ai/teale-mono/blob/main/docs/consuming-inference.md). Read them before you send money.

## Withdraw

The **account** tab has a form to request a withdrawal in USDC to a Solana address. Know this first:

- Only credits in the **account wallet** can be withdrawn. Sweep the device wallet first.
- The gateway refuses the request unless a Solana address is already on file for the account. The app has no field that puts one on file.
- The amount leaves your balance when you make the request. If the request is rejected, it is refunded.
- Each request waits for a review. It counts as paid only when a transfer from Teale's treasury has been checked on Solana.
- A fee of 1.8% is taken from the amount.

## Ledger

The **wallet** tab lists past transactions. **Export CSV** saves them with number, type, amount, time, device, request and note.

## Next steps

- [Quickstart: Earn](../getting-started/quickstart-earn.md)
- [Account and sign-in](account-and-sign-in.md)
- [Wallet endpoints](../api/app-wallet.md)
