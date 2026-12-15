# Deploy kit: design

Date: 2026-12-15. Status: approved.

## Intent

Deploying ferroping with Docker today means reading the README, copying a Compose
file from `examples/`, editing the domain, generating secrets, working out
`trusted_proxies`, and writing a proxy config by hand. The image is already built by
the release pipeline; what is missing is the glue.

The deploy kit is that glue. Each GitHub Release gets one more asset,
`ferroping-deploy-vX.Y.Z.tar.gz`. A user downloads it to an Ubuntu (or any Linux)
server with Docker, extracts it, runs `./setup.sh`, answers a few questions, and gets
a running ferroping plus the exact proxy config to paste.

Success: someone with Caddy already running in Docker goes from download to a working
dashboard behind their proxy without reading the deployment section of the README.

## Goals

- One interactive script, `setup.sh`, that covers the three deployments the README
  documents:
  1. **Standalone**: ferroping serves HTTPS itself (Let's Encrypt, TLS-ALPN-01).
  2. **Behind a proxy running in Docker.**
  3. **Behind a proxy running on the host.**
- The question order the user asked for: first the deployment mode; when it is
  "behind a proxy", the proxy (Caddy, nginx, other); then where the proxy runs
  (Docker or host). For a proxy in Docker, the user **chooses the network**: an
  existing Docker network, or a new one the script creates.
- At the end the script **prints the proxy config** for the chosen proxy (and saves it
  to a file) for the user to copy into their proxy. It never edits the proxy's files.
- Generated files are correct for the answers, including `FERROPING_TRUSTED_PROXIES`,
  so client IPs are real and the login limiter cannot be used to lock everyone out.
- The kit pins the image to the release's minor tag (`X.Y`), like `examples/`.
- **Upgrades**: patch releases come with `docker compose pull && docker compose up -d`
  (the minor tag moves). A new minor release is installed by downloading the new kit and
  running its `setup.sh`, which finds the running install and offers to upgrade it in
  place (backup, new tag, restart, wait), without asking the setup questions again.

- **Compose is the one supported way to run the container.** The kit always writes a
  Compose file, and the READMEs' quick start moves from `docker run` to the kit (and a
  short Compose file for those who write their own).

## Non-goals

- Converting a container started with `docker run` into a Compose install. The script
  stops and prints how to move by hand (below).

- Editing the proxy's config, Compose file or container (no auto-attach of the proxy
  to a network). A wrong edit there breaks every other site on that proxy; printing is
  safer. The script prints the commands instead.
- Traefik (configured by labels on the ferroping container, which does not fit "print a
  config to paste"). Users pick "other".
- Installing Docker, the binary/systemd deployment, unix-socket mode, uninstall,
  automatic rollback (the script prints the rollback steps instead).
- A non-interactive mode with flags. Tests drive the script through stdin.

## Anti-goals

- Never overwrite an existing `.env` (it holds the admin password and API key) and never
  remove a volume. Re-running the script must be safe.
- Never print secrets other than telling the user where they are (`.env`) — the admin
  password is shown once, at the end, because the user needs it to log in.
- Never trust more than needed in `trusted_proxies` silently: when a broad range is
  trusted (an existing shared network), say so.

## Constraints

- Plain `bash` (Ubuntu ships it), no other dependencies beyond `docker` with the
  Compose v2 plugin. `openssl` for secrets when present, else `/dev/urandom`.
- Must pass `shellcheck`.
- The image runs as uid 65532, has no shell and no writable dir except `/data`.
- The ferroping container must be on a **user-defined** network so a proxy in Docker can
  reach it by name (`ferroping:7464`); the default `bridge` network has no DNS.
- Compose secrets use the existing pattern `${VAR:?set VAR}` reading from `.env`.
- The scripts and generated files are written in English, like the rest of the repo.

## Approaches considered

1. **Bash `setup.sh` in `deploy/`, packaged by `release.yml` (chosen).** Runs where
   Docker runs, can create networks and call `docker compose`, the user can read it
   before running it, and it is versioned with the release (checksummed in
   `SHA256SUMS`).
2. **A `ferroping setup` subcommand in the binary.** Rejected: inside the image there is
   no writable directory and no access to the Docker daemon, so it could not create the
   network or start Compose; it would only duplicate `init-config`.
3. **`curl … | bash` from the repository.** Rejected: the user runs code unseen, and it
   is not tied to a release version.

## Design

### Files

```
deploy/
  setup.sh        the interactive script
  README.md       short usage (download, verify, run, what it writes)
```

In the release tarball the top folder is `ferroping-deploy-vX.Y.Z/`.

Version stamping: `setup.sh` holds `FERROPING_IMAGE_TAG="__IMAGE_TAG__"`. The release
job replaces it with `X.Y` (pre-releases: the full version, e.g. `0.5.0-rc.1`, since
pre-releases do not move the minor tag). Run unstamped (from a git checkout), the script
uses `latest` and prints a warning.

### What the script writes

Into the directory it runs in (the extracted kit folder; the user may copy it to e.g.
`/opt/ferroping` first, which the README suggests):

- `.env` — `FERROPING_ADMIN_PASSWORD` and `FERROPING_API_KEY`, random, mode 600. Skipped
  if `.env` exists (the script says it kept it, and does not print the password again:
  it says the password is in `.env`).
- `docker-compose.yml` — generated for the answers (below). If it exists, the script
  asks before replacing it and keeps the old one as `docker-compose.yml.bak`. If the
  user declines, the script changes nothing and exits (no start, no proxy printout),
  since its answers would not match the file in use.
- `proxy-config.txt` — the proxy snippet it prints (not written in standalone mode).

### Questions, in order

1. **Mode**: `1) Behind a reverse proxy` / `2) Standalone HTTPS (Let's Encrypt)`.
2. **Domain** (e.g. `ping.example.com`): no scheme, no path, validated. `base_url`
   becomes `https://<domain>`.
3. Standalone only: **email** for Let's Encrypt (validated loosely).
4. Proxy only: **Which proxy**: `1) Caddy` / `2) nginx` / `3) Other`.
5. Proxy only: **Where does it run**: `1) In Docker` / `2) On this host`.
6. Proxy in Docker only: **Network**: a numbered list of existing user-defined networks
   (excluding `bridge`, `host`, `none`), each shown with its subnet and the containers
   on it, plus `n) Create a new network "ferroping-net"`. When a running container whose
   image name contains the chosen proxy (`caddy` / `nginx`) is found, the networks it is
   on are marked "(your proxy is here)" and the first such network is the default.
7. **Timezone** for alerts and the dashboard: default is the host's zone
   (`timedatectl show -p Timezone --value`, else `/etc/timezone`, else `UTC`).
8. **Start now?** `[Y/n]`.

**Proxy in Docker with host networking.** When the detected proxy container has
`NetworkMode=host`, the network question is skipped: the script says so and generates
the "on host" setup (port `127.0.0.1:7464`, gateway as trusted proxy, upstream
`127.0.0.1:7464`), but keeps the Docker reload command (`docker exec …`). A proxy on the
default `bridge` network is not listed as a choice; the default is then "create
`ferroping-net`", and the attach instructions are printed.

Every prompt has a default where one makes sense; invalid input re-asks.

### Generated `docker-compose.yml`, per mode

Common to all: a top-level `name: ferroping` (the Compose project name, so it does not
depend on the folder name: the kit extracts into `ferroping-deploy-vX.Y.Z/`), a volume
with a fixed name (`volumes: {ferroping-data: {name: ferroping-data}}`), image `ghcr.io/keibuii/ferroping:<tag>`, `container_name: ferroping`,
`restart: unless-stopped`, volume `ferroping-data:/data`, the healthcheck,
`stop_grace_period: 30s`, json-file log rotation and `mem_limit: 512m`, as in
`examples/docker-compose*.yml`; `FERROPING_BASE_URL`, `FERROPING_ADMIN_PASSWORD`,
`FERROPING_API_KEY` (from `.env`), `FERROPING_NOTIFY_TIMEZONE`.

| Mode | Ports | Network | `FERROPING_TRUSTED_PROXIES` | Extra env |
|---|---|---|---|---|
| Standalone | `443:8443`, `80:8080` | Compose default | not set | `LISTEN=0.0.0.0:8443`, `HTTP_REDIRECT_LISTEN=0.0.0.0:8080`, `ACME_DOMAINS`, `ACME_EMAIL` |
| Proxy in Docker, existing network | none | that network, `external: true` | that network's subnet(s) | — |
| Proxy in Docker, new network | none | `ferroping-net`, created by the script, `external: true` | its subnet | — |
| Proxy on host | `127.0.0.1:7464:7464` | `ferroping-net`, created by the script, `external: true` | its gateway IP | — |

**An existing `ferroping-data` volume** (left by a `docker run` install, which the old
README used, or by an earlier kit install) is reused, never replaced: the script says
"found volume ferroping-data, it will be reused with its data". When that volume was not
created by Compose (no `com.docker.compose.project` label), the generated file declares
it `external: true` with `name: ferroping-data`, so Compose uses it without a warning.

The script creates `ferroping-net` with `docker network create ferroping-net` (Docker
picks a free subnet, so it never collides) unless it already exists, then reads the
subnet and gateway with `docker network inspect`. Reusing an existing `ferroping-net` is
fine.

When an existing shared network is chosen, the script warns: every container on that
network can set `X-Forwarded-For`, so put only the proxy and ferroping on it if you can.

### Proxy config printed at the end

All variants skip access logging for `/ping/` (ping keys are secrets) and return `403`
for `/metrics`, as `examples/Caddyfile` and `examples/nginx.conf` do. The upstream is
`ferroping:7464` for a proxy in Docker and `127.0.0.1:7464` for a proxy on the host.

- **Caddy**: a site block for the domain (Caddy gets the certificate itself), plus the
  reload command: `docker exec <container> caddy reload --config /etc/caddy/Caddyfile`
  (container name filled in when detected) or `sudo systemctl reload caddy`.
- **nginx**: the `upstream` + `server` blocks from `examples/nginx.conf`, with the
  domain filled in and certbot's default certificate paths, plus `nginx -t` and the
  reload command for Docker or host.
- **Other**: the upstream address and the rules in words: forward `Host`, overwrite
  `X-Forwarded-For` with the client address, set `X-Forwarded-Proto`, don't log
  `/ping/*`, block `/metrics`.

For a proxy in Docker on a **new** network, the printout first tells the user to attach
the proxy, with both forms: the Compose snippet (`networks: [..., ferroping-net]` and
`ferroping-net: {external: true}`) and `docker network connect ferroping-net <container>`
(noting it is lost if the container is recreated).

### Run and verify

On "Start now": `docker compose up -d`, then wait up to 60 s for the container's health
to be `healthy`; on timeout, print the last 30 log lines and stop with an error. On
success print, in this order: the admin password (once) and that it lives in `.env`;
the proxy config and where to put it; how to check (`https://<domain>/livez`, log in,
send a test ping); the upgrade command; a reminder to back up the `ferroping-data`
volume including `secret.key`.

### Preconditions checked up front

- An existing container named `ferroping`: see "Upgrade mode" below.

`docker` present and the daemon reachable (else: run with `sudo` or join the `docker`
group), `docker compose version` works (Compose v2), and for standalone a warning if
ports 80/443 are already in use (`ss -ltn`, when available).

### Upgrade mode

Checked first, before any setup question. When a container named `ferroping` exists:

1. **Can it be upgraded in place?** Yes when it is a Compose container (labels
   `com.docker.compose.project.working_dir` and `com.docker.compose.project.config_files`)
   and its Compose file has exactly one `image: ghcr.io/keibuii/ferroping:<tag>` line.
   This also covers an install made by hand from `examples/` or the README.
   - Started with `docker run` (no Compose labels): the script stops and changes
     nothing. It prints how to move to Compose: back up
     (`docker exec ferroping /ferroping backup /data/backup.db`), `docker rm -f ferroping`
     (the data stays in its volume), then run `./setup.sh` again, which reuses the
     volume (below).
   - A Compose install it cannot edit safely (file unreadable, no or several matching
     `image:` lines): stop, say where it is and how to upgrade by hand (back up, change
     the tag, pull, up).
2. **Compare versions.** The installed tag against the kit's tag (`X.Y`, compared
   numerically; `latest` or a full `X.Y.Z` tag is read as-is).
   - Kit newer: offer `Upgrade ferroping at <dir> from <old> to <new>? [Y/n]`, with the
     link to the new version's CHANGELOG section and the line "read it first: a minor
     release before 1.0 can change defaults".
   - Same: offer `Pull the latest <tag> patch release and restart? [Y/n]`. If the user
     says no and the script runs in the install's own directory, it then offers
     `Change the setup (answer the questions again)? [y/N]`, which is the normal setup
     path (it keeps `.env` and asks before replacing `docker-compose.yml`). Elsewhere it
     exits.
   - Kit older: stop; downgrades are not supported (migrations only go forward).
3. **Upgrade**, in this order, stopping on the first failure:
   1. Backup, while the old version still runs:
      `docker compose exec -T ferroping /ferroping backup /data/backup-before-<new>-<YYYYMMDD-HHMMSS>.db`
      (inside the volume, mode 0600). Skipped only for the same-tag patch pull.
   2. Copy the Compose file to `docker-compose.yml.bak-<old>` and replace the tag in the
      `image:` line. Nothing else in the file, `.env` or the proxy config changes.
   3. `docker compose pull`, then `docker compose up -d`, both run in the install's
      directory.
   4. Wait for `healthy` up to 15 minutes (a migration can take minutes; the image's
      health check has a 10-minute start period), showing progress and pointing at
      `docker compose logs -f`.
4. **Result.** On success: old → new version, where the backup is, and that the old
   backup can be deleted once all is well. On failure or timeout: the last 30 log
   lines and the rollback steps, not run automatically: stop, put the `.bak` Compose
   file back, restore the backup into the volume (as in "Backup & restore" in the
   README), start the old version.

Tests add cases for: upgrade from an older tag (backup, file edit, compose calls in
order), same-tag pull, refuse a downgrade, refuse a non-Compose container, and a failed
health wait printing the rollback steps.

### Release packaging

A new job in `release.yml`, `deploy-kit`, after nothing (it needs no build): copy
`deploy/` into `ferroping-deploy-${GITHUB_REF_NAME}/`, stamp the tag, tar it, upload as a
`release-deploy-kit` artifact. The `checksums` job's existing pattern `release-*` and
`sha256sum ferroping-*.tar.gz` already pick it up; add `deploy-kit` to its `needs`. The
`release` job already uploads `release/ferroping-*.tar.gz`.

### Tests

- `shellcheck deploy/setup.sh` and `deploy/tests/*.sh` in a new CI job `deploy-kit`.
- `deploy/tests/run.sh`: runs `setup.sh` in a temp dir with a fake `docker` first on
  `PATH` (records its calls, returns canned `network ls` / `inspect` / `ps` output),
  feeding answers on stdin, for each path: standalone; Caddy in Docker on an existing
  network; Caddy in Docker on a new network; nginx on host; other in Docker. Each case
  compares the generated `docker-compose.yml` and `proxy-config.txt` with golden files
  in `deploy/tests/golden/`, and checks that `.env` exists with mode 600 and is not
  overwritten on a second run.
- One real check in CI: `docker compose -f <generated> config -q` for each golden
  Compose file (with dummy secrets), so the generated YAML is valid Compose.

### Docs

- `deploy/README.md`: download, verify with `SHA256SUMS`, run, what is written.
- `README.md` and `README.vi.md`: the Docker quick start uses the kit (download,
  verify, `./setup.sh`), followed by a minimal Compose file for those who prefer to write
  their own; the `docker run` command is removed. The upgrade section describes kit
  upgrades. `examples/` stays as the hand-written reference.
- `CHANGELOG.md`: an `Added` entry under `[Unreleased]`.

## Calls made after the builder check

- Fixed Compose project and volume names (see above).
- An existing `ferroping` container leads to upgrade mode, or a stop when it cannot be
  upgraded in place.
- The host-networking proxy is detected and treated as "on host".
- Re-run: a kept `.env` is not re-printed; declining to replace `docker-compose.yml`
  exits without changes.
- Tests add cases for: host-networking proxy, re-run with existing files, a `docker run`
  container (stop with instructions), an existing non-Compose `ferroping-data` volume
  (declared external).

## Left to the builder

- Exact prompt wording, colors (only when stdout is a TTY), and how the network list is
  laid out.
- The internal structure of `setup.sh` (functions, how templates are emitted).
- How the fake `docker` in tests is written.

## Additions after the final review (approved by the user)

- **Install folder.** The first question is the install folder (any folder). Inside
  the extracted kit the default is `/opt/ferroping` as root, `~/ferroping` otherwise;
  elsewhere the current folder. The kit copies itself there.
- **`update.sh`.** In the install folder, one command updates: same minor version →
  pull and restart; newer minor version → download `ferroping-deploy-<tag>.tar.gz` and
  `SHA256SUMS` from the release, check the checksum, ask, replace the kit's files, run
  the new `setup.sh` (which upgrades without asking again). The newest release is
  found through the `releases/latest` redirect (no API token). An install on `latest`
  is pinned to the newest release's minor tag.
- **sudo or the `docker` group.** Both are supported; the scripts stop with a hint
  when an install made with sudo (root-only `.env`) is run without it.
- **Review fixes.** The proxy gateway is trusted as a `/32` network (ferroping rejects
  a bare address); installs are found by image as well as by name and driven with the
  Compose project and files from their labels; the Compose file keeps its mode and
  owner when its tag changes; time zone and email are validated; the first health
  wait is 120 s. CI runs the image's `check-config` on every generated environment.
