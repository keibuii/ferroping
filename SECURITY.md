# Security policy

## Supported versions

Until 1.0, only the latest release receives security fixes.

## Reporting a vulnerability

Please **do not open a public issue**. Use GitHub's private reporting instead:
on the repository page, open **Security → Report a vulnerability**.

Include what you found, how to reproduce it, and what an attacker could do with
it. You will get a first reply within a week. Once a fix is released, the
advisory is published, with credit to you if you want it.

## Things worth knowing when you deploy

For a step-by-step list, see the README's
[Security checklist](README.md#security-checklist).

- **A check has a public `id` and a secret ping key.** The `id` appears in the
  API, dashboard URLs and alerts, and is safe to share or log. The ping key is
  only in `/ping/<ping-key>` URLs: anyone who has it can send pings for that
  check. ferroping masks ping keys in its own logs; keep reverse-proxy access
  logs for `/ping/` off or filtered (see README).
- **Set `base_url` to the exact address you open the dashboard at.** Dashboard
  forms (login included) from any other origin are refused with `403`, as a CSRF
  guard. An `https://` `base_url` also marks session cookies `Secure`.
- **Set `metrics_token` if `/metrics` is reachable by others.** Without it,
  `/metrics` is open to anyone who can reach the port. With it, scrapers must
  send `Authorization: Bearer <token>`.
- **Leave `allow_private_targets` off unless you need it.** Webhook targets on
  private addresses (loopback, RFC 1918, CGNAT, ULA, link-local) are refused by
  default, so whoever can create channels cannot use ferroping to reach your
  internal network. Cloud metadata endpoints, unspecified, multicast and
  broadcast addresses are refused even when it is on.
- **Set `admin_password`, `api_key` and `secret_key` to strong values.** If
  `secret_key` is unset it is generated and stored in `<data_dir>/secret.key`,
  with permissions 0600.
- **Only list real proxies in `trusted_proxies`.** Any address listed there can
  choose the client IP that ferroping records.
