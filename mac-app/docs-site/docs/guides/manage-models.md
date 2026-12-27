---
title: Manage Models
description: "Download, load, and organize the models Teale uses for inference. Teale supports GGUF models via llama.cpp and MLX models for Apple Silicon."
---

# Manage Models

The app separates two things:

- **supply** holds the models you can download and run on your own computer.
- **demand** and the chat in **teale** show the network models that are loaded on a connected machine. A model in the list can still be busy or unavailable.

## Local models

In **supply** you can download a model, load it into memory and unload it. The recommended model is the app's own choice for your computer's memory.

A model answers only while it is loaded.

### Which models fit on a Mac

The app offers a model when it fits into three quarters of the Mac's memory, and leaves at least 4 GB for the system.

| Memory | Largest model in the catalog that fits |
|---|---|
| 8 GB | Llama 3.2 1B |
| 16 GB | Qwen 3.5 9B |
| 24 GB | Phi 4 14B |
| 32 GB | Gemma 3 27B |
| 48 GB | Qwen 3 32B |
| 64 GB | Qwen 3.6 27B, 8-bit |

### Which models fit on Windows and Linux

| Memory | Models in the catalog |
|---|---|
| 16 GB | Hermes 3 8B, Llama 3.1 8B |
| 24 GB | also Qwen 3 8B |
| 32 GB | also Mistral Small 3.2 24B |
| 64 GB | also Llama 3.3 70B |

The recommended model can be a smaller one, because the app keeps some memory free.

## Network models

The list shows models that are loaded on a connected machine, so it changes as machines load or unload models. The gateway can send your request to a machine that has the model loaded, or to one that can load it.

The table **teale network models** in **demand** shows for each model:

- name and context length
- number of machines that have it loaded
- time to the first token and tokens per second, where measured
- the rate for input and for output

A network model receives your request in plain text on the machine that serves it. Do not send what you would not send to a third party.

## Next steps

- [Quickstart: Chat](../getting-started/quickstart-chat.md)
- [Model management endpoints](../api/app-models.md)
