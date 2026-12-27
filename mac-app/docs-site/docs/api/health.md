---
title: Health Check
description: "GET /health tells you whether the local model server answers. Addresses for macOS, Windows and Linux, and the reply to expect."
---

# GET /health

Tells you whether the model server is running.

```bash
curl http://127.0.0.1:11435/health
```

```json
{"status":"ok"}
```

On Windows and Linux, use port `11436`, or the one shown in the **demand** tab.

The endpoint needs no key by default. If you have [opened the Mac app to your local network](index.md#opening-the-mac-app-to-your-local-network), it needs one like every other request.

The app control address on port `11437` has no `/health`. Use [`GET /v1/app`](app-snapshot.md) there.
