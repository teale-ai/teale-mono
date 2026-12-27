---
title: Wallet
description: "Endpoints for the device wallet and the account wallet in the Teale app: read the balance, list transactions and send credits."
---

# Wallet

These endpoints work on your own computer. Use port `11435` on macOS and port `11437` on Windows and Linux.

## Read the balance

**macOS**

```bash
curl http://127.0.0.1:11435/v1/app/wallet
curl "http://127.0.0.1:11435/v1/app/wallet/transactions?limit=20"
```

The first returns `deviceID`, `balance`, `totalEarned` and `totalSpent`. These amounts are in US dollars: `1.0` stands for 1,000,000 credits.

**Windows and Linux**

The balance is part of [`GET /v1/app`](app-snapshot.md), in the fields `wallet` and `wallet_transactions`. Amounts there are in credits.

## Send credits

This moves credits at once. Check the recipient first.

```bash
curl http://127.0.0.1:11435/v1/desktop/app/wallet/send \
  -H "Content-Type: application/json" \
  -d '{
    "asset": "credits",
    "recipient": "<full wallet ID>",
    "amount": 1000,
    "memo": "test"
  }'
```

- `asset` must be `credits`. USDC cannot be sent.
- `recipient` is a 64-character device ID or a full account wallet ID. The gateway also accepts an email address, a phone number or a GitHub name if exactly one account matches it. Use the full ID to be safe.
- `amount` is a whole number of credits.

On Windows and Linux the same path works on port `11437`.

## Account

These need a device that is linked to an account. The paths are the same on all systems.

| Endpoint | What it does |
|---|---|
| `GET /v1/desktop/app/account` | Balance, linked devices and ledger of the account |
| `POST /v1/desktop/app/account/send` | Sends credits from the account wallet |
| `POST /v1/desktop/app/account/sweep` | Moves the balance of a linked device into the account wallet |
| `POST /v1/desktop/app/account/devices/remove` | Removes a device from the account |
| `GET /v1/desktop/app/account/deposit-info` | Treasury address and your deposit memo |
| `POST /v1/desktop/app/account/withdraw` | Requests a withdrawal |
| `GET /v1/desktop/app/account/withdrawals` | Lists your withdrawal requests |

Withdrawals have conditions. Read [Withdraw](../guides/wallet-and-payments.md#withdraw) first.
