# Install and remove a Linux audio requester

Use a Linux x86-64 CLI build that lists `transcribe` in `teale --help`.
Verify its checksum against the same release before installation. A desktop
bundle is unnecessary. Stop if the command or checksum is missing.

## Install

1. Provision the unprivileged `agent` account and its private home. Install
   the verified executable as `/home/agent/.local/bin/teale`, owner
   `agent:agent`, mode 0755. Configure the service to run as that user and
   invoke the absolute path. Check the help output as that user.
2. Enroll a distinct identity on the intended PIN as a requester only.
   Require a verified sync with model serving and exit disabled. The
   administrator must register the verifier for this device and confirm
   the gateway is ready before the cutover. Use one credential per device.
3. Keep a persistent, private copy of the enrolled 43-byte credential
   (`~agent/.teale-pin-requester/audio.next`) outside the checkout and
   ephemeral filesystem. Restrict its parent to 0700 and the file to 0400.
   Never put its bytes on a command line, in a log or in an environment
   variable. Confirm the source is a regular file owned by the requester,
   with a single hard link. Reject symbolic links and unexpected paths.
4. As root, use a root-owned directory `/etc/boxboxbox` that only root can
   write and the agent can traverse. Stage a **copy** in a fresh file in
   that directory, set owner `agent:agent` and mode 0400, then atomically
   rename it to `teale-audio-transcription.credential`. Do not link the
   files. Use a trusted installer that opens the source without following
   links and checks the open file before copying. Never add a newline.
5. Inspect metadata only. On GNU/Linux the following must report a regular
   file, agent:agent, mode 400, one link and 43 bytes. A symlink fails even
   if its target has the expected metadata.

   ```sh
   stat -c '%F %U:%G %a %h %s' /etc/boxboxbox/teale-audio-transcription.credential
   ```

## Startup, rotation and removal

If the system rebuilds /etc, make the protected copy step a required startup
dependency after persistent storage mounts and before the requester starts.
Repeat the metadata checks on every start. Keep the requester stopped on
failure. Exercise a cold start with synthetic audio before enabling traffic.
Run `teale transcribe "$clip" --json` as the agent on a short synthetic
clip and check the expected words and zero cost locally.

For rotation, pause intake and drain work. Arrange a newly issued grant with
the administrator. Reusing the same enrollment file does not rotate it.
Replace the persistent copy and installed file together, verify a fresh
start, and confirm revocation of the previous grant.

To retire a device, stop intake and the startup restore job. Have the
administrator revoke its grant and PIN membership and confirm denial.
Remove the active copy, persistent copy, local identity, sealed packets and
dedicated executable under the site's disposal policy. Account for backups
and confirm another restart cannot restore access.
