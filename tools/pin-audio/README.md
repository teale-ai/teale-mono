# PIN audio enrollment tools

Enroll a box into a Private Inference Network as a requester only (no supply,
no exit) and add its audio grant to the gateway's private audio roster, the
`TEALE_AUDIO_PIN` Fly secret read by `gateway/src/handlers/audio_relay.rs`.
Any number of boxes, up to the gateway's 64 requesters; no box is special.

Needs Node 22 or later, Python 3 and libsodium (`libsodium.so.23`, or the
Homebrew `libsodium.23.dylib`). No npm packages. Run the tools from a checkout
of this repository: the operator tools read `gateway/gateway.toml`, and the
box's `prove` checks `protocol/tests/fixtures/noise_vectors.json`.
`requester.cjs`, `operator.cjs` and `roster.cjs` stop on the first failed
check with exit code 1. After a release operation, read the `Remote`, `Local`
and `Next` lines before retrying. Run `flyctl` commands on the release host
and `node roster.cjs` commands on the operator machine.

## Files

| File | Runs on | What it does |
|---|---|---|
| `requester.cjs` | the box | its identity, the sealed request, joining, signed sync, the end-to-end proof |
| `operator.cjs` | operator machine | operator identity, inventory, invite, approve, verify |
| `roster.cjs` | operator machine | rehearse, stage, activate and show the gateway roster |
| `roster-release.py` | release host | fed one JSON request on stdin by `roster.cjs`; drives `flyctl` and `gh` |
| `discover.cjs` | operator machine | checks the supplier is on the relay and offers transcription; no inference sent |
| `proof.cjs` | the box | one encrypted synthetic request to the supplier, used by `requester.cjs prove` |
| `envelopes.cjs` | both | sealed, signed envelopes and the label rule |
| `wire.cjs` | the box | Noise_IK initiator (`docs/pin-noise-protocol.md`), checked against the golden vectors before each use |
| `config.cjs` | operator machine | loads and checks the operator configuration |
| `operator.example.json` | | synthetic operator configuration |
| `test-*.cjs` | anywhere | offline tests, synthetic identities |

## Labels

A label names one box in the network and is its display name there. It is
1 to 32 characters: an ASCII letter first, then letters, digits or dashes
(`^[A-Za-z][A-Za-z0-9-]{0,31}$`). Labels are unique within a network
regardless of case. Every command that takes a label checks this shape and
nothing else.

## What stays where

| Machine | Holds | Never leaves it |
|---|---|---|
| Box | `~/.teale-pin-requester/` (mode 700): `identity.json` (Ed25519 device key and X25519 exchange key, 600), `audio.next` (the audio grant, 400), `network.json` (PIN id and supplier from the invitation), `enrollment-public.json` (the operator's contact) | `identity.json`, `audio.next` |
| Operator machine | the configuration file, the API key file, `stateDir` (operator identity and roster receipts), the contact file, the pilot verifier file | the API key, `stateDir` |
| Release host | nothing from these tools; `flyctl` and `gh` signed in as the operator | Fly and GitHub credentials |
| Gateway | `TEALE_AUDIO_PIN`: `{"pin_id": …, "requesters": [{"device_id": …, "grant_sha256": …}]}`, then `"qwen_suppliers": [{"supplier_id": …, "supplier_public_hex": …}]` only while a shared Qwen list is set | |

What does travel: the box's fingerprint (32 hex characters, read out over a
channel other than the one carrying files), the sealed request and the sealed
invitation (opaque, safe on any channel), the operator's contact file (public
keys and the network name), and the roster value (device ids and grant
digests) from the operator machine to the release host. The grant itself only
ever leaves the box as its SHA-256 digest, inside the sealed request.

## Operator configuration

`operator.cjs`, `roster.cjs` and `discover.cjs` read the JSON file named by
`TEALE_PIN_OPERATOR_CONFIG`. It must be a regular file owned by the operator,
mode 600, one link. Relative paths for `apiKeyFile`, `stateDir`, `contactFile`
and `pilotVerifierFile` start at the configuration file's directory.
`release.command` starts on the operator machine. The release PATH and supplier
CLI paths resolve on the release host. All fields are required except
`qwenSuppliers`; `operator.example.json` is a synthetic example.

| Field | Meaning |
|---|---|
| `network` | the PIN network's name, exactly as the gateway shows it |
| `ownerEmails` | the operator account emails accepted (any case) |
| `apiKeyFile` | file (600) holding the operator's gateway API key |
| `stateDir` | directory (700) for the operator identity and roster receipts |
| `contactFile` | where `operator.cjs init` writes the public contact |
| `pilotVerifierFile` | file (600) holding the `grant_sha256` of `TEALE_AUDIO_PILOT`, which no roster grant may equal |
| `supplier.name`, `supplier.deviceId` | the supplier's display name in the network and its device id; the id must be in `gateway/gateway.toml` `allowed_node_ids` |
| `release.command` | command prefix that reaches the release host; `[]` runs it locally. Over ssh, keep it non-interactive, pinned and without forwarding, as in the example: `BatchMode=yes`, `StrictHostKeyChecking=yes`, `ConnectTimeout=8`, `ClearAllForwardings=yes`, `ForwardAgent=no` |
| `release.path` | `PATH` entries on the release host for `flyctl`, `gh`, `curl` (`~` allowed) |
| `release.flyApp`, `release.githubRepo` | the gateway's Fly app and its GitHub repository (`owner/name`) |
| `release.requiredCommit`, `release.requiredPulls` | main must contain this commit and the list must name 1–32 merged pull requests |
| `release.minRelease` | lowest acceptable Fly release number |
| `release.supplierCli`, `release.supplierAppVersion` | the supplier app's CLI as run on the release host (the tool appends `--json status`), and text its reported `appVersion` must contain |
| `release.healthUrl` | the gateway's health URL, checked after a deploy |
| `qwenSuppliers` | optional: 0 to 4 Qwen Macs `{"name", "deviceId"}` that every box's automatic voice note asks first, names and ids distinct; absent means none. It reaches the gateway only through `stage --suppliers` and `activate --suppliers` (below) |

## Commands

On the box:

```
node requester.cjs init                          # create the identity; no network calls
node requester.cjs fingerprint                   # print the device fingerprint
node requester.cjs request <label> <request>     # write the sealed request
node requester.cjs accept <label> <invitation>   # join with the sealed invitation
printf '%s' "$CODE" | node requester.cjs join <label>   # join with a bare code on a pipe instead (no prove)
node requester.cjs status                        # membership: active, pending, disabled or none
node requester.cjs sync                          # verify the signed netmap: active, requester only
node requester.cjs prove <proof-settings.json>   # one synthetic request end to end (below)
```

On the operator machine:

```
node operator.cjs init                                        # operator identity and contact file
node operator.cjs inventory [<device-id>]                     # admin, network and supplier checks, or one membership
node operator.cjs invite  <label> <fingerprint> <request> <invitation>
node operator.cjs approve <label> <fingerprint> <request>     # requester only, then approve
node operator.cjs verify  <label> <fingerprint> <request>     # active, synced, no supply or exit
node roster.cjs rehearse                                      # dry run with disposable input
node roster.cjs stage    <label> <fingerprint> <request> <main-sha> <release>
node roster.cjs activate <label> <fingerprint> <request> <main-sha> <release>
node roster.cjs stage    --batch <manifest.json> <main-sha> <release>   # several boxes, one release
node roster.cjs activate --batch <manifest.json> <main-sha> <release>
node roster.cjs stage    --suppliers <main-sha> <release>               # set the shared Qwen list from the configuration
node roster.cjs activate --suppliers <main-sha> <release>
node roster.cjs show <receipt>                                # labels and SHA-256 of the configured value
node roster.cjs show <receipt> --show-value                   # labels, then the exact value
node roster.cjs pending [<attempt-id>]                        # inspect the pending or an archived attempt
node roster.cjs recover [<previous-receipt>|absent]            # reconcile against Fly
node roster.cjs rollback <previous-receipt>|absent            # restore a sealed value or remove the roster
node roster.cjs rollback <previous-receipt> --reimport        # explicitly restore bytes whose Fly digest changed
node roster.cjs recover --verified-live <source-receipt> <observed-receipt> <release>
node discover.cjs [--private]
```

`<main-sha>` is the commit on main the gateway runs, and `<release>` is the
live Fly release number. Both must still match when the command runs.
A tools-only main commit cannot meet the deployment gate for its own SHA.
The Rust workflow filters push paths, and the gateway workflow skips its
deploy job when its inputs have not changed. Enrollment waits for a main
SHA with both successful workflows and a successful deploy job.

### Order of merges

The gate (`roster-release.py`, main and deployment) asks for the `rust`
push run and the `gateway-deploy` run of `<main-sha>` itself, and for that
run's `fly-deploy` job to have succeeded. `.github/workflows/rust.yml` runs
on a push only when `cli/`, `node/`, `protocol/`, `gateway/`, `stress/`,
`Cargo.toml`, `Cargo.lock` or itself changed; `gateway-deploy.yml` follows
it and runs `fly-deploy` only when its `DEPLOY_PATHS` changed. So while a
commit that touches only `tools/` is the head of main, `stage` and
`activate` stop at main and deployment for every SHA: the head has no such
runs, and an older SHA is not main. Merge tool changes
before or together with a gateway change, or wait for the next gateway
deploy before enrolling. A gateway change that the roster value needs (such
as one that knows `qwen_suppliers`) belongs in `release.requiredCommit`.

### Several boxes at once

`--batch` stages and activates several boxes as ONE change: one pending
record, one import, one staging receipt, then one deploy, so the gateway
restarts once. The manifest is a JSON array of 1 to 32 objects with exactly
`label`, `fingerprint` and `request`, in the order the rows are added:

```
[{"label": "Box-1", "fingerprint": "<32 hex>", "request": "requests/box-1.bin"},
 {"label": "Box-2", "fingerprint": "<32 hex>", "request": "requests/box-2.bin"}]
```

`request` is a relative path (1 to 200 characters, no control characters)
from the manifest's own folder. The manifest is read like a request file:
a regular file of the operator, one link, not a symbolic link, not empty,
at most 16384 bytes. Every entry is opened and checked as one box's request
is, and every row, old and new, is verified as an active, synced, requester-only
member, all before anything is written. One failing box stops the whole
stage: no pending record, no receipt and no change at Fly. The `Stopped at`
line then ends with the entry's position (`roster: entry 2`) or the label of
the row that failed verification. The 24-hour rule holds for every request
in the manifest through `activate`, so a batch is as young as its oldest
request. The staging receipt records `added`, the number of entries.
`activate --batch` needs the same manifest: the same entries in the same
order. A batch stage cannot be activated by the five-argument form, nor
the reverse; a running total past 64 requesters is refused whole.

### The shared Qwen list

`stage --suppliers` keeps the live rows and replaces only the list: each
configured `qwenSuppliers` entry, in order, must match exactly one member of
that display name whose `deviceId` and `nodePubkey` are the configured id,
`active`, serving models, offering no exit, with a well-formed `wgPubkey`, and
the id must be in `gateway/gateway.toml` `allowed_node_ids`. The value lists
`{"supplier_id": <deviceId>, "supplier_public_hex": <wgPubkey>}`, the key the
gateway matches when it hands a note to that Mac. Counting the configured
supplier as one more Mac, at most four distinct Macs with distinct keys,
and none may be a requester. Unlike the supplier, the owner account is not
checked for these Macs. The roster must be deployed; a list equal to the
live one (none equals empty) is refused before anything is written. Its
receipt records `added` 0. `activate --suppliers` resolves the configuration
again and needs the staged list. Box stages, batches and `rehearse` carry
the live list unchanged; `activate` deploys the staged one. Empty
`qwenSuppliers` followed by `stage --suppliers` removes the list.

The gateway checks more than the tool can (`gateway/src/handlers/audio_pool_config.rs`):

- the four-Mac cap and the distinct-key rule also count the primary Mac,
  whose id and key are in `TEALE_AUDIO_PILOT`; the release host only sees
  that this secret exists;
- at start the gateway checks every Mac's key against its own secret key:
  a key that is the gateway's own, not contributory, or another Mac's under
  a different encoding stops the audio routes;
- a gateway build that does not know `qwen_suppliers` refuses the whole
  value and runs without audio: set `release.requiredCommit` to a commit that
  has the key before the first `stage --suppliers`;
- a Mac that is no longer active with that key when a note arrives is only
  skipped; audio stays on.

`prove` needs the box to have joined with `accept`: the sealed invitation is
what binds the box to the PIN id and supplier it later checks in the netmap.
A box that joined with a bare code can `sync` but not `prove`.

## Moving an existing installation

Keep the operator and requester identities, grants, network bindings and
receipts in their existing directories. Point the operator configuration
at the existing files and skip both initialization commands. Add the exact
network name as `network` to the operator's existing public contact,
alongside `deviceID` and `wgPubkey`. Copy that updated contact to each
box at `~/.teale-pin-requester/enrollment-public.json`. Existing signed
requests, invitations and roster receipts keep their formats.

## Order of an enrollment

1. Operator, once: write the configuration, run `operator.cjs init`, and give
   the contact file to each box's owner.
2. Box: `requester.cjs init`, copy the contact file to
   `~/.teale-pin-requester/enrollment-public.json`, run
   `requester.cjs fingerprint` and read the fingerprint out to the operator
   by voice or another channel the files do not use.
3. Box: `requester.cjs request <label> request.bin`, send `request.bin`.
4. Operator: `operator.cjs invite <label> <fingerprint> request.bin invitation.bin`,
   send `invitation.bin` back. Every operator command that reads the request
   accepts it for 24 hours after it was made, through `activate`; past that,
   the box runs `request` again (same grant, new time).
5. Box: `requester.cjs accept <label> invitation.bin` within 30 minutes.
   The box is now pending.
6. Operator: `operator.cjs approve …`. The box is an active requester only.
7. Box: `requester.cjs sync`. Operator: `operator.cjs verify …`.
8. Operator: `roster.cjs rehearse`, then `roster.cjs stage …`, then
   `roster.cjs activate …` with the same arguments. For several boxes,
   one `stage --batch <manifest.json> …` and one `activate --batch` with the
   same manifest, each box having passed steps 2 to 7.
9. Box: `requester.cjs prove <proof-settings.json>`. The grant in
   `~/.teale-pin-requester/audio.next` is now the box's audio credential;
   hand it to the box's audio client the way that client expects.

## A Mac as a sender

A Mac sends voice notes with the `teale transcribe` command inside the Teale
Mac app. Its enrollment is the one above, step for step, run on the Mac under
the account that will send. The Mac needs Node 22, Apple's `/usr/bin/python3`
and Homebrew's libsodium, which `envelopes.cjs` looks for in `/opt/homebrew/lib`
and `/usr/local/lib`.

After step 9, `node requester.cjs place` copies the grant from
`~/.teale-pin-requester/audio.next` to
`~/Library/Application Support/Teale/teale-audio-transcription.credential`
(mode 400), where the command reads it. It makes the `Teale` folder (mode 700)
if it is missing and makes no network call. It runs only on a Mac, and only
when `$HOME` is the account's own home folder. If a different file already
stands there, it stops and changes nothing; replacing it is done by hand for
now.

The sender identity is the tool's own, in `~/.teale-pin-requester`. The Mac
app's device identity is never enrolled as a sender: a sender that is also a
supplier makes the gateway's list invalid, and the tools refuse it. A Mac that
both supplies and sends keeps the two identities apart.

On a Mac, `/tmp` and `/var` are links, and the command follows no link. Name a
voice note by its real path: `/private/tmp/note.opus`, or a file under
`/Users/...`.

## Roster guards

`roster.cjs` and `roster-release.py` refuse to go on unless:

- one staged change: no Fly secret is pending, except `TEALE_AUDIO_PIN`
  alone between `stage` and `activate`;
- receipts preserved: each successful stage seals a completed receipt to the operator as
  `stateDir/roster-<receipt>.sealed` (`<receipt>` is the SHA-256 of Fly's
  digest of the value), and the next change starts from the live value's
  receipt, keeping every existing requester;
- every requester in the new roster is an active, synced, requester-only
  member; labels, device ids and grants are unique and no grant equals the
  pilot's; 1 to 64 requesters;
- a batch is all or nothing, and its activation matches its manifest;
- the Qwen list is set only by `--suppliers`, from live members as above;
- supplier not busy: the supplier app reports the expected version, a
  connected relay, a running server and no work in hand;
- deployment verified: main is `<main-sha>`, the required pull requests are
  merged, main contains `requiredCommit`, the `rust` and `gateway-deploy`
  workflows and the `fly-deploy` job succeeded on it, the live release is
  `<release>` with passing checks; after the deploy, a newer release and a
  health URL returning HTTP 200 with JSON status `ok`;
- voice notes on: a health reply with `"audio": "off"` (the gateway refused
  its audio settings at start) stops `activate`, `rollback` and `recover`
  at `voice notes off`, and `activate` names `node roster.cjs rollback
  <previous-receipt>`. Any value other than `on` fails the check. A gateway
  older than that field answers without it: accepted, and the success line
  ends with `Voice notes not checked.`;
- other settings untouched: every other secret's status and digest is the
  same before and after, and `TEALE_AUDIO_PILOT` is present.

## Interrupted staging or deployment

Before issuing a write, the operator seals the proposed roster, previous
inventory fingerprint, app, release and rollback target in
`stateDir/roster.pending` and flushes the file and directory. The operator
holds the state directory lock until the command finishes. A pending record
blocks `rehearse`, `stage` and `activate`.

On the release host, every helper takes an exclusive, nonblocking lock on
`~/.teale-roster-<app>.lock`. Use the same release account, home directory
and host for all commands for an app, including local and SSH invocations.
The pending record identifies this lock. Keep the file in place and use
the original release account when recovering. Use filesystems supporting file locks and fsync.
Fly writes inherit the open lock file. A writer can finish after the local
270-second timeout, terminal disconnect or parent exit. A one-use reservation
prevents a delayed SSH request from writing after recovery has observed the
release. Before switching from an older tool, quiesce older operators, release
helpers and their Fly children on the release host. Reconcile any open legacy record with the previous tool after
confirming both hosts are idle. The new tool can display a legacy pending
record and refuses to archive it or start a rollback against it. Existing
completed receipts continue to work. Keep CI deploys and other independent writers idle during reconciliation.
Once a shared Qwen list is live, only this version of the tools or a later one
may stage, activate or roll back. An older copy knows no list: it would stage
the roster without it, which drops the list for every box.

1. After an interrupt, timeout or lost response, run `node roster.cjs pending`.
   It opens the sealed intent and tries a fresh observation. A busy release host
   reports that its current state is unknown. Wait for the command to finish and
   run `node roster.cjs recover`. A killed process or disconnected terminal can
   leave only the sealed record as evidence.
2. Recovery cancels any outstanding reservation before reading the inventory,
   release, machine checks and, for a live or absent roster, HTTP health. It can
   archive a restored baseline or an observed roster matching a completed
   staging receipt for the exact intent. An unfamiliar staged digest needs a
   rollback. The output names the observed state, any outstanding verification
   and the next command. A successful recovery prints the command to inspect
   its sealed archive.
3. Older staging receipts omit the predecessor. Use operator records to identify
   the previous receipt. For an already restored baseline, use
   `node roster.cjs recover <previous-receipt>` or `node roster.cjs recover absent`.
   A failed health check leaves the attempt open. Fix health and retry recovery,
   or run the rollback command.

## Rolling back a roster change

Rollback deploys the exact value of the receipt named, Qwen list included,
or removes the first roster. Rolling back past the `stage --suppliers`
receipt takes the list away from every box; rolling back to it brings that
list back. PIN
membership is independent. Remove or disable the box in the network if it
should also lose membership. A staged change can go live with any app deploy.

1. Open the earlier sealed receipt with `node roster.cjs show <previous-receipt>`.
   Check its labels and SHA-256. If the pending change was the first roster,
   the target is `absent`. The gateway then serves the pilot grant alone until
   it expires.
2. Run `node roster.cjs rollback <previous-receipt>` or
   `node roster.cjs rollback absent` on the operator machine. The tool records
   the rollback target before the remote write, preserving any interrupted
   enrollment. Under the release lock it imports the sealed bytes through
   stdin, or issues a staged unset. It checks the staged status, digest for a
   restored value, release and all other secrets before deploying. It checks
   the resulting newer release, machine checks, inventory and HTTP health.
   Use this command for rollback in both local and SSH modes. An interrupt
   leaves an inspectable record.
3. Run `node roster.cjs recover` to reconcile the result. A recorded rollback
   requires its restored target. Then run `node roster.cjs rehearse` to
   confirm the live receipt opens.

### If Fly reports a different digest for the same value

On the release host inspect `flyctl secrets list -a <app> --json` and
`flyctl status -a <app> --json`. Check the app, sole running machine, release,
roster status, and unchanged, deployed non-roster secrets against the pending
record. Review the labels and value hash of the known sealed source with
`node roster.cjs show <source-receipt>` on the operator machine.

If an older manual rollback left no pending record, start a guarded rollback
of the known previous receipt to record its target. If an ordinary rollback stopped at a changed **staged** digest, run
`node roster.cjs rollback <previous-receipt> --reimport` after those checks.
This explicitly re-imports the exact sealed bytes and deploys that import.
The pending record stays open. If the roster is already **Deployed**, proceed
directly to the value check.

Run `node roster.cjs recover --verified-live <source-receipt> <observed-receipt> <release>`.
Use the receipt and release from the current observation printed by `pending`.
The source must be the saved rollback target or the staging receipt of the
pending activation. The release account needs Fly SSH console access for this
exceptional check. The helper hashes the value inside the identified gateway
machine, compares it to the sealed source, rechecks the machine, release,
inventory and health, then binds the observed digest to the verified rows
and archives the record. Only a hash crosses console stdout. A failed check
keeps the record. This command accepts only a deployed value.

Adding a rolled-back box again later, under its old label or a new one, is an
ordinary `stage` and `activate`. For a new label the gateway membership
must already show that exact display name. A reused Fly digest can replace
an earlier receipt only for the same configured value.

## Proof settings

`requester.cjs prove` reads a JSON file (mode 600) with three fields:

```
{
  "supplierHost": "192.0.2.10",
  "socksPort": 1080,
  "supplierStatus": ["/usr/local/bin/example-supplier-status"]
}
```

- `supplierHost`: the IPv4 address of the supplier's `lan` endpoint in the
  signed netmap.
- `socksPort`: a SOCKS5 proxy on 127.0.0.1, with UDP ASSOCIATE, that reaches
  that address.
- `supplierStatus`: a command run on the box that asks the supplier about
  this requester. It reads one JSON object on stdin: the SHA-256 hex digests
  `network` (PIN id), `gateway` (gateway key), `requester`, `supplier`
  (device ids), `requesterKey`, `supplierKey` (exchange keys), and `receipt`
  (empty, or the synthetic request's id). It prints
  `{"connected": bool, "known": bool, "confirmed": bool}`: the supplier has
  an authenticated session with this requester, has seen it on the relay,
  and has served exactly one PIN request with that id.

## Envelope format

A libsodium sealed box to the addressee's X25519 key, holding a 64-byte
Ed25519 signature followed by the signed JSON
`{"purpose", "from", "to", "payload"}`. `purpose` is the network name in lower
case followed by `-audio-v1`. Names that differ only in case share a purpose.
A different lowercase name fails the purpose check. `from` and `to` are `{"deviceID", "wgPubkey"}`. The opener checks the
signature against `from.deviceID`, that `to` is itself, and that `from`
matches the expected fingerprint or contact. Payloads:

- request: `{"action": "enroll", "label", "grant_sha256", "created"}`
- invitation: `{"action": "join", "label", "pinId", "supplier", "grant_sha256", "joinCode", "created"}`
- roster receipt (sealed by the operator to itself): `{"receipt", "pinId", "rows", "merge", "version"}`, plus `previousReceipt` for new receipts, `added` for a batch or `--suppliers` stage, and `qwenSuppliers` (the settings entries) while a list is set; the pending record carries `qwenSuppliers` the same way. Receipts and records without them have no list

## Tests

Offline, with synthetic identities, a mocked gateway and fake `flyctl`, `gh`,
`curl` and supplier CLI:

```
cd tools/pin-audio
node wire.cjs && node test-pair.cjs && node test-pair-cli.cjs && node test-three-labels.cjs && node test-roster.cjs
```

- `wire.cjs`: the Noise vectors in both directions; a changed handshake, a
  corrupted packet and a replay are refused.
- `test-pair.cjs` checks two synthetic pairs, sealed packet and role checks,
  an expired payload with a test TTL, and a mocked membership read-back.
- `test-pair-cli.cjs` runs the requester CLI with a mocked gateway. Its
  status and signed-sync cases start with separate membership fixtures.
- `test-three-labels.cjs` checks three label shapes, duplicate submissions,
  the 64-row sealed receipt and refusal of a 65th row, a batch past 64
  refused whole, and 64 rows with four Qwen suppliers in one receipt.
- `test-roster.cjs` exercises three enrollments, required release gates,
  pending records, approval failure diagnostics, receipt replacement and the
  locked rollback flow, including staged unset. Its `testReleaseFaultMatrix`
  checks stage and activate against ambiguous statuses, local write failures,
  an unhealthy release, lost replies and malformed run IDs. It checks the
  observed state and diagnostics at each failure. Staging has no post-deploy
  health check. The interruption cases hold a writer open, stop its caller
  or helper, then exercise recovery before and after the writer finishes.
  A prefixed transport also delays startup until after recovery. A separate
  case changes the digest on re-import and checks the live-value recovery.
  `testBatchAndQwen` runs manifest shapes, a three-box batch, all-or-nothing
  failures, mismatched activations, the configuration field, `--suppliers`
  with every resolution failure and the exact value bytes, the list carried
  by later stages, the health `audio` field, rollback with and without the
  list, a live-value recovery with the list, and the release host's list
  rules called directly.
