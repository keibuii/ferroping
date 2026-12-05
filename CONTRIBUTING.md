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
cp .env.example .env   # DATABASE_URL for sqlx's compile-time checks
sqlx database create && sqlx migrate run
cargo run
```

`sqlx::query!` checks SQL against a real database at compile time. Without
`DATABASE_URL` (in CI, Docker, `cargo install`) it uses the saved query data in
`.sqlx/` instead. This `.env` is for the build only: the ferroping binary
never reads it (its database is always `<data_dir>/ferroping.db`). Runtime settings
come from `ferroping init-config`, or `examples/ferroping.toml` and
`examples/ferroping.env.example`.

**After changing any SQL in a `query!` macro or a migration:**

```sh
# after a migration change, recreate the dev database first:
rm -f dev.db dev.db-wal dev.db-shm && sqlx database create && sqlx migrate run
cargo sqlx prepare -- --all-targets   # refresh .sqlx/, and commit it
```

## Database migrations

`migrations/0001_init.sql` is frozen from v0.1.0 on: sqlx checksums every applied
migration, so editing a released one breaks existing databases. Never edit it; add
`migrations/0002_<name>.sql` (then 0003, ...) instead. A test
(`migration_0001_is_frozen`) fails if 0001 changes. Recreate `dev.db` as shown above
to try a new migration locally.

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

## Releasing

Maintainers only. A release is a `vX.Y.Z` tag; the `Release` workflow does the rest.

1. Bump `version` in `Cargo.toml` (and let `Cargo.lock` follow), and update the
   `CHANGELOG.md` heading (for example "[0.1.0] - unreleased") to the new version and date.
2. Commit that on `main`, then tag and push the tag:

   ```sh
   git tag vX.Y.Z && git push origin vX.Y.Z
   ```

   A pre-release uses a dash, for example `v0.2.0-rc.1`. It is marked as a
   pre-release and does not move the `X.Y` and `latest` image tags. The tag must
   still match `Cargo.toml` exactly, so the tagged commit needs
   `version = "0.2.0-rc.1"` (the workflow's version check fails otherwise). A dry
   run such as `v0.1.0-rc.1` therefore needs its own commit with that version.
3. Watch the run on the Actions tab. It runs CI, checks that the tag matches
   `Cargo.toml`, builds the binaries, writes `SHA256SUMS` with a provenance
   attestation, pushes the image, and only then publishes the GitHub Release.

If a job fails, use **Re-run failed jobs**. Each step can be repeated (artifacts are
rebuilt, image tags are overwritten with the same content, and the release step
updates an existing release instead of failing). Note what may already be public:
the GitHub Release is created last, but the image job runs before it, so once that
job has succeeded the image tags (`X.Y.Z`, and for a final release `X.Y` and
`latest`) are already pushed to ghcr.io even though the release page is missing.

## License

By contributing, you agree that your contributions are dual-licensed under
MIT and Apache-2.0, like the rest of the project, without any additional terms.
