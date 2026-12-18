# Stage an audio supplier on macOS

Run as the app user on a Mac with Python 3, the GitHub CLI, standard
macOS verification tools and at least 4 GiB free. Use an account with
read access to the build artifact. Start with a private, non-symlink
`~/Library/Application Support/Teale` directory.

1. Obtain the workflow run number, full main commit and expected Developer ID
   team from trusted release records. From this directory run
   `bash verify-canary.sh "$run" "$revision" "$team"`. This requires a
   successful manual Mac release build. Check the artifact digest, archive
   and executable checksums, signature and system assessment. Stop on
   failure. Never override quarantine or system policy.
2. Run `python3 -I stage_weights.py` and then `python3 -I stage_tokenizer.py`.
   They fetch pinned WhisperKit weights and matching tokenizer assets from
   Hugging Face into the app user's Teale cache. They verify existing files
   in place and publish a fresh directory only after all checks succeed.
   A mismatch needs investigation before proceeding.
3. Stop here. No app is launched and no PIN is modified. Before separate
   activation, check for a conflicting relay identity, a listener on port
   11435 or a saved chat model that would load on startup. Require an
   audio-only configuration and verified supplier membership.

Run `python3 -I test_staging.py` for offline preflight checks with temporary
homes and simulated manifests. These checks do not verify a live build.
