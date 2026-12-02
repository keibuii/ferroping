## What and why

<!-- What does this change, and what problem does it solve? Link the issue if there is one. -->

## How it was tested

<!-- New or changed tests; for the ping path, writer or schema, bench/run.sh numbers. -->

## Checklist

- [ ] `cargo fmt --all --check`, `cargo clippy` (both feature sets) and `cargo test --all-features` pass
- [ ] SQL changed? `cargo sqlx prepare -- --all-targets` was run and `.sqlx/` is committed
- [ ] Docs (README, README.vi, CHANGELOG) updated if behaviour or configuration changed
