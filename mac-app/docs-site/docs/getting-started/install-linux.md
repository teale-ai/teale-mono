---
title: Install on Linux
description: "Install the Teale desktop app on Linux x86_64: the packages it needs, how to check the download, and where it keeps its files."
---

# Install on Linux

## Requirements

- **Linux x86_64** with a graphical desktop
- A systemd user session, for the background service `teale-node`
- The WebKitGTK runtime libraries. On Ubuntu or Debian:

```bash
sudo apt-get update
sudo apt-get install -y libgtk-3-0 libwebkit2gtk-4.1-0 libsoup-3.0-0 libvulkan1 libxdo3 libayatana-appindicator3-1 xdg-utils desktop-file-utils
```

- Enough memory for the model you want to run. See [which models fit](../guides/manage-models.md#which-models-fit-on-windows-and-linux). A network model runs on another machine, so it does not need this memory.

## Install

1. Open the [list of desktop releases](https://github.com/teale-ai/teale-mono/releases?q=teale-&expanded=true) and choose the newest `teale-*` release that contains `Teale-linux-x86_64.tar.gz`. Download that file and `Teale-linux-x86_64-checksums.txt`. The link `releases/latest` can point at a release for macOS only.
2. Check the download and unpack it:

```bash
sha256sum -c Teale-linux-x86_64-checksums.txt
tar -xzf Teale-linux-x86_64.tar.gz
```

3. The installer writes a start file to `~/.local/bin/teale` and replaces any file with that name. Check whether you already have one:

```bash
ls -l ~/.local/bin/teale
```

4. Run the installer:

```bash
cd Teale-linux-x86_64
./install.sh
```

The installer copies Teale into your user profile, sets up the `teale-node` user service and opens the Teale window.

## First start

1. The app opens on a simple view. Choose **Open settings and advanced tabs** to see all tabs.
2. Open **supply**. Use the recommended model or pick one from the catalog, and wait until it is downloaded and loaded.
3. Open **teale** and start a chat.

## Local addresses

| What | Address |
|---|---|
| Model API | `http://127.0.0.1:11436/v1` by default; the **demand** tab shows the one in use |
| App API | `http://127.0.0.1:11437/v1/app` |

## Uninstall

:::warning

The uninstaller deletes the folder `~/.local/share/teale`. It holds your downloaded models and also the key of your device wallet. If you delete the key, you lose direct access to the credits in that wallet. Move the credits first: see [Wallet and payments](../guides/wallet-and-payments.md). If this computer is still linked to an account, another device on that account can sweep them into the account wallet.

It also deletes the settings in `~/.config/teale`, the logs in `~/.local/state/teale` and the start file `~/.local/bin/teale`. If you have set `XDG_DATA_HOME`, `XDG_CONFIG_HOME` or `XDG_STATE_HOME`, it deletes the `teale` folder there instead. Back up your settings first.

:::

There is no copy of the uninstaller in the installed folder. Run the one from the unpacked download:

```bash
cd Teale-linux-x86_64
./uninstall.sh
```

## Next steps

- [Quickstart: Chat](quickstart-chat.md)
- [Quickstart: API](quickstart-api.md)
- [App overview](../guides/app-overview.md)
