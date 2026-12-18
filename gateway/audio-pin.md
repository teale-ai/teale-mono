# Audio PIN administration

This is the configuration contract for the gateway. The administrator
needs authenticated PIN management access, a trusted enrollment contact,
a protected settings store and permission to restart the gateway. Use
the site's enrollment tool for signing and sealing. This procedure
does not provision an administrator or specify a production secret store.

## Prepare the settings privately

Build both JSON objects in a protected workspace and submit them directly
through the deployment platform's secret input. Keep values out of shell
arguments, history, support tickets, build output and version control.
Use the exact field names below. Unknown fields invalidate the configuration.

* `TEALE_AUDIO_PILOT` supplies `supplier_id`, the supplier's
  `supplier_public_hex` (its WireGuard public key), `gateway_secret_hex`
  (the gateway's private key), `grant_sha256` and `expires_unix`.
  Use independent identities. Verify the public keys at both ends over
  a trusted channel. The grant verifier is the SHA-256 of the exact
  bearer bytes without a trailing newline. Keys and digests are nonzero
  32-byte values represented in hex. A pilot grant must expire within
  the next 24 hours, in Unix seconds. A restart cannot extend its life.
* `TEALE_AUDIO_PIN` adds a canonical UUID `pin_id` and a `requesters`
  array of 1–64 objects, each with `device_id` and `grant_sha256`.
  Use lowercase hex device identities. Every device and verifier must be
  distinct, including the supplier and pilot. The gateway still requires
  the pilot object for transport settings. A valid private configuration
  can continue after pilot expiry. Omit the PIN setting if there are no
  private requesters. An empty array disables the configuration.

## Add a requester

1. Have the unprivileged requester generate its identity and credential
   locally. Verify the device fingerprint over an authenticated independent
   channel. Open the sealed request with the designated administrator tool.
   Match the signature, intended recipient, purpose, freshness and chosen
   label. Reject reused, expired or mismatched requests.
2. Issue a restricted invitation on the intended PIN. Bind the sealed
   reply to the verified device, label, network, supplier and grant
   verifier from the request. Never ask for the raw credential.
3. Match the resulting pending member by device key. Disable model serving
   and exit access before activation. Confirm an active requester-only
   sync and an active supplier on the same PIN. Both node keys must
   equal their device identities. The supplier must serve models and
   its WireGuard public key must match the configured pin.
4. Add that device and verifier to the protected requester list. Retain
   all unrelated entries. Validate the complete pair of settings before
   replacing either. Coordinate the restart below, then test with a
   synthetic note and check zero cost.

## Restart, rotate or remove

The gateway reads both settings at startup. Pause intake, drain existing
jobs, stage both settings as one revision and restart the single gateway
in a quiet window. Check /health and the startup log for
`audio pilot disabled`, then require a successful synthetic transcription.
A healthy HTTP endpoint alone does not prove audio is enabled.

For rotation, issue a new independent credential locally and confirm the
new verifier through the sealed exchange. Replace the verifier for the
same device, restart, switch the protected requester file and persistent
restore source, then confirm the old grant is denied. Do not duplicate a
device in the list. For transport key rotation, coordinate both peers'
pins in the same window. Never roll back to compromised material.

To remove access, disable the member through the PIN administrator first.
Check that the old grant is denied, remove its entry and restart. If the
last entry is removed, also check whether the pilot must be expired or
audio disabled entirely. Retire the device's restore source and key
material under the local disposal policy. Never edit membership rows by
hand.
