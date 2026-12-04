## Summary

<!-- What changes, in a few bullets. Why it is needed, if the linked issue does not say. -->

-

Closes #

## Test plan

<!-- What ran and what it showed. Leave unchecked what was not run, and say why. -->

- [ ] Tests for the change, run where it applies (`cargo test -p <crate>`, `bash tests/test_<suite>.sh`)
- [ ] `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`
- [ ] CI

## Review

<!-- Reviewers by risk and size: 0 for docs, tests or a small fix with a test; 1 for ordinary code;
     2 (correctness and security) for credentials, roles, sandboxing, process control, file
     permissions, network, input others control, or about 1500 lines and more. -->

Tier:

## Checklist

- [ ] No organization, host, project or personal names, and no token or private value: the repository is public
- [ ] Nothing from `instance/` or a settings home is committed
- [ ] Comments say why, not what; no history notes and no dead code
- [ ] Docs (README, `docs/`) match the change
