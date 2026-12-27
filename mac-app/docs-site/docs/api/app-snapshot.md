---
title: App Snapshot
description: "GET /v1/app returns the state of the Teale app: the loaded model, the local address and the catalog, with the fields for each system."
---

# GET /v1/app

Returns the state of the app. The fields differ by system.

## macOS

```bash
curl http://127.0.0.1:11435/v1/app
```

| Field | Content |
|---|---|
| `appVersion` | Version of the app |
| `loadedModelID`, `loadedModelRepo` | The loaded model |
| `engineStatus`, `isServerRunning` | State of the model server |
| `auth` | Sign-in state |
| `demand` | Addresses for local and network requests |
| `settings` | Settings of the app |
| `models` | The catalog for this computer |

## Windows and Linux

```bash
curl http://127.0.0.1:11437/v1/app
```

| Field | Content |
|---|---|
| `app_version` | Version of the app |
| `service_state`, `state_reason` | State, and why |
| `supply_enabled` | Whether sharing is switched on |
| `relay_connected` | Whether the machine is connected to the network |
| `loaded_model_id`, `models`, `active_transfer` | Loaded model, catalog, running download |
| `device` | Name, hardware and power state |
| `auth` | Sign-in state |
| `demand` | Addresses for local and network requests |
| `privacy_filter` | Setting and state of the privacy filter |
| `wallet`, `wallet_transactions` | Device wallet and its ledger |

## The field demand

On every system it holds:

- `local_base_url`
- `local_model_id`
- `network_base_url`
- `network_bearer_token`: a key of the app that changes regularly. Treat it like a password. For your own programs, create a [gateway key](index.md#gateway-keys).

## Figures about the network

On Windows and Linux, port `11437` also answers:

- `GET /v1/app/network/models`: network models with context length, number of machines, speed and rates
- `GET /v1/app/network/stats`: totals for the network, such as devices, memory and models

On macOS the same two exist on port `11435` under `/v1/desktop/app/network/...`.
