# farwire's copy of nih-plug

This is nih-plug (ISC licence, see `LICENSE`) at upstream commit
`de421011f41a6d10fc8c7a6084e4f4dee0143683`, the commit `Cargo.lock` pinned before
it was vendored. Only the `nih_plug` crate and its `nih_plug_derive` proc-macro are
copied. The root `Cargo.toml` patches the git dependency to this path.

What differs from upstream (everything else is byte-for-byte the same):

- `Cargo.toml`: the `[workspace]` and `[profile.*]` sections are removed, so it
  builds as a member of farwire's workspace.
- `src/wrapper/clap/wrapper.rs`, `ext_state_load`:
  1. **No unbounded allocation on load.** The state's length prefix comes from
     the host's stream and was allocated up front (`Vec::with_capacity(length)`),
     so corrupt or random state aborted the whole host process (clap-validator's
     `state-invalid-random`). It is now capped at 256 MiB and read in 64 KiB
     chunks, so a bogus length runs out of stream and the load fails cleanly.
  2. **Rescan after load.** After the host loads state, the wrapper now asks the
     host to re-read parameter values (`CLAP_PARAM_RESCAN_VALUES`), as its
     GUI-initiated path (`set_state_object_from_gui`) already did. Without it, the
     host's view of the parameters went stale (clap-validator's
     `state-reproducibility-*`).

To update: copy `src/`, `nih_plug_derive/`, `LICENSE` and `README.md` from a newer
upstream commit, strip the same `Cargo.toml` sections, and re-apply the two
changes above, or drop this copy if upstream has fixed both.
