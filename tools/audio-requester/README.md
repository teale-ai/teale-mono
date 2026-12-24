# Enroll an audio requester

Use Linux with Node 22 or later, /usr/bin/python3 and libsodium.so.23.
Run as the unprivileged requester account. Run `node --test labels.test.cjs`
for offline argument and invitation checks. The tests never enroll a device.

1. Run `node pin-requester.cjs init` once. Keep the private directory
   `~/.teale-pin-requester` at 0700. Never copy the signing or exchange keys.
2. Obtain the administrator's verified public contact independently. Fill in a
   private copy of `enrollment-public.json` in that directory, owned by the
   requester, mode 0600. Set `network` to the expected PIN name and `purpose`
   to the exact envelope purpose agreed with that administrator. Both public
   keys are 32 bytes in lowercase hex. The empty template fails closed.
3. Choose a nonempty display label (up to 128 UTF-8 bytes, no surrounding
   whitespace or control characters). Run
   `node pin-requester.cjs request "$label" "$outgoing"`. Send only that sealed
   file to the administrator and confirm the fingerprint independently.
   Keep `audio.next` private. Repeating the request reuses this credential.
4. Run `node pin-requester.cjs accept "$label" "$incoming"` with the sealed reply
   within 30 minutes. Use a new output filename for each request. Confirm
   pending membership with `node pin-requester.cjs status`. After activation
   run `node pin-requester.cjs sync` and require active requester-only status.
   Stop on any mismatch. The separate `join "$label"` mode takes a join code
   from a protected pipe and does not perform sealed audio enrollment.

Never pass a credential or join code as an argument, print it or place it
in this checkout. The label selects a display name. Authorization depends
on the signed invitation, the registered verifier and active PIN membership.
