---
title: Wallet and Payments
description: "How the wallet in the Teale app shows your credit balance and past transactions, and how to send credits to someone else."
---

# Wallet and Payments

Use of the network is paid in credits. One million credits equal one US dollar. Your local model costs nothing.

## Two wallets

- The **device wallet** belongs to one computer. It works without signing in. A new one starts with 100,000 credits ($0.10).
- The **account wallet** belongs to your account and can be used from all linked devices. You see it in the **account** tab after [signing in](account-and-sign-in.md).

**Sweep** moves the balance of a linked device into the account wallet.

:::warning

The key of the device wallet is a file on your computer. Whoever holds it holds the wallet, and if the file is lost, so is access to the wallet. Move the credits before you erase the computer or delete Teale's folder.

:::

## What a request costs

Gateway chat uses the selected model's input and output rates. The rates are in the model list of the chat, in the **demand** tab and at `https://gateway.teale.com/v1/models`. If the balance is empty, the gateway refuses the request.

## Credits or USD

The gear at the top right switches the display between credits and USD. This changes how amounts are shown and nothing else.

## Send credits

1. Open **wallet**, or **account** to send from the account wallet.
2. Enter the recipient's full wallet ID: the 64-character device ID, or the full account wallet ID.
3. Enter the amount and send.

Your own device ID is in the **wallet** tab. You can give it to others: it lets them send you credits, not spend yours.

The app sends credits only. It shows USDC as an asset, but USDC transfers are not available yet.

## Add credits

The **account** tab shows the address of Teale's treasury on Solana and a memo that belongs to your account. A transfer of USDC to that address must carry this memo.

The gateway books the credits after someone has reported the transaction to it and the transfer has been checked on Solana. The app has no button for that report. The steps are in section 5 of the [guide in the source repository](https://github.com/teale-ai/teale-mono/blob/main/docs/consuming-inference.md). Read them before you send money.

## Withdraw

The **account** tab has a form to request a withdrawal in USDC to a Solana address. Know this first:

- Only credits in the **account wallet** can be withdrawn. Sweep the device wallet first.
- The gateway refuses the request unless a Solana address is already on file for the account. The app has no field that puts one on file.
- The amount leaves your balance when you make the request. If the request is rejected, it is refunded.
- A person at Teale pays each request by hand. There is no automatic payout.
- A fee of 1.8% is taken from the amount.

## Ledger

The **wallet** tab lists past transactions. **Export CSV** saves them with number, type, amount, time, device, request and note.

## Next steps

- [Quickstart: Earn](../getting-started/quickstart-earn.md)
- [Account and sign-in](account-and-sign-in.md)
- [Wallet endpoints](../api/app-wallet.md)
