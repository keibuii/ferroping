# Deploy kit Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A `deploy/` kit (interactive `setup.sh`) attached to every GitHub Release that installs ferroping with Docker Compose (standalone, or behind Caddy / nginx / other in Docker or on the host), prints the proxy config, and upgrades an existing install in place.

**Architecture:** `deploy/setup.sh` is the entry point and the question flow; it sources focused files from `deploy/lib/` (prompts, Docker queries, file rendering, upgrade). Tests run the real script against a fake `docker` on `PATH`, feeding answers on stdin and comparing generated files with golden files. `release.yml` packages `deploy/` with the image tag stamped in; `ci.yml` runs shellcheck and the tests.

**Tech Stack:** bash 4+, Docker with the Compose v2 plugin, shellcheck, GitHub Actions.

**Spec:** `docs/superpowers/specs/2026-12-15-deploy-kit-design.md` (read it with this plan; it holds the exact question order, the per-mode Compose table, and the upgrade rules).

## Global Constraints

- Plain `bash`; no dependencies beyond `docker` + Compose v2; `openssl rand -hex` when present, else `/dev/urandom` (`od`/`tr`).
- Every `.sh` file passes `shellcheck` with no warnings. Start each with `set -euo pipefail` (entry point and tests) and a header comment saying what it does.
- Image: `ghcr.io/keibuii/ferroping:<tag>`; `setup.sh` holds `FERROPING_IMAGE_TAG="__IMAGE_TAG__"`; unstamped → `latest` plus a warning.
- Generated Compose: top-level `name: ferroping`, `container_name: ferroping`, volume `ferroping-data` with `name: ferroping-data`, secrets as `${FERROPING_ADMIN_PASSWORD:?set FERROPING_ADMIN_PASSWORD}` / `${FERROPING_API_KEY:?set FERROPING_API_KEY}`, healthcheck `["CMD", "/ferroping", "healthcheck"]` 30s/5s, `stop_grace_period: 30s`, json-file 10m×3, `mem_limit: 512m`.
- Never overwrite `.env`; never remove a volume; never edit proxy files or containers.
- Files the script writes go into the current directory; `.env` mode 600. Write each file to a temp file in the same directory, then `mv` (no half-written file on Ctrl-C).
- All text in English. Test hooks (env): `SETUP_NOW` (timestamp override, `YYYYMMDD-HHMMSS`), `SETUP_POLL_SECONDS` (default 2), `SETUP_HEALTH_TIMEOUT` (override both 60 s and 900 s waits). Document them in a comment, not in the README.
- Commits: Conventional Commits, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Work on branch `feat/deploy-kit`.

## Review Focus

1. Domain typed as `https://Ping.Example.com/` → normalized to `ping.example.com`; spaces or a path → re-asked. (Task 1, case `domain-normalized`.)
2. Answers run out / Ctrl-D at a prompt → exit 1 with "input ended", never an endless re-ask loop. (Task 1, case `stdin-eof`.)
3. Script run from another directory (`bash /path/to/kit/setup.sh`) → `lib/` still found (resolved from the script's own path), files written to the current directory. (Task 1, case `run-from-other-dir`.)
4. A Docker network with both an IPv4 and an IPv6 subnet → `FERROPING_TRUSTED_PROXIES` lists both, comma-separated. (Task 2, case `caddy-docker-dualstack`.)
5. A hand-written Compose file whose image line is quoted or uses `KeiBuii` capitals (`image: "ghcr.io/KeiBuii/ferroping:0.4"`) → recognized for upgrade; the tag replaced, quoting kept. (Task 5, case `upgrade-quoted-image`.)

---

## File structure

```
deploy/
  setup.sh             entry point: version stamp, preconditions, upgrade check, question flow, summary
  README.md            usage (Task 7)
  lib/ui.sh            say/warn/die, ask, ask_choice, ask_yes_no; TTY-only colors
  lib/docker.sh        every docker query the script makes (one function each)
  lib/render.sh        render_compose, render_proxy_config, write_env
  lib/upgrade.sh       upgrade_check and the upgrade steps
  tests/run.sh         runs every case, prints PASS/FAIL, exits non-zero on any failure
  tests/fake-docker    the fake `docker` (installed as `docker` on PATH in a temp bin dir)
  tests/cases/<name>/  answers, scenario.sh, optional pre/ and expected/
```

### Test case format (used by every task)

Each `deploy/tests/cases/<name>/` holds:
- `answers`: stdin for `setup.sh`, one answer per line (an empty line = accept the default).
- `scenario.sh`: defines `respond() { … }`; `fake-docker` sources it and calls `respond "$@"`. Its stdout/exit code are docker's. Unmatched calls should `return 0` silently (e.g. `pull`).
- `pre/` (optional): files copied into the temp working dir before the run (e.g. an existing `.env`).
- `expected/` (optional): files that must match byte-for-byte after the run (`docker-compose.yml`, `proxy-config.txt`, `docker-calls.txt` = the recorded docker argv, one call per line).
- `expect-exit` (optional, default `0`).
- `expect-output` (optional): one fixed string per line; each must appear in the combined stdout+stderr (`grep -F`).
- `expect-absent` (optional): fixed strings that must NOT appear.

`run.sh` for each case: make a temp dir, copy `pre/`, put `fake-docker` as `docker` in a temp bin dir first on `PATH`, set `FAKE_SCENARIO`, `FAKE_DOCKER_LOG=<tmp>/docker-calls.txt`, `SETUP_NOW=20261215-120000`, `SETUP_POLL_SECONDS=0`, `SETUP_HEALTH_TIMEOUT=1`, run `bash <repo>/deploy/setup.sh < answers` from the temp dir, then check the files above. `run.sh <name>` runs one case. `fake-docker` appends `"$*"` to `FAKE_DOCKER_LOG` before responding.

---

### Task 1: Harness, skeleton, preconditions and standalone mode

**Files:**
- Create: `deploy/setup.sh`, `deploy/lib/ui.sh`, `deploy/lib/docker.sh`, `deploy/lib/render.sh`
- Create: `deploy/tests/run.sh`, `deploy/tests/fake-docker`
- Test: `deploy/tests/cases/{standalone,no-docker,no-compose,rerun-keeps-env,decline-replace-compose,domain-normalized,stdin-eof,run-from-other-dir}/`

**Interfaces:**
- Produces (`lib/ui.sh`): `say MSG`, `warn MSG` (stderr, `warning:` prefix), `die MSG` (stderr, `error:` prefix, exit 1); `ask PROMPT DEFAULT` → echoes the answer (default on empty line; `die "input ended"` on EOF); `ask_choice PROMPT DEFAULT_KEY KEY=LABEL...` → echoes the chosen key, re-asks on invalid; `ask_yes_no PROMPT DEFAULT(y|n)` → exit status 0 for yes.
- Produces (`lib/docker.sh`), with these exact docker commands (the fake matches on them):
  - `docker_reachable` → `docker info --format '{{.ServerVersion}}'`
  - `compose_available` → `docker compose version --short`
  - `container_labels NAME` → `docker container inspect NAME --format '{{json .Config.Labels}}'` (non-zero when absent)
  - `volume_compose_project NAME` → `docker volume inspect NAME --format '{{index .Labels "com.docker.compose.project"}}'` (non-zero when absent)
- Produces (`lib/render.sh`): `write_env` (creates `.env` if absent, returns 1 and writes nothing if present); `render_compose` → prints the Compose YAML to stdout from globals `MODE` (`standalone|proxy`), `DOMAIN`, `EMAIL`, `TIMEZONE`, `IMAGE_TAG`, `VOLUME_EXTERNAL` (`0|1`), plus Task 2's globals; `write_file PATH` (stdin → temp → mv).
- Produces (`setup.sh`): `SCRIPT_DIR` resolved from `${BASH_SOURCE[0]}`; sources `lib/*.sh` from it.

- [ ] **Step 1: Write `run.sh`, `fake-docker` and the eight cases**

`standalone`: answers `2`, `ping.example.com`, `you@example.com`, `Asia/Ho_Chi_Minh`, `n` (don't start). Scenario: `info`/`compose version` succeed, `container inspect` and `volume inspect` exit 1. Expected `docker-compose.yml`: the standalone row of the spec's table (ports `443:8443`, `80:8080`; `FERROPING_LISTEN: "0.0.0.0:8443"`, `FERROPING_HTTP_REDIRECT_LISTEN: "0.0.0.0:8080"`, `FERROPING_ACME_DOMAINS: "ping.example.com"`, `FERROPING_ACME_EMAIL: "you@example.com"`, `FERROPING_BASE_URL: "https://ping.example.com"`, `FERROPING_NOTIFY_TIMEZONE: "Asia/Ho_Chi_Minh"`, no `FERROPING_TRUSTED_PROXIES`, image tag `latest`) plus the Global Constraints. `expect-output`: `image tag is not stamped`. Also assert in `run.sh` for this case: `.env` exists, mode 600, has non-empty `FERROPING_ADMIN_PASSWORD=` and `FERROPING_API_KEY=` lines, and no `proxy-config.txt`.
`no-docker`: `info` exits 1 → `expect-exit 1`, `expect-output`: `cannot reach the Docker daemon` and `sudo`.
`no-compose`: `compose version` exits 1 → exit 1, output `Docker Compose v2`.
`rerun-keeps-env`: `pre/.env` with known values; same answers as standalone → `.env` unchanged byte-for-byte; output `kept the existing .env`; `expect-absent`: the pre-existing password value.
`decline-replace-compose`: `pre/docker-compose.yml` = `# old`; answers as standalone up to the replace question, then `n` → exit 0, file still `# old`, no `.bak`, output `nothing changed`.
`domain-normalized`: domain answers `https://Ping.Example.com/` → compose contains `ping.example.com`; a second variant line `ping example.com` before it is re-asked (output `not a valid domain`).
`stdin-eof`: answers file holds only `2` → exit 1, output `input ended`.
`run-from-other-dir`: `run.sh` runs `bash <abs path>/setup.sh` from the temp dir (the default already does this; this case asserts it explicitly by also `cd`-ing into a subdir) → files written in the subdir.

- [ ] **Step 2: Run `deploy/tests/run.sh`; expect every case to FAIL (no `setup.sh` yet)**

- [ ] **Step 3: Implement `lib/ui.sh`, `lib/docker.sh` (the four functions above), `lib/render.sh` (standalone rendering, `write_env`, `write_file`) and `setup.sh`**

`setup.sh` flow for this task: stamp check → `docker_reachable` / `compose_available` (die with the messages above) → (upgrade check hook: a no-op until Task 5, called only when `container_labels ferroping` succeeds) → mode question (spec order) → domain (normalize: strip `http(s)://`, trailing `/`, lowercase; valid = `^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$`) → email (standalone; must contain `@`) → timezone (default from `timedatectl show -p Timezone --value`, else `/etc/timezone`, else `UTC`) → existing `docker-compose.yml`? ask replace (`n` → say "nothing changed", exit 0; `y` → keep `.bak`) → `VOLUME_EXTERNAL=1` when `volume_compose_project ferroping-data` succeeds with empty output (then say "found volume ferroping-data, it will be reused with its data"; also say it when the volume exists with a project label) → `write_env` → write compose → "Start now?" (`n` → print the `docker compose up -d` command and exit 0; `y` → Task 4). Standalone: warn when `ss -ltn` shows `:80 ` or `:443 ` listening.

- [ ] **Step 4: Run `deploy/tests/run.sh` and `shellcheck deploy/setup.sh deploy/lib/*.sh deploy/tests/run.sh deploy/tests/fake-docker`; expect all PASS, no warnings**

- [ ] **Step 5: Commit** — `feat(deploy): add setup.sh with standalone mode and its test harness`

---

### Task 2: Proxy modes: questions, network choice, Compose rendering

**Files:**
- Modify: `deploy/setup.sh`, `deploy/lib/docker.sh`, `deploy/lib/render.sh`
- Test: `deploy/tests/cases/{caddy-docker-existing,caddy-docker-new,caddy-docker-hostnet,caddy-docker-bridge,caddy-docker-dualstack,nginx-host,other-docker,existing-volume-external}/`

**Interfaces:**
- Consumes: Task 1's `ui.sh`, `render_compose`, `write_file`, test format.
- Produces (`lib/docker.sh`):
  - `list_networks` → `docker network ls --format '{{.Name}}'`, filtered to drop `bridge`, `host`, `none`
  - `network_subnets NAME` → `docker network inspect NAME --format '{{range .IPAM.Config}}{{.Subnet}} {{end}}'`
  - `network_gateway NAME` → `docker network inspect NAME --format '{{range .IPAM.Config}}{{.Gateway}} {{end}}'` (first IPv4 one is used)
  - `network_containers NAME` → `docker network inspect NAME --format '{{range .Containers}}{{.Name}} {{end}}'`
  - `find_proxy_container KIND` → `docker ps --format '{{.Names}}\t{{.Image}}'`, first name whose image contains `KIND` (`caddy`/`nginx`); empty when none
  - `container_network_mode NAME` → `docker container inspect NAME --format '{{.HostConfig.NetworkMode}}'`
  - `container_networks NAME` → `docker container inspect NAME --format '{{range $k, $v := .NetworkSettings.Networks}}{{$k}} {{end}}'`
  - `ensure_network NAME` → `docker network create NAME` unless `docker network inspect NAME` succeeds
- Produces (globals for Task 3/4): `PROXY` (`caddy|nginx|other`), `PROXY_WHERE` (`docker|host`), `PROXY_CONTAINER` (may be empty), `NETWORK` (name), `NETWORK_NEW` (`0|1`), `TRUSTED` (comma-joined), `UPSTREAM` (`ferroping:7464` or `127.0.0.1:7464`).

- [ ] **Step 1: Write the eight cases**

Answers follow the spec's order: mode `1`, domain `ping.example.com`, proxy (`1` Caddy / `2` nginx / `3` other), where (`1` docker / `2` host), network (when asked), timezone `UTC`, replace (only if asked), start `n`.
- `caddy-docker-existing`: `docker ps` shows `caddy\tcaddy:2`; caddy's networks `web`; `network ls` lists `bridge host none web other`; `web` subnet `172.20.0.0/16`, containers `caddy`. Network answer empty (default = `web`). Expected compose: no `ports`, `networks: [web]`, top-level `web: {external: true}` (any equivalent YAML form, but the golden fixes one), `FERROPING_TRUSTED_PROXIES: "172.20.0.0/16"`. Output: `(your proxy is here)` and the shared-network warning `every container on this network can set X-Forwarded-For`. `docker-calls.txt` contains no `network create`.
- `caddy-docker-new`: same, network answer `n` → `docker network create ferroping-net` called; inspect returns `172.31.0.0/16`; compose uses `ferroping-net` external, trusted `172.31.0.0/16`.
- `caddy-docker-hostnet`: `container_network_mode caddy` = `host` → no network question (answers omit it); output `uses host networking`; compose has `ports: ["127.0.0.1:7464:7464"]`, network `ferroping-net`, trusted = its gateway `172.31.0.1`.
- `caddy-docker-bridge`: caddy only on `bridge` → no network marked; default answer = `n` (create `ferroping-net`).
- `caddy-docker-dualstack`: `web` subnets `172.20.0.0/16 fd00:1::/64` → trusted `"172.20.0.0/16,fd00:1::/64"`.
- `nginx-host`: proxy `2`, where `2` → no network question; `ferroping-net` created/inspected; compose `127.0.0.1:7464:7464`, trusted gateway.
- `other-docker`: proxy `3`, where `1`, no proxy container found (`docker ps` empty) → list shows networks, no marker, default `n`.
- `existing-volume-external`: `volume_compose_project ferroping-data` prints empty and exits 0 → compose volume block `ferroping-data: {name: ferroping-data, external: true}`; output `will be reused with its data`.

- [ ] **Step 2: Run `deploy/tests/run.sh`; the new cases FAIL, Task 1's still PASS**

- [ ] **Step 3: Implement the proxy branch in `setup.sh`, the `docker.sh` functions above, and the proxy rows of `render_compose`**

Network menu: number the networks from `list_networks`, each line `N) name  subnet  (containers: a, b)` and `(your proxy is here)` when in `container_networks PROXY_CONTAINER`; plus `n) Create a new network "ferroping-net"`. Default = first marked network, else `n`. Host networking or `PROXY_WHERE=host` → `NETWORK=ferroping-net`, `ensure_network`, ports published, `TRUSTED` = first IPv4 gateway. New network → `ensure_network`, `TRUSTED` = its subnets. Existing → its subnets, plus the warning. Multiple subnets join with `,`.

- [ ] **Step 4: Run tests + shellcheck; expect all PASS**

- [ ] **Step 5: Commit** — `feat(deploy): proxy modes and network choice in setup.sh`

---

### Task 3: Proxy config printout

**Files:**
- Modify: `deploy/lib/render.sh`, `deploy/setup.sh`
- Test: add `expected/proxy-config.txt` to Task 2's proxy cases

**Interfaces:**
- Consumes: Task 2's globals.
- Produces: `render_proxy_config` → prints the snippet; `setup.sh` writes it to `proxy-config.txt` and prints it at the end (after "Start now?" when not starting, or after the healthy summary in Task 4).

- [ ] **Step 1: Write the golden `proxy-config.txt` files**

- Caddy (`caddy-docker-existing`): the site block of `examples/Caddyfile` with `ping.example.com` and `reverse_proxy ferroping:7464`, then the reload line `docker exec caddy caddy reload --config /etc/caddy/Caddyfile`.
- Caddy on host networking (`caddy-docker-hostnet`): `reverse_proxy 127.0.0.1:7464`, Docker reload line.
- Caddy, new network (`caddy-docker-new`): first an "Attach your proxy to ferroping-net" section with both the Compose snippet (`networks: [..., ferroping-net]` + `ferroping-net: {external: true}`) and `docker network connect ferroping-net caddy` with the note "lost if the container is recreated", then the site block.
- nginx on host (`nginx-host`): `examples/nginx.conf` with the domain filled in (`/etc/letsencrypt/live/ping.example.com/…`), the `/metrics` location replaced by `location = /metrics { return 403; }`, then `sudo nginx -t && sudo systemctl reload nginx`.
- Other in Docker (`other-docker`): upstream `ferroping:7464` and the five rules from the spec in words; the attach section (container name shown as `<your-proxy-container>`).

- [ ] **Step 2: Run tests; the proxy cases FAIL on the missing file**

- [ ] **Step 3: Implement `render_proxy_config`** (Caddy, nginx, other × upstream; reload command: `docker exec <container> …` when `PROXY_WHERE=docker`, with `<your-proxy-container>` when none detected; `sudo systemctl reload caddy|nginx` on host)

- [ ] **Step 4: Run tests + shellcheck; expect all PASS**

- [ ] **Step 5: Commit** — `feat(deploy): print the proxy config for Caddy, nginx and other proxies`

---

### Task 4: Start, health wait and summary

**Files:**
- Modify: `deploy/setup.sh`, `deploy/lib/docker.sh`
- Test: `deploy/tests/cases/{start-healthy,start-unhealthy}/`

**Interfaces:**
- Consumes: everything above.
- Produces (`lib/docker.sh`), reused by Task 5:
  - `compose_up DIR` → `docker compose --project-directory DIR up -d`
  - `container_health NAME` → `docker container inspect NAME --format '{{.State.Health.Status}}'`
  - `wait_healthy NAME SECONDS` → polls every `SETUP_POLL_SECONDS` until `healthy` (return 0) or the deadline (return 1); `SETUP_HEALTH_TIMEOUT` overrides SECONDS
  - `compose_logs_tail DIR` → `docker compose --project-directory DIR logs --tail 30`

- [ ] **Step 1: Write the cases**

`start-healthy`: Caddy-in-Docker answers with start `y`; health returns `healthy`. `docker-calls.txt` ends with the `up -d` call then the health inspect. Output, in this order (check with `run.sh` comparing line numbers of): the admin password line `Admin password: <value from .env>`, `proxy-config.txt` contents, `https://ping.example.com/livez`, `docker compose pull && docker compose up -d`, `back up the ferroping-data volume`, `secret.key`.
`start-unhealthy`: health returns `starting` forever → exit 1, output `did not become healthy` and the `logs --tail 30` call recorded. A second variant isn't needed.
Also extend `rerun-keeps-env` with start `y` + healthy: output says `password is in .env` and `expect-absent` holds the password.

- [ ] **Step 2: Run tests; new cases FAIL**

- [ ] **Step 3: Implement the four functions and the start/summary branch (60 s wait)**

- [ ] **Step 4: Run tests + shellcheck; expect all PASS**

- [ ] **Step 5: Commit** — `feat(deploy): start ferroping and wait for it to be healthy`

---

### Task 5: Upgrade mode

**Files:**
- Create: `deploy/lib/upgrade.sh`
- Modify: `deploy/setup.sh` (call `upgrade_check` where Task 1 left the hook)
- Test: `deploy/tests/cases/{upgrade-minor,upgrade-same-tag,upgrade-same-tag-reconfigure,upgrade-refuse-downgrade,upgrade-docker-run,upgrade-unparseable,upgrade-unhealthy,upgrade-quoted-image}/`

**Interfaces:**
- Consumes: `container_labels`, `compose_up`, `wait_healthy`, `compose_logs_tail`, `ui.sh`.
- Produces: `upgrade_check` → returns 0 to continue into the normal setup flow, otherwise exits the script itself. Helpers: `image_tag_in FILE` (echoes the tag; non-zero unless exactly one matching line), `tag_cmp A B` → echoes `older|same|newer` for A relative to B, numeric on `X.Y`/`X.Y.Z`, `latest` treated as newest.
- Docker commands (exact): `docker compose --project-directory DIR exec -T ferroping /ferroping backup /data/backup-before-<new>-<SETUP_NOW>.db`, `docker compose --project-directory DIR pull`, then `compose_up DIR`.

Image line match (case-insensitive, optional quotes): `^[[:space:]]*image:[[:space:]]*["']?ghcr\.io/keibuii/ferroping:([^"'[:space:]]+)["']?[[:space:]]*$`. The replacement changes only the tag characters.

- [ ] **Step 1: Write the cases** (kit tag stamped by `run.sh` copying `setup.sh` into a temp dir with `__IMAGE_TAG__` replaced by the case's `kit-tag` file, default `0.5`; the install dir is `pre/install/`, and `container_labels ferroping` returns JSON whose `working_dir` / `config_files` point at it)

- `upgrade-minor`: installed `0.4`, kit `0.5`, answer `y`, healthy. `docker-calls.txt` order: labels inspect, backup exec (`/data/backup-before-0.5-20261215-120000.db`), pull, up, health. `install/docker-compose.yml` now says `:0.5`, and is otherwise identical; `install/docker-compose.yml.bak-0.4` equals the original. Output: CHANGELOG link `https://github.com/keibuii/ferroping/blob/main/CHANGELOG.md`, `0.4 → 0.5`, backup path. No setup question asked (answers file has only `y`).
- `upgrade-same-tag`: installed `0.5`, kit `0.5`, answer `y` → no backup call, pull + up + health; no `.bak` written.
- `upgrade-same-tag-reconfigure`: same, answers `n`, then (run from the install dir) `y` → continues into the setup questions (rest of a Caddy answer set) and asks to replace the compose file.
- `upgrade-refuse-downgrade`: installed `0.6`, kit `0.5` → exit 1, `downgrades are not supported`, no docker calls after the labels inspect.
- `upgrade-docker-run`: labels JSON has no compose keys → exit 1; output contains `docker exec ferroping /ferroping backup /data/backup.db`, `docker rm -f ferroping`, `./setup.sh`; nothing written.
- `upgrade-unparseable`: compose file with two matching image lines → exit 1, `upgrade by hand`.
- `upgrade-unhealthy`: health stays `starting` → exit 1; logs call recorded; output lists the rollback steps (`docker-compose.yml.bak-0.4`, `Backup & restore`).
- `upgrade-quoted-image`: line `    image: "ghcr.io/KeiBuii/ferroping:0.4"` → becomes `    image: "ghcr.io/KeiBuii/ferroping:0.5"`.

- [ ] **Step 2: Run tests; new cases FAIL**

- [ ] **Step 3: Implement `lib/upgrade.sh`** (labels JSON parsed with `grep -o` / `sed` on the two keys; no `jq`; `config_files` may be comma-separated: use the first; 900 s wait)

- [ ] **Step 4: Run tests + shellcheck; expect all PASS**

- [ ] **Step 5: Commit** — `feat(deploy): upgrade an existing install in place`

---

### Task 6: CI and release packaging

**Files:**
- Modify: `.github/workflows/ci.yml` (new job `deploy-kit`), `.github/workflows/release.yml` (new job `deploy-kit`, `checksums.needs`)
- Create: `deploy/tests/compose-config.sh`

**Interfaces:**
- Consumes: `deploy/tests/run.sh`, every `expected/docker-compose.yml`.

- [ ] **Step 1: Write `compose-config.sh`**: for every `deploy/tests/cases/*/expected/docker-compose.yml`, run `FERROPING_ADMIN_PASSWORD=x FERROPING_API_KEY=y docker compose -f <file> config -q`; exit non-zero on any failure, naming the file.

- [ ] **Step 2: Run it locally; expect it to pass** (external networks/volumes need not exist for `config`). If a golden fails, fix `render_compose` and the golden together.

- [ ] **Step 3: Add the CI job** `deploy-kit` (`ubuntu-latest`, `timeout-minutes: 10`, actions pinned by SHA like the other jobs): checkout, `shellcheck deploy/setup.sh deploy/lib/*.sh deploy/tests/*.sh deploy/tests/fake-docker`, `deploy/tests/run.sh`, `deploy/tests/compose-config.sh`. It runs on every CI trigger (no path filter).

- [ ] **Step 4: Add the release job** `deploy-kit` (no `needs`): `version=${GITHUB_REF_NAME#v}`; tag = `$version` when it contains `-`, else `${version%.*}`; copy `deploy/` minus `deploy/tests/` into `ferroping-deploy-${GITHUB_REF_NAME}/`; `sed` `__IMAGE_TAG__` → tag in its `setup.sh`; fail if `__IMAGE_TAG__` is still present; `tar -czf ferroping-deploy-${GITHUB_REF_NAME}.tar.gz`; upload artifact `release-deploy-kit`. Add `deploy-kit` to `checksums.needs` (its `release-*` pattern and `ferroping-*.tar.gz` glob already include the file).

- [ ] **Step 5: Verify locally**: run the release job's shell steps by hand with `GITHUB_REF_NAME=v0.5.0` and `v0.5.0-rc.1`; check the stamped tag is `0.5` / `0.5.0-rc.1` and `tests/` is absent from the tarball. Lint workflows with `actionlint` if installed.

- [ ] **Step 6: Commit** — `ci: test the deploy kit and attach it to releases`

---

### Task 7: Docs

**Files:**
- Create: `deploy/README.md`
- Modify: `README.md`, `README.vi.md` (Docker quick start, Upgrading), `CHANGELOG.md`

- [ ] **Step 1: `deploy/README.md`**: download from Releases (`curl -LO …/ferroping-deploy-vX.Y.Z.tar.gz` and `SHA256SUMS`), verify (`sha256sum -c --ignore-missing SHA256SUMS`), extract, copy to `/opt/ferroping` (recommended), `sudo ./setup.sh`, what it writes, how to upgrade (patch: `pull`/`up`; minor: new kit's `setup.sh`), moving from a `docker run` install.

- [ ] **Step 2: READMEs**: replace the quick-start `docker run` block with the kit steps, then a minimal Compose file (the "Proxy on host" shape without the network: `127.0.0.1:7464:7464`, the three env vars, the volume) for those writing their own, keeping the existing notes on uid 65532 and the loopback warnings. In "Upgrading", add the kit upgrade. Keep `README.md` and `README.vi.md` in step (same sections, Vietnamese for the latter).

- [ ] **Step 3: CHANGELOG** under `[Unreleased]` → `### Added`: **Deploy kit.** One bullet saying each release attaches `ferroping-deploy-vX.Y.Z.tar.gz`, whose `setup.sh` installs ferroping with Compose (standalone, or behind Caddy/nginx/other), prints the proxy config, and upgrades an existing install; and that the README quick start now uses it instead of `docker run`.

- [ ] **Step 4: Check**: every command in the new docs matches the script's actual output and file names (grep `setup.sh` messages for the strings quoted).

- [ ] **Step 5: Commit** — `docs: describe the deploy kit`
