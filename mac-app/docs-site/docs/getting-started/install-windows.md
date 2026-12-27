---
title: Install on Windows
description: "Install the Teale app on Windows 10 or 11: download the installer, load an open model and find the local API address."
---

# Install on Windows

## Requirements

- **Windows 10** (version 1809 or later) or **Windows 11**, on x64 hardware
- Administrator rights for the installer
- Enough memory for the model you want to run. See [which models fit](../guides/manage-models.md#which-models-fit-on-windows-and-linux). A network model runs on another machine, so it does not need this memory.

## Install

1. Open the [list of desktop releases](https://github.com/teale-ai/teale-mono/releases?q=teale-&expanded=true) and choose the newest `teale-*` release that contains `Teale.exe`. The link `releases/latest` can point at a release for macOS only.
2. Run `Teale.exe`. It installs Teale as a Windows service.
3. Open **Teale** from the Start menu.

## First start

1. The app opens on a simple view. Choose **Open settings and advanced tabs** to see all tabs.
2. Open **supply**. Use the recommended model or pick one from the catalog, and wait until it is downloaded and loaded.
3. Open **teale** and start a chat.

## Local addresses

| What | Address |
|---|---|
| Model API | `http://127.0.0.1:11436/v1` by default; the **demand** tab shows the one in use |
| App API | `http://127.0.0.1:11437/v1/app` |

See [Quickstart: API](quickstart-api.md) and the [API reference](../api/index.md).

## Next steps

- [Quickstart: Chat](quickstart-chat.md)
- [Quickstart: API](quickstart-api.md)
- [App overview](../guides/app-overview.md)
