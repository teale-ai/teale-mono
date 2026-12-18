# Audio gateway runbook

Use synthetic audio for checks. Record the time in UTC, release commit,
HTTP status, language and cost. Keep recordings, transcripts, identifiers,
configuration values and authorization headers out of incident reports.

## Deploy, restart and roll back

1. Record the current image, compatible settings revision and database
   recovery point in the restricted operations system. Confirm there is
   one active writer on the expected volume and that no other rollout is
   in progress. Test the candidate with `gateway/dev/env.sh harness`
   on native Linux architecture.
2. Arrange a quiet window. Pause new audio submissions and let running
   jobs finish. The SIGINT drain allows 300 seconds, while a note can run
   for up to 1,740 seconds. An interrupted note cannot resume on restart.
3. A successful main `rust` run can trigger `gateway-deploy.yml` when the
   gateway build inputs change. Monitor its production job and confirm
   which image actually booted. For settings alone, stage a complete
   protected revision and restart the existing gateway through the
   deployment platform. Do not start a second writer on a copy of the disk.
4. Require /health, relay registration, fresh audio capability and active
   PIN membership. Send one short synthetic note from a test requester
   through the usual endpoint. Require the expected words once, the
   expected language and zero cost. Resume intake only after these pass.
5. On failure, keep intake stopped. For a code regression revert the
   affected change through main and follow the same deployment workflow.
   For a settings regression restore the last compatible, uncompromised
   revision and restart. Check database compatibility first. Never restore
   stale membership to roll back an image. Repeat the health and note
   checks and record the outcome.

## Change membership

* **Requester** — Match its signed enrollment to the verified device,
  enable requester-only access without exit or serving, and confirm sync.
  Register only its verifier in the PIN settings and restart in the quiet
  window. For rotation issue fresh material on the requester, replace the
  verifier and both local copies, then confirm rejection of the old grant.
  To remove it, disable membership, withdraw the verifier, restart and
  retire the local restore job and files.
* **Supplier** — Verify the app, model and distinct identity. Confirm the
  correct network, active supplier role, pinned public key and fresh audio
  advertisement. Configure only trusted suppliers under the gateway's
  existing relay policy. Confirm each can complete a synthetic note.
  Drain a departing supplier, withdraw it from the settings, restart,
  revoke its membership and check the remaining route. If only one
  supplier is configured, plan for interruption during replacement.

## A note failed

Start with the timestamp and status. Read the gateway application log
around that window, then correlate relay session events and the supplier's
request log in the restricted system. Avoid payload logging. Use a fresh
synthetic clip to reproduce. Do not submit customer audio repeatedly.

| Observation | Next check |
| --- | --- |
| 403 or startup warning `audio pilot disabled` | Check grant expiry, loaded settings revision, exact verifier and both active PIN roles. |
| 402 | Require a zero cost ceiling. Do not route to paid inference. |
| 413 or 422 | Check size and type. The `audio rejected` stage distinguishes container, decoder and speech screen failures. |
| 503 or `audio job refused by supplier` | Check slots, relay registration, supplier capability, busy state and connectivity. A relay restart drops existing sessions. |
| Successful response with `no_speech` | Confirm the fixture contains speech and compare with a known synthetic clip. |

The gateway decodes in memory and the supplier sees readable audio.
The relay carries encrypted sessions. Application processing does not
intentionally archive audio or transcripts. This is no guarantee of memory
erasure or zero retention. Operational logs can retain request identifiers,
timing, byte counts, language and errors. Check provider, host, backup
and caller retention separately and limit access to diagnostic records.
