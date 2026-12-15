<img src="static/favicon.svg" width="96" height="96" alt="ferroping logo">

# ferroping

**Self-hosted cron job monitoring: a fast, lightweight Healthchecks.io alternative written in Rust**

[Tiếng Việt](README.vi.md)

<p align="center"><img src="docs/assets/dashboard.gif" width="800" alt="The ferroping dashboard: the check list, a failed check with its job output, the tag filter, and a Telegram channel"></p>

ferroping is a **heartbeat monitor** (also called a *dead man's switch*) for
everything that runs on a schedule: cron jobs, backups, database dumps, ETL and
data pipelines, queue workers, scheduled CI jobs, Kubernetes CronJobs, systemd
timers.

Each job sends an HTTP request ("ping") to ferroping when it runs. When a ping
doesn't arrive on time, or a job reports a failure, ferroping alerts you on
Telegram, Slack, Discord or a webhook. Uptime monitors only notice a service that
is down; ferroping notices the job that **silently stopped running**.

```sh
# at the end of a cron job: ping on success, report the failure otherwise
0 3 * * * backup.sh && curl -fsS -m 10 https://ferroping.example.com/ping/<key> \
                    || curl -fsS -m 10 https://ferroping.example.com/ping/<key>/fail
```

### Why ferroping

- **Drop-in for Healthchecks.io ping URLs.** `/ping/<uuid>`, `/start`, `/fail`,
  `/<exit-code>` and `/log` work as in Healthchecks: move a check over with its old
  UUID and change only the host in your scripts
  ([how](#migrating-from-healthchecks)).
- **One small binary, nothing else to run.** A single static binary (or an 18.6 MB
  container image) with an embedded SQLite database: no Postgres, no Redis, no
  Python runtime. About 15 MB of RAM with 10 000 checks.
- **Fast on a small server.** 20 000 to 31 000 saved pings per second on one CPU
  over plain HTTP, about 14 600 with TLS ([measurements](#performance)).
- **No false alarms after its own downtime.** After a restart or an overload,
  ferroping waits one grace period before declaring checks down, so you don't get
  an alert storm for pings it simply missed.
- **Alerts are not lost.** They go through a durable outbox and are retried with
  backoff across restarts and flaky chat APIs.

## Features

- **Healthchecks-compatible ping API**: `/ping/<ping-key>`, `/start`, `/fail`,
  `/log`, `/<exit-code>`, with `rid` for concurrent runs.
- **Period and cron schedules**, cron in any time zone, with a grace period.
- **Run durations** measured from a `start` ping to the completion ping.
- **Notifications** via Telegram, Slack, Discord and webhooks. Alerts go through
  a durable outbox and are retried with backoff, so a restart or a flaky chat
  API doesn't lose them.
- **Web dashboard** (server-rendered, no JavaScript build) and a **REST API**.
- **Runs standalone** (plain HTTP, TLS from files, or automatic Let's Encrypt
  certificates) **or behind any reverse proxy** (Caddy, nginx, Traefik,
  Cloudflare Tunnel…). It can also listen on a Unix socket.
- **`/metrics`** in Prometheus format and **`/livez`** and **`/readyz`** for restarts and load balancers.
  Besides ping and writer counters it exposes what you need to alert on ferroping itself:
  `ferroping_build_info`, `ferroping_writer_failing`, `ferroping_merge_failing`,
  `ferroping_ping_number_conflicts_total`, `ferroping_flip_commit_delay_max_seconds`,
  `ferroping_writer_last_batch_timestamp_seconds`, `ferroping_writer_batch_seconds_sum`/`_count`,
  `ferroping_outbox_oldest_pending_age_seconds`, `ferroping_db_size_bytes`, `ferroping_db_wal_size_bytes`,
  `ferroping_process_open_fds` (Linux only) and `ferroping_metrics_scrape_errors_total`.
  A series whose query fails during a scrape is left out (never `-1`) and counted in the last one.
  Ready-made rules: [`examples/prometheus-alerts.yml`](examples/prometheus-alerts.yml).
- **Small**: an 18.6 MB container image and ~15 MB of RAM with 10 000 checks.

## Quick start

### Docker

**On a server, use the deploy kit.** Each release attaches
`ferroping-deploy-vX.Y.Z.tar.gz`. Its `setup.sh` asks how ferroping runs (behind
Caddy, nginx or another proxy, in Docker or on the host; or standalone, with a Let's
Encrypt certificate), writes `.env` (random secrets) and `docker-compose.yml`, starts
the container, and prints the config to paste into your proxy. Run again from a newer
kit, it upgrades the install. Details: [`deploy/README.md`](deploy/README.md).

```sh
VERSION=$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/keibuii/ferroping/releases/latest | sed 's|.*/||')
curl -fLO "https://github.com/keibuii/ferroping/releases/download/$VERSION/ferroping-deploy-$VERSION.tar.gz"
curl -fLO "https://github.com/keibuii/ferroping/releases/download/$VERSION/SHA256SUMS"
sha256sum -c --ignore-missing SHA256SUMS
tar -xzf "ferroping-deploy-$VERSION.tar.gz"
cd "ferroping-deploy-$VERSION" && ./setup.sh
```

It first asks for the install folder (any folder, e.g. `~/ferroping` or
`/opt/ferroping`) and copies itself there. Later, `./update.sh` in that folder updates
ferroping. Run it with sudo, or as a member of the `docker` group: see
[`deploy/README.md`](deploy/README.md#with-sudo-or-as-a-member-of-the-docker-group).

**To try it on your machine**, or to write the Compose file yourself, this is the
minimum (`docker-compose.yml`, then `docker compose up -d`):

```yaml
name: ferroping
services:
  ferroping:
    image: ghcr.io/keibuii/ferroping:latest
    container_name: ferroping
    restart: unless-stopped
    ports:
      - "127.0.0.1:7464:7464"
    environment:
      FERROPING_BASE_URL: "http://localhost:7464"
      FERROPING_ADMIN_PASSWORD: "change-me"
      FERROPING_API_KEY: "change-me-too"
    volumes:
      - ferroping-data:/data
    stop_grace_period: 30s
volumes:
  ferroping-data:
    name: ferroping-data
```

Open <http://localhost:7464>, log in, create a check, and copy its ping URL.

`stop_grace_period: 30s` gives ferroping time to write the pings still queued when it
stops (Docker's default is 10 s). The image runs as user `65532`, not root. A named
volume (as above) gets the right owner by itself. To use a host directory instead,
give it to that user first, then mount it in place of the volume
(`- /srv/ferroping:/data`):

```sh
sudo mkdir -p /srv/ferroping && sudo chown 65532:65532 /srv/ferroping
```

For this local trial, ferroping logs two warnings at startup, and both are expected:
`base_url` points at this machine (loopback) while the container listens on all
addresses, and the session cookies are not marked `Secure` because `base_url` is
plain `http://`. They go away once `FERROPING_BASE_URL` is a real `https://` URL, as in
a real deployment (see [Deployment](#deployment)).

### Binary

Download a release for Linux (x86_64 / arm64, static musl) from
[Releases](https://github.com/KeiBuii/ferroping/releases), or build it yourself:

```sh
cargo install --git https://github.com/KeiBuii/ferroping
FERROPING_ADMIN_PASSWORD=change-me ferroping
```

The binary sends alerts over HTTPS with the system's CA certificates. On a
host that has none, it uses Mozilla's CA certificates compiled into it and logs
a warning at startup: those are only as recent as the release, so install the
`ca-certificates` package or point `SSL_CERT_FILE` at a CA bundle. The Docker
images include one.

`ferroping check-config` prints the effective configuration (secrets redacted)
and one `warning:` line for each setting that is valid but probably wrong
(for example no `admin_password` or `api_key`, or a loopback `base_url` with a
public `listen`). It exits 1 if the configuration is invalid.

`ferroping init-config` writes two files into the current folder, both with mode
0600 and never over an existing file:

- `ferroping.toml`: every key set to its default, with a comment on each. No
  secrets, so it can be shared or kept in git.
- `ferroping.env`: the secrets, a generated dashboard password and API key, for
  `docker --env-file`, Compose `env_file` or systemd `EnvironmentFile`. ferroping
  does not read it itself. Keep it out of git.
  [`examples/ferroping.env.example`](examples/ferroping.env.example) is the same
  file to fill in by hand.

Edit them, then run `ferroping --config ferroping.toml` with the env file loaded.
Other names: `ferroping init-config /etc/ferroping/ferroping.toml --env-file
/etc/ferroping/env`. `--stdout` prints the config file instead and writes nothing,
for the Docker image, which has no folder to write to:
`docker run --rm ghcr.io/keibuii/ferroping:latest init-config --stdout > ferroping.toml`.
The Docker images set `FERROPING_LISTEN` and `FERROPING_DATA_DIR`, which override
`listen` and `data_dir` in the file.

### Send a ping

```sh
# at the end of a cron job
curl -fsS -m 10 --retry 3 http://localhost:7464/ping/<ping-key>

# or wrap the job: start, then the exit code
curl -fsS -m 10 http://localhost:7464/ping/<ping-key>/start
./backup.sh; curl -fsS -m 10 http://localhost:7464/ping/<ping-key>/$?
```

[`examples/cron-wrapper.sh`](examples/cron-wrapper.sh) does this for you and also
sends the last lines of the job's output.

## Ping API

Every endpoint accepts `GET`, `HEAD` and `POST`. `<ping-key>` is the check's
secret ping key (a UUID), shown as `ping_key` and `ping_url` in the API and on
the check's dashboard page. It is not the check's `id`: the `id` names the check
in the API, dashboard links and alerts, and cannot be used to ping it.

| Endpoint | Meaning |
|---|---|
| `/ping/<ping-key>` | Success |
| `/ping/<ping-key>/start` | The job started (used to measure its duration) |
| `/ping/<ping-key>/fail` | The job failed: the check goes down immediately |
| `/ping/<ping-key>/log` | Store a message, no status change |
| `/ping/<ping-key>/<0-255>` | Exit code: 0 is success, anything else is a failure |

- **`?rid=<id>`** pairs a `start` with its completion when runs overlap.
- **Request bodies** (POST) are stored with the ping, cut to `ping_body_limit`
  (10 KiB by default). Requests over 1 MiB are rejected.
- **Responses**: `200 OK`. An unknown ping key returns `404 not found`. When the
  write queue is full, ferroping returns `503` with `Retry-After: 1` instead of
  using unbounded memory. The queue is bounded twice: at most
  `writer_queue_capacity` pings, and at most `writer_queue_bytes` bytes of ping
  bodies (64 MiB by default).
- **Paused checks** resume on their next ping.

### Status rules

These follow Healthchecks:

- **First ping**: a new check becomes `up` on its first success.
- **Period schedule**: down when no ping arrives within *period + grace*.
- **Cron schedule**: down when the expected run is more than *grace* late.
- **Unfinished run**: a `start` with no completion within *grace* means down.
- **When you're notified**: only on a change between `up` and `down`. Repeated
  pings in the same state are quiet.

**Difference from Healthchecks: no false DOWN storm after ferroping was impaired.**
After a restart, a failing database write, a full ping queue (pings answered 503) or a
wall-clock jump, ferroping may have missed pings that were sent. It then holds new
`up` → `down` changes for one *grace* period after the impairment, and a ping in that
window cancels the change. Impairments less than 5 minutes apart form one episode, and the
hold never runs past one grace after the later of the check's deadline and the episode's
start, so even endless 503s cannot silence alerts. The trade-off: after ferroping was
impaired, a real outage is reported at most one grace period late. A check that was
already `down` stays `down` across a restart and is not alerted again.

**Cron schedules across a daylight-saving change.** On the spring-forward day a run
whose time falls in the skipped hour (say `30 2 * * *` in `Europe/Berlin`) is expected
at 03:00 local, right after the jump, as Vixie cron and cronie run it. On the
fall-back day a repeated time counts once, at its first occurrence. A host scheduler
that skips the missing hour instead of running the job after the jump sends no ping
that day, which means one false DOWN a year. Use a larger grace, or avoid scheduling
between 02:00 and 03:00 local time.

### Migrating from Healthchecks

Only the ping URLs are compatible; the REST API is ferroping's own.

1. **Recreate each check** with `POST /api/v1/checks`, passing its old
   Healthchecks UUID as `"ping_key"`, so your jobs keep their URLs. (The
   dashboard's New check form has the same optional field.) ferroping gives the
   check a new public `id`.
2. **Update your scripts**: replace `https://hc-ping.com` (or your own Healthchecks
   host) with your ferroping `base_url`.

## Configuration

Settings are read in this order, later wins:

1. built-in defaults;
2. a TOML file (`--config path` or `FERROPING_CONFIG`; `ferroping init-config`
   writes one with every default, or see
   [`examples/ferroping.toml`](examples/ferroping.toml));
3. environment variables.

Each key below is also a TOML key, written in lowercase without the prefix
(`FERROPING_LISTEN` → `listen`). Lists are comma-separated in environment
variables.

| Variable | Default | Meaning |
|---|---|---|
| `FERROPING_LISTEN` | `127.0.0.1:7464` | `host:port`, or `unix:/path/to.sock` |
| `FERROPING_UNIX_SOCKET_MODE` | unset | Permission bits of the unix socket file, in octal (`660`); unset leaves what the umask gives. Only with a `unix:` listen address |
| `FERROPING_DATA_DIR` | `./data` (`/data` in Docker) | Database, secret key and ACME certificates. Set to mode 0700 at startup, so use a dedicated directory |
| `FERROPING_BASE_URL` | `http://127.0.0.1:7464` | Public URL, used in ping URLs and alert links. Must match the address you open in the browser: dashboard forms (login included) are refused with `403` when their origin differs |
| `FERROPING_ADMIN_PASSWORD` | unset | Dashboard password. Unset means the dashboard login is disabled |
| `FERROPING_API_KEY` | unset | REST API key. Unset means the API is disabled. An empty value is refused at startup (as for the password and secret key) |
| `FERROPING_SECRET_KEY` | generated | Base64, at least 64 bytes; encrypts session cookies. If unset, it is generated into `<data_dir>/secret.key` |
| `FERROPING_PING_BODY_LIMIT` | `10240` | Bytes of a ping body that are stored |
| `FERROPING_WRITER_BATCH_MAX` | `5000` | Events per database transaction |
| `FERROPING_WRITER_FLUSH_MS` | `150` | Longest time a ping waits before it is written |
| `FERROPING_WRITER_QUEUE_CAPACITY` | `100000` | Pings that may wait for the database; beyond that, `503` |
| `FERROPING_WRITER_QUEUE_BYTES` | `67108864` | Body bytes that may wait for the database (64 MiB); beyond that, `503`. The bytes are released when the writer takes a ping off the queue, not when it is saved: while database writes are failing, the batch being retried holds its bodies too, so body memory can approach twice this value |
| `FERROPING_PINGS_KEPT_PER_CHECK` | `100` | Ping history kept per check, `1` to `10000` (anything else is a startup error). Applied at each merge of staged pings (every 10 writer batches): a check is trimmed when it next gets a ping, so lowering it does not shrink a check that no longer gets pings |
| `FERROPING_FLIPS_KEPT_PER_CHECK` | `100` | Status-change history kept per check, `1` to `10000` (any other value stops the start) |
| `FERROPING_RETENTION_INTERVAL_SECS` | `300` | How often old status changes, sent/failed alerts and login-limiter entries are trimmed (pings are trimmed by the writer, not by this), `1` to `604800` (7 days) |
| `FERROPING_SQLITE_CACHE_MB` | `16` | SQLite page cache of each shared connection (API, dashboard, alerts, retention) |
| `FERROPING_WRITER_CACHE_MB` | `64` | SQLite page cache of the writer's connection; sets the write throughput with a full database of many checks |
| `FERROPING_TRUSTED_PROXIES` | empty | IPs/CIDRs allowed to set the client IP through `X-Forwarded-For` / `Forwarded` |
| `FERROPING_TLS_CERT`, `FERROPING_TLS_KEY` | unset | PEM files: serve HTTPS with this certificate |
| `FERROPING_ACME_DOMAINS` | empty | Get certificates from Let's Encrypt for these domains |
| `FERROPING_ACME_EMAIL` | unset | Contact address for Let's Encrypt |
| `FERROPING_ACME_STAGING` | `false` | Use the Let's Encrypt staging server (for testing) |
| `FERROPING_HTTP_REDIRECT_LISTEN` | unset | With TLS on, also listen here (e.g. `0.0.0.0:80`) and redirect every request to the same path on `base_url`'s host, which must then be `https://` (the client's `Host` header is not used) |
| `FERROPING_MAX_CONNECTIONS` | `10000` | Most client connections open at once; more wait in the OS accept queue. Keep it below the process's file-descriptor limit |
| `FERROPING_METRICS_ENABLED` | `true` | Serve `/metrics` |
| `FERROPING_METRICS_TOKEN` | unset | When set, `/metrics` requires `Authorization: Bearer <token>`. Must not be empty |
| `FERROPING_LOG_FORMAT` | `pretty` | `pretty` or `json` |
| `FERROPING_ALLOW_PRIVATE_TARGETS` | `false` | Let notifications go to private addresses (loopback, `10/8`, `172.16/12`, `192.168/16`, `100.64/10`, `fc00::/7`, `fe80::/10`). See [Webhook targets](#webhook-targets) |
| `FERROPING_NOTIFY_TIMEZONE` | `UTC` | IANA time zone for the times in alert messages and on the dashboard (`Asia/Ho_Chi_Minh`, `Europe/Berlin`). Webhook JSON always carries UTC |

Logging verbosity uses `RUST_LOG` (for example `RUST_LOG=ferroping=debug`).

## Deployment

| Mode | When | Settings |
|---|---|---|
| Plain HTTP | Behind a proxy that handles TLS, or local use | `FERROPING_LISTEN=127.0.0.1:7464` |
| Unix socket | Behind a proxy on the same host | `FERROPING_LISTEN=unix:/run/ferroping/ferroping.sock` |
| TLS from files | Standalone, with your own certificate | `FERROPING_TLS_CERT`, `FERROPING_TLS_KEY` |
| Automatic TLS | Standalone, public domain | `FERROPING_ACME_DOMAINS`, `FERROPING_ACME_EMAIL` |

- **Automatic TLS** uses the TLS-ALPN-01 challenge, so Let's Encrypt must reach
  ferroping on port 443. Certificates are cached in `<data_dir>/acme`.
- **A Unix socket** is created by ferroping's user, and a proxy needs write
  permission on it to connect. A proxy running as root (Caddy in its official
  image) connects with the default mode. A proxy running as another user (nginx as
  `www-data`) needs a shared group and `FERROPING_UNIX_SOCKET_MODE=660`, with the
  socket's directory owned by that group (e.g. systemd `RuntimeDirectory=` with
  `Group=`). Over a socket the proxy is always trusted for `X-Forwarded-For`, so
  it must set that header itself (Caddy and nginx's `proxy_set_header` do).
- **Ports below 1024** need the `CAP_NET_BIND_SERVICE` capability when not
  running as root. The systemd unit in `examples/` sets it. In Docker, map
  `443:8443` as `examples/docker-compose.yml` does.
- **A proxy-only build** can drop the TLS code:
  `cargo build --release --no-default-features`.

### Examples

[`examples/`](examples/) has:

- `docker-compose.yml`: standalone with Let's Encrypt;
- `docker-compose.caddy.yml` with a `Caddyfile`, and `nginx.conf`: behind a proxy;
- `docker-compose.caddy-unix.yml` with `Caddyfile.unix`: behind Caddy over a unix
  socket (no TCP port between them; about 19% more pings/s on one CPU);
- `ferroping.service`: a hardened systemd unit, ready for nginx over a unix socket
  (`Group=www-data`, everything but the socket private);
- `ferroping.toml`: every key, explained, set up for a server behind a proxy;
- `ferroping.env.example`: the secrets as an env file to fill in.

**Unix socket checklist.** Whoever can connect to the socket is trusted to set
`X-Forwarded-For`, so only the proxy may reach it:

- mode `660` with a group that holds only ferroping and the proxy, or the default
  mode when the proxy runs as root; never `666` or `777`;
- the socket in its own directory (`/run/ferroping`, mode `750`), not in `/tmp`;
- a strict umask (`UMask=0077` in systemd);
- the proxy replaces `X-Forwarded-For` with the address it saw (Caddy does;
  nginx: `proxy_set_header X-Forwarded-For $remote_addr`);
- in Docker, the socket's volume mounted only into ferroping and the proxy.

The Compose files read the admin password (and, for `docker-compose.yml`, the API
key) from your shell or an `.env` file next to them, and refuse to start without
them: `FERROPING_ADMIN_PASSWORD=... FERROPING_API_KEY=... docker compose up -d`, or
`cp ferroping.env.example .env`, fill it in, then `docker compose up -d`.

### Health endpoints

| Endpoint | Meaning | Use it for |
|---|---|---|
| `/livez` | The process is up and serving HTTP. No database access. | Restarts (liveness) |
| `/readyz` | Ready for traffic: the database answers and the writer is running and saving pings. `503` otherwise. Check rows that could not be loaded at startup do not make it unready (that would route no pings at all); they are reported by the `ferroping_checks_unreadable` metric and the startup log. `/healthz` is an alias. | Load balancers (readiness) |

They need no authentication and their bodies reveal nothing sensitive.

**Do not restart on a failing `/readyz` caused by a full disk.** Pings wait in
memory while the writer retries; a restart would lose them. Free the disk
instead and ferroping recovers by itself.

`ferroping healthcheck [--url <http-url>]` probes a running server and exits `0`
or `1`. The Docker images run it as their `HEALTHCHECK` (the image has no `curl`).
It reads the same config as `serve` (`listen`, from TOML and `FERROPING_*`) and
never opens the database:

- plain TCP: `GET /livez` (an unspecified address such as `0.0.0.0` is probed
  through loopback);
- unix socket: `GET /livez` over the socket;
- TLS (files or ACME): only a TCP connect to the TLS port, with no handshake. It
  shows the process is accepting connections, which is all liveness needs.

`--url` overrides the target and accepts `http://` only. The probe gives up after
3 seconds. The images also set `FERROPING_LOG_FORMAT=json`.

### Behind a reverse proxy

- **Set `FERROPING_BASE_URL`** to the public `https://` URL. Session cookies
  are marked `Secure` when it is https.
- **Set `FERROPING_TRUSTED_PROXIES`** to the proxy's address, so stored client
  IPs are real and cannot be spoofed. This also matters for security: after 10
  wrong dashboard passwords or API keys within 15 minutes, an IP is locked out
  for 15 minutes (HTTP 429, the right secret is refused too). Without
  `trusted_proxies`, every client shares the proxy's IP, so one attacker would
  lock everyone out. Over a Unix socket the proxy must send `X-Forwarded-For` too, or all clients share
  one bucket. `/ping/` is never rate limited this way.
- **Turn off or filter the proxy's access log for `/ping/`.** The ping key in a
  ping URL is its secret: anyone who has it can send pings. ferroping masks ping
  keys in its own logs, but your proxy logs every full URL. `examples/nginx.conf` shows
  `access_log off` for that location.
- **A ping key can push out ping history.** Whoever has a check's ping key can send
  enough pings to replace its newest `pings_kept_per_check` pings within seconds
  (older ones are trimmed at the next merge). Status changes and sent alerts are not
  affected. Treat ping URLs as secrets; ferroping has no per-check rate limit yet.

## REST API

All endpoints are under `/api/v1` (see [API versioning](#api-versioning)). Authenticate with
`Authorization: Bearer <api_key>` or `X-Api-Key: <api_key>`. Requests and
responses are JSON. Errors look like `{"error": "...", "code": "..."}`.

| Method and path | Action |
|---|---|
| `GET /checks`, `POST /checks` | List, create |
| `GET`, `PATCH`, `DELETE /checks/{id}` | Read, update, delete |
| `POST /checks/{id}/pause` | Pause until the next ping |
| `GET /checks/{id}/pings`, `GET /checks/{id}/flips` | Ping history, status changes |
| `GET /channels`, `POST /channels` | List, create |
| `GET`, `PATCH`, `DELETE /channels/{id}` | Read, update, delete |
| `POST /channels/{id}/test` | Send a test message |

`GET /checks` is paged and sorted by name. It returns
`{"checks": [...], "next": "<cursor>"}`; pass `next` back as `?after=` for the
following page, until `next` is `null`. The cursor is opaque. Other parameters:
`limit` (default 100, at most 500), `status` (`new`, `up`, `down`, `paused`) and
`tag` (an exact tag). A malformed `after` or `status` is a `400 invalid_input`.

```sh
curl -X POST http://localhost:7464/api/v1/checks \
  -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"name": "nightly-backup", "schedule": {"kind": "cron", "cron": "0 3 * * *", "tz": "Asia/Ho_Chi_Minh"}, "grace_secs": 1800}'
```

The response has the check's public `id` (chosen by the server; sending `id`
is a `400`), its secret `ping_key` and its `ping_url`. A period schedule is
`{"kind": "period", "period_secs": 3600}`. `period_secs` and `grace_secs` must each
be at least 60 and at most 31536000 (one year), as in Healthchecks; anything else is
a `400`. Optional fields:

- `ping_key`: keep an existing ping URL's UUID (default: a new random one).
  It must not equal another check's `ping_key` or `id`; otherwise the answer is
  `409 conflict`;
- `description`, `tags`;
- `channels`: a list of channel ids to notify.

## Notifications

Create a channel in the dashboard (**Channels → New**) or with
`POST /api/v1/channels`, using a `kind` and a `config` from the table below.
Then link it to checks and press **Test**.

| `kind` | `config` |
|---|---|
| `telegram` | `{"bot_token": "123:ABC…", "chat_id": "-100123…"}`, optionally `"message_thread_id": 42`. See [Telegram](#telegram) |
| `slack` | `{"webhook_url": "https://hooks.slack.com/services/…"}` (incoming webhook) |
| `discord` | `{"webhook_url": "https://discord.com/api/webhooks/…"}` |
| `webhook` | `{"url": "https://example.com/hook"}`: receives a JSON POST |

Each alert includes the check name, its new status, the last ping time, and a
link to the dashboard. When a `fail` or non-zero exit-code ping takes a check down,
the alert also shows what the job sent: the end of the ping body, at most 500
characters (send your job's last lines, e.g. `tail -n 20 job.log | curl --data-binary @- …/fail`).
Times are shown in `notify_timezone` (`FERROPING_NOTIFY_TIMEZONE`, default UTC). Delivery
works like this:

- **At least once.** An alert is marked sent only after the endpoint accepted
  it. If ferroping stops (or the request times out) after the endpoint got it
  but before that is recorded, the alert is sent again. Webhook JSON v1 carries
  no event id; a receiver that must not act twice can de-duplicate on
  `check_id`, `status` and `at`.
- **Retried for about a day.** A failed delivery is retried with exponential
  backoff (10 s, 30 s, 90 s, … then once an hour), for about a day (30
  attempts). After that it counts as failed in the logs and in `/metrics`.
  Alerts queued while ferroping itself was down for more than about a day
  get one delivery try before they are given up.
- **Rate limits are respected.** When a channel answers `429 Too Many
  Requests`, ferroping waits as long as its `Retry-After` says (at most one
  hour; Telegram's `retry_after` is read too) and the wait does not use up an
  attempt. An alert that is still rate limited after about a day is given up.
- **Down before Up.** For each check and channel, alerts go out in order: an
  Up is never sent before the Down it ends, even while that Down is waiting
  to be retried.
- **One at a time per channel.** Alerts to the same channel are sent one after
  another, so a burst does not trip its rate limit. Different channels are
  sent in parallel, and a channel that is down or slow does not hold up the
  others.

### Telegram

1. Create a bot with @BotFather (`/newbot`); it gives you the **bot token**.
2. Add the bot to the group, or make it an admin of the channel. For a private
   chat, send the bot a message first.
3. Find the **chat id**: open `https://api.telegram.org/bot<token>/getUpdates`
   after a message in that chat and read `chat.id` (groups and channels start with
   `-100`). A public channel can also be given as `"@channel_name"`.
4. **To post in one topic of a forum group**, add `"message_thread_id"`. It is
   the number before the message number in a message link: in
   `https://t.me/c/1234567890/42/100` the topic is `42`. Make one channel per topic
   and link each check to the channel of its topic. Without it, messages go to the
   General topic.

Messages use Telegram's HTML formatting (the check name in bold, a link to the
dashboard). A recovery (Up) arrives silently, without a notification sound; a Down
and a test message ring as usual.

### Secrets in channel configs

The bot token and the webhook URLs grant the right to post, so the API and the
dashboard never show them back:

| kind | shown as |
|---|---|
| `telegram` | `"bot_token": "123456:***"` (the bot's id, the secret part hidden) |
| `slack`, `discord` | the last part of the URL (the key) is `***`; a Discord `?thread_id=` is kept |
| `webhook` | query values and a password are `***`; the host and path are shown, so put a webhook's secret in the query (`?token=…`) |

To change other fields, send the config back as shown, or without the secret
field (or with it empty): the stored value is kept. The dashboard's **Edit** page
works the same way: leave the secret field empty to keep it. A config that still
holds `***` is refused. The secrets are stored in plain text in the database file,
so protect it and its backups like a password file.

A Discord webhook can post into a thread: add `?thread_id=<id>` to its URL.

### Webhook targets

Whoever can create a channel chooses where ferroping sends requests, so the
targets are checked (a guard against SSRF). The cloud metadata address
(`169.254.0.0/16`, `fd00:ec2::254`), `0.0.0.0`/`::`, multicast and broadcast
addresses are never allowed. Private addresses (loopback, `10/8`,
`172.16/12`, `192.168/16`, `100.64/10`, `192.0.0/24`, `198.18/15`, `240/4`,
`fc00::/7`, `fe80::/10`, `fec0::/10`) are refused
unless `allow_private_targets = true` (`FERROPING_ALLOW_PRIVATE_TARGETS`),
for example when your webhook receiver runs on the same network. IPv6
addresses that embed an IPv4 address (`::ffff:…`, NAT64 `64:ff9b::/96`, 6to4
`2002::/16`) are judged as that IPv4 address. The check
applies to the addresses a hostname resolves to at the moment of sending, and
to every redirect (at most 3 are followed). Proxy environment variables are
not used for notifications. When an endpoint answers with an error, only the
HTTP status is shown and logged, never the response body.

A `webhook` channel receives this JSON (`event` is `"test"` for the **Test**
button):

```json
{
  "version": 1,
  "event": "flip",
  "check_id": "…",
  "check_name": "nightly-backup",
  "status": "down",
  "previous_status": "up",
  "at": "2026-12-02T03:40:00Z",
  "last_ping_at": "2026-12-01T03:02:11Z",
  "reason": "deadline missed",
  "detail": null,
  "url": "https://ping.example.com/checks/…",
  "text": "…"
}
```

## API versioning

Every contract that other programs depend on carries a version:

| Contract | Version | Where |
|---|---|---|
| REST API | `v1` | in the URL: `/api/v1/…` |
| Webhook payload | `1` | the `"version"` field |
| Ping API | none | `/ping/…` follows Healthchecks' URLs, so existing clients keep working |

`/livez`, `/readyz`, `/healthz`, `/metrics` and the dashboard pages are not versioned APIs.

Within a version, changes are only additive: new endpoints, new optional
request fields, new response fields. Clients must ignore response fields they do
not know. A breaking change (removing or renaming a field, changing its type or
meaning, making an optional field required) gets a new version, `/api/v2` or
`"version": 2`, served beside the old one. The old version stays for at least
one more minor release; its deprecation is announced in `CHANGELOG.md`, and its
responses then carry `Deprecation` and `Sunset` headers.

The API version is separate from the release version (`0.1.0`, …): a new
release can keep serving `/api/v1` unchanged.

## Durability trade-offs

An accepted ping is applied in memory at once: status, deadlines and alerts are
decided right away. It is written to SQLite a moment later, in batches. That
is what makes ferroping fast, and it shapes what a crash can lose:

- **Accepted but not yet written.** Normally that is at most one batch
  (150 ms). Under heavy load, pings can wait longer in the write queue: up to
  `writer_queue_capacity` events (100 000; a few seconds at full speed). If the
  process dies (`kill -9`, a crash, a power cut), that queue is lost: those pings,
  and any status change among them. After a restart, deadlines missed in the
  meantime are found again from the database, so a *missing* job still alerts.
  An explicit `fail` ping that was still in the queue is the one alert that can
  be lost.
- **Already written.**
  - Status changes and their alerts are saved in one transaction, flushed to
    disk (`synchronous = FULL`), so they survive power loss too. Alerts not yet
    sent are sent after a restart.
  - Ping history is committed without that flush. It survives a process crash,
    but on power loss or an OS crash the last few batches can roll back.
- **A failing disk.** If SQLite cannot write, ferroping keeps the batch and
  retries it. Pings get `503` and `/readyz` reports the problem until it
  recovers.

## Backup & restore

```sh
ferroping backup /backups/ferroping-$(date +%F).db
```

This writes a consistent copy of the database with SQLite's `VACUUM INTO`. It is safe
while the server runs, never runs migrations, refuses a DEST that already exists, and
creates DEST with mode 0600 (it holds the secret ping keys). Also copy
`<data_dir>/secret.key` and `<data_dir>/acme/`. To restore: stop ferroping, replace
`ferroping.db`, delete any old `ferroping.db-wal` and `ferroping.db-shm` (for a raw
volume snapshot instead restore the `.db` with its own `-wal` and `-shm` from the same
snapshot), then start. Prefer `ferroping backup` over raw copies. Litestream
works for continuous backups. Details and a runbook for failures:
[`docs/operations.md`](docs/operations.md).

## Security checklist

Before exposing ferroping, go through this list. The reasons behind each item are in
[`SECURITY.md`](SECURITY.md) and the sections linked below.

**Secrets and access**

- [ ] `FERROPING_ADMIN_PASSWORD` and `FERROPING_API_KEY` are long random values
      (`ferroping init-config` generates them), kept in an env file or a secret
      store with mode 0600, not in `ferroping.toml` or in git.
- [ ] `FERROPING_METRICS_TOKEN` is set if `/metrics` can be reached by others.
- [ ] `FERROPING_BASE_URL` is the exact `https://` address you open the dashboard
      at: it is the CSRF guard, and it marks session cookies `Secure`.
- [ ] Ping URLs are treated as secrets: anyone who has one can send pings for that
      check.

**Network**

- [ ] Users reach ferroping over HTTPS only: automatic TLS, TLS from files, or a
      reverse proxy ([Deployment](#deployment)).
- [ ] Without a proxy in front, `FERROPING_LISTEN` binds where it must and no wider
      (the default is `127.0.0.1`).
- [ ] Behind a proxy, `FERROPING_TRUSTED_PROXIES` lists exactly the proxy's address,
      so the login lockout counts real client IPs
      ([Behind a reverse proxy](#behind-a-reverse-proxy)).
- [ ] The proxy's access log for `/ping/` is off or filtered (it would record every
      ping key).
- [ ] `FERROPING_ALLOW_PRIVATE_TARGETS` stays off unless a webhook receiver must be
      on your private network ([Webhook targets](#webhook-targets)).

**Data at rest**

The database holds the ping keys and the channels' bot tokens and webhook URLs in
plain text. ferroping creates the data directory with mode 0700 and the database
files and backups with mode 0600, so only its own user (and root) can read them.

- [ ] The data directory (the Docker volume) is readable only by ferroping's user.
      In Docker, anyone in the `docker` group can read every volume: treat that
      group as root.
- [ ] Backups are encrypted before they leave the host (`age`, `gpg`, or a backup
      tool that encrypts, such as restic or borg), and include
      `<data_dir>/secret.key`:
      ```sh
      ferroping backup /tmp/fp.db && age -r <public-key> -o fp.db.age /tmp/fp.db && rm /tmp/fp.db
      ```
- [ ] The disk (or cloud volume and its snapshots) is encrypted.

**Keeping it up to date**

- [ ] You run the latest release (until 1.0 only the latest gets security fixes),
      and watch the repository's releases for security advisories.

**If a secret leaks**

- **Admin password or API key:** change it and restart ferroping. A new admin
  password also ends every dashboard session.
- **A bot token or webhook URL:** revoke it at the provider (Telegram: `/revoke`
  with @BotFather; Slack and Discord: delete the webhook and create a new one), then
  update the channel.
- **A ping key:** create a new check with a new key and update the job that pings
  it.
- **The database or a backup:** all of the above for every channel and check in it.

## Capacity

- **RAM** ≈ 600 B per check + `writer_cache_mb` + `sqlite_cache_mb` × 8 connections + `writer_queue_bytes`.
- **Disk**, worst case: `pings_kept_per_check` × `ping_body_limit` × checks, plus indexes.

The derivation is in [`docs/operations.md`](docs/operations.md#capacity).

## Upgrading

**Installed with the deploy kit:** run `./update.sh` in the install folder. A patch
release only needs the new image (the Compose file uses the minor tag, such as `0.5`).
For a new minor version it downloads the new kit, checks its checksum (and its build attestation when `gh` is logged in) and asks, then
backs up the database, changes the image tag, restarts and waits for the health check
(see [`deploy/README.md`](deploy/README.md#update)).

Migrations run at start. Take a backup first (`ferroping backup`). Rolling back after a
new migration is not supported: restore the pre-upgrade backup with the old binary
instead. See [`docs/operations.md`](docs/operations.md#upgrading-and-rolling-back).

The migration `0002` (ping storage) rewrites the ping tables. It needs free disk about
twice the size of the database (the new tables plus the WAL) and about 0.5 GB of RAM
(measured on a 1.2 GB database with 2 million pings), and on a large database it can
take minutes. Afterwards the file stays about that much larger: SQLite reuses the freed
pages but never shrinks the file. To get a compact file, `ferroping backup` writes a
compacted copy (`VACUUM INTO`); stop the server and restore from that copy. During the
migration the server does not answer `/livez`; the log shows when it starts and ends.
The Docker image's health check waits 10 minutes (`--start-period=10m`). On Kubernetes
give the first start enough time (a startup probe) or relax the probes for that upgrade.

**From v0.1 to v0.2**, besides the migration above:

- **The default port is now 7464**, not 8000. If you relied on the default (a
  `-p 8000:8000` mapping, a proxy pointing at `:8000`, `base_url` left at its
  default), either set `FERROPING_LISTEN` (`0.0.0.0:8000` in Docker,
  `127.0.0.1:8000` for the binary) and `FERROPING_BASE_URL` to keep 8000, or move the
  mapping and the proxy to 7464 (`-p 8000:7464` keeps the outside port).
- `pings_kept_per_check` and `flips_kept_per_check` must be between 1 and 10000, and
  `retention_interval_secs` between 1 and 604800; any other value stops the start.
  Check your config with `ferroping check-config` before switching.

**From v0.2 to v0.3** (no migration):

- **The API no longer returns channel secrets.** `GET /api/v1/channels` shows the
  Telegram bot token as `123456:***`, the key of a Slack or Discord webhook URL as
  `***`, and a webhook URL's query values and password as `***`. A script that read
  these values back from the API must keep its own copy. Sending a channel's config
  back unchanged (or without the secret field) keeps the stored secret.
- **Telegram messages are HTML**, and recoveries (Up) arrive without a notification
  sound. Nothing to configure; a bot that parses ferroping's messages should expect
  the new text.

**From v0.3 to v0.4:** migration `0003` adds one column (`flips.detail`); it runs
instantly and rewrites nothing. As with any migration, v0.3 will not start on the
database afterwards, so take a backup first if you may want to go back. Alert texts
show times in UTC as before unless you set `notify_timezone`.

## Performance

Measured on 2026-12-04 in a Docker container limited to **1 CPU** (a 2-CPU VM on a
laptop), with the default configuration (each check keeps 100 pings,
`writer_cache_mb` = 64, `sqlite_cache_mb` = 16). Method, raw numbers and every
experiment: [`bench/RESULTS.md`](bench/RESULTS.md).

| Scenario | Saved pings/s | p99 latency |
|---|---|---|
| 100 000 checks pinged round-robin, paced at 20 000/s | **20 000** (all) | 3.3 ms |
| 100 000 checks, overload: the most it sustains | **~21 000** | 3.4 ms |
| 10 000 checks, full history, retention running, overload (10 min) | **31 200** | 4.1 ms |
| TLS (cert files), 100 000 checks, overload ¹ | **~14 600** | 4.4 ms |
| Behind Caddy on the same CPU, 100 000 checks, overload ¹ | **~7 800** | 21.6 ms |
| Behind Caddy on the same CPU, over a Unix socket, overload ¹ | **~9 400** | 17.7 ms |
| Behind nginx on the same CPU (plain HTTP to nginx), overload ¹ | **~10 300** | 5.8 ms |
| Behind nginx on the same CPU, over a Unix socket, overload ¹ | **~11 800** | 5.1 ms |
| 100 000 checks, a full database (10.6 M pings, 583 MB), overload ² | **~12 250** | 4.0 ms |

¹ Measured on 2026-12-05, a slower day on the same host: plain HTTP saved about
14 600/s in the same runs, so TLS costs little on top of it. Behind Caddy, Caddy uses
most of the shared CPU (ferroping about 42%); over a Unix socket instead of TCP both
use about 14% less CPU per request. nginx needs far less CPU than Caddy (about 9 MiB of
memory against 55), so behind it ferroping itself is the limit again.

² Measured on 2026-12-05. A full database is slower because each merge touches pages
all over the file; the writer's 64 MiB page cache (`writer_cache_mb`) keeps most of
them, and with 16 MiB it saved about 9 600/s.

- **Alerts:** a status change is readable through the API within 251 ms at p99 under
  10 000 pings/s. Under overload, the longest wait from a status change to its commit
  was 3.8 s.
- **Reading history:** `GET /api/v1/checks/{id}/pings?limit=100` answers in 12.4 ms at
  p99 (5.9 ms when each check keeps 10 000 pings).
- **Memory:** 96 MiB with 10 000 checks under load, about 130 MiB with 100 000, and
  about 195 MiB with 100 000 checks and a full database (the writer's cache full).
- **Disk:** with 100 pings kept per check, 10 000 checks take about 65 MB.

## Roadmap

These are not in ferroping yet and are candidates for later versions:

- multiple users, teams and permissions;
- email, Zalo, PagerDuty and SMS channels;
- metric payloads in pings, threshold rules, duration anomalies;
- check groups, and active probing when a ping is missed;
- storage other than SQLite, high availability;
- ping by email, slug-based ping URLs, status pages and badges.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). [docs/architecture.md](docs/architecture.md)
explains how the pieces fit together. The code is commented for people
learning Rust: each module starts with a note on the Rust concepts it shows.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
