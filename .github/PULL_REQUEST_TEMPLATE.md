## Summary

<!-- Briefly describe what this PR implements or fixes -->

## Clean-Room & Safety Checklist

- [ ] **Clean-Room Attestation**: I confirm this contribution was written independently without reading, copying, or translating implementation code from `Suwayomi-Server`, `Tachidesk`, or other prohibited upstream codebases (see [../docs/reference/clean-room-spec.md](../docs/reference/clean-room-spec.md)).
- [ ] **Zero Unsafe / Zero Unwrap**: Workspace builds cleanly under `#![forbid(unsafe_code)]` and `clippy::unwrap_used = "deny"` / `clippy::expect_used = "deny"`.
- [ ] **Resource Bounded**: Streaming or explicit size bounds are used for network bodies, archives, and caches.
- [ ] **Tests Added**: Unit and/or integration tests cover the new behavior and failure modes.
