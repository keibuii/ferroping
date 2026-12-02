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

- **A check's UUID is its ping secret.** Anyone who knows it can send pings.
  Keep reverse-proxy access logs for `/ping/` off or filtered (see README).
- **Set `admin_password`, `api_key` and `secret_key` to strong values.** If
  `secret_key` is unset it is generated and stored in `<data_dir>/secret.key`,
  with permissions 0600.
- **Only list real proxies in `trusted_proxies`.** Any address listed there can
  choose the client IP that ferroping records.
