# teale-node for Linux servers

`teale-node` is the Teale supply node: it connects out to the Teale relay and passes the Teale requests it
receives to a model server on this machine. This package is the node alone, for servers without a desktop.
It does not include a model server.

**The machine needs** x86_64 Linux with glibc 2.35 or newer (Ubuntu 22.04 or newer) and OpenSSL 3
(`libssl.so.3`, `libcrypto.so.3`). No root, no desktop libraries. A systemd user session is optional.

## Check, unpack, install

    sha256sum -c teale-node-linux-x86_64-checksums.txt
    tar -xzf teale-node-linux-x86_64.tar.gz
    cd teale-node-linux-x86_64
    ./install.sh --no-backend

Run it as the user that will run the node. `install.sh` checks every file against `SHA256SUMS` and that
`bin/teale-node` starts here, installs it, writes a config only when there is none (an existing one is never
overwritten) and writes the systemd user unit `teale-node.service`. It does not start the node; add `--enable`
to enable and start the unit. Without systemd it prints the command that runs the node by hand.

Two modes:

- `--no-backend`: beside a model server you already run (for example vLLM), on `127.0.0.1`. A new config comes
  from `teale-node.server.example.toml`; edit every line marked `CHANGE` before the first start.
- no flag: the node starts `llama-server` itself, as `teale-node.example.toml` describes.

Switching modes keeps the config you have: compare it with the other example. Do not install this for a user
that has the Teale desktop app: both use the same unit and config file.

## Network, in the `--no-backend` mode with `[pin] enabled = false` (the server example)

Outbound:

- the relay, `wss://relay.teale.com/ws` (TCP 443): needed; it carries every request and answer.
- the gateway, `https://gateway.teale.com` (TCP 443; the relay's address with `relay.` changed to
  `gateway.`): every 10 s, for the wallet figures the local control API shows; not needed to serve.
- the gateway and `huggingface.co` (TCP 443): only when a local client asks the control API (account, sign-in,
  network models, wallet send, model download).
- your model server, `http://127.0.0.1:<[llama] port>`: needed.
- `http://127.0.0.1:11439`, a local privacy-filter helper: only when the control API's status is read.

Listening: `127.0.0.1:11437` (TCP, `[control] port`), the local control API. Nothing else. No inbound port
needs to be opened. With PIN on (the default when `[pin] enabled` is unset) the node also listens on a random
UDP port on `0.0.0.0`, sends STUN to `stun.l.google.com` and `stun1.l.google.com` and makes PIN calls to the
gateway, about every 66 s.

## Files

- Config: `~/.config/teale/teale-node.toml` (mode 0600).
- Identity key: `~/.local/share/teale/wan-identity.key` (0600), made at the first start. The node ID is its
  public key: keep the file, a new key is a new node. Each start logs it: `grep 'Node ID' <log> | tail -n 1`.
- State: `~/.local/state/teale/` (`logs/teale-node.log`, the model registry) and `~/.local/share/teale/`.

## Start, stop, uninstall

    systemctl --user start teale-node
    systemctl --user stop teale-node

A systemd user unit stops when its user logs out, unless lingering is on for that user
(`loginctl enable-linger <user>`; see loginctl(1)). `./uninstall.sh` stops and removes the unit and the
binary; it keeps the config, the identity key and the state, and prints where they are.
