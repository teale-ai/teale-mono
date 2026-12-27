---
title: Install on Mac
description: "Install the Teale desktop app on macOS. Includes the menu bar app, built-in chat, and the full CLI."
---

# Install on Mac

## Requirements

- **macOS 14** (Sonoma) or later
- **Apple Silicon** (M1 or later)
- Enough memory for the model you want to run. See [which models fit](../guides/manage-models.md#which-models-fit-on-a-mac). A network model runs on another machine, so it does not need this memory.

## Install

1. Open the [list of macOS releases](https://github.com/teale-ai/teale-mono/releases?q=mac-v&expanded=true) and choose the newest `mac-v*` release that contains `Teale.dmg`. The link `releases/latest` can point at a release for Windows and Linux only.
2. Download and open `Teale.dmg`.
3. Drag `Teale.app` into `/Applications` and start it.

Or install from Terminal with the `install.sh` attached to that release. It installs exactly that release and checks `Teale.zip` against the release's `checksums.txt`. It also links the command-line tool and can replace a file at `/usr/local/bin/teale`, so check first whether you have one there.

Replace `mac-vYYYY.MM.DD.HHMM` with the tag of the release before you run this:

```bash
curl -fsSL https://github.com/teale-ai/teale-mono/releases/download/mac-vYYYY.MM.DD.HHMM/install.sh | sh
```

## If macOS blocks the first start

The Mac release is signed with a Developer ID but not notarized, so macOS may say that it cannot check the app.

1. Right-click `Teale.app` and choose **Open**.
2. If that is not enough, go to **System Settings > Privacy & Security** and click **Open Anyway**.

## First start

1. The app opens on a simple view. Choose **Open settings and advanced tabs** to see all tabs.
2. Open **supply**. Use the recommended model or pick one from the catalog, and wait until it is downloaded and loaded.
3. Open **teale** and start a chat.

Teale also puts an icon in the menu bar.

## Local API

The app answers on this address while it runs:

```text
http://127.0.0.1:11435/v1
```

See [Quickstart: API](quickstart-api.md).

## The command-line tool

The release contains a command-line tool, `teale`. The Terminal installer links it for you. After installing from the DMG, link it yourself. If there is already a file at `/usr/local/bin/teale`, the first command stops and leaves it as it is:

```bash
sudo ln -s /Applications/Teale.app/Contents/MacOS/teale-cli /usr/local/bin/teale
teale status
```

## Uninstall

Move `Teale.app` to the Trash.

:::warning

The folder `~/Library/Application Support/Teale` holds your downloaded models and also the key of your device wallet. If you delete the key, you lose direct access to the credits in that wallet. Move the credits first: see [Wallet and payments](../guides/wallet-and-payments.md). If this Mac is still linked to an account, another device on that account can sweep them into the account wallet.

:::

To remove models, settings and the wallet key as well:

```bash
rm -rf ~/Library/Application\ Support/Teale
```

## Next steps

- [Quickstart: Chat](quickstart-chat.md)
- [Quickstart: API](quickstart-api.md)
- [App overview](../guides/app-overview.md)
