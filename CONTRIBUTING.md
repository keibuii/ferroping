# Contributing to ferroping

Thanks for helping! Bug reports, docs fixes and pull requests are all welcome.
For a large change, open an issue first so we can agree on the approach.

## Development setup

You need Rust (stable; `rust-toolchain.toml` picks it for you) and
[`sqlx-cli`](https://github.com/launchbadge/sqlx/tree/main/sqlx-cli) for the
database tooling:

```sh
cargo install sqlx-cli --no-default-features --features sqlite,rustls
git clone https://github.com/KeiBuii/ferroping && cd ferroping
echo 'DATABASE_URL=sqlite://dev.db' > .env
sqlx database create && sqlx migrate run
cargo run
```

`sqlx::query!` checks SQL against a real database at compile time. Without
`DATABASE_URL` (in CI, Docker, `cargo install`) it uses the saved query data in
`.sqlx/` instead.

**After changing any SQL in a `query!` macro or a migration:**

```sh
# after a migration change, recreate the dev database first:
rm -f dev.db dev.db-wal dev.db-shm && sqlx database create && sqlx migrate run
cargo sqlx prepare -- --all-targets   # refresh .sqlx/, and commit it
```

## Before you open a pull request

CI runs the same commands:

```sh
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo clippy --no-default-features --all-targets -- -D warnings
cargo test --all-features
```

- **Tests**: add a test for every change in behaviour. A bug fix comes with a
  test that fails without the fix.
- **Comments**: the code is meant to be readable by people learning Rust. A new
  module starts with a `//!` comment saying what it does and which Rust concepts
  it shows. Comments explain *why*, not *what*.
- **Performance**: for changes to the ping path, the writer or the schema, run
  `bench/run.sh` (needs Docker) and include the numbers. See
  [`bench/RESULTS.md`](bench/RESULTS.md).

## Commit messages

Use [Conventional Commits](https://www.conventionalcommits.org/):
`feat: …`, `fix: …`, `perf: …`, `docs: …`, `test: …`, `refactor: …`,
`chore: …`. The first line is short and in the imperative mood ("add", not
"added"). The body explains why.

## License

By contributing, you agree that your contributions are dual-licensed under
MIT and Apache-2.0, like the rest of the project, without any additional terms.
