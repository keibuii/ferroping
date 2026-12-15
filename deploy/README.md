# ferroping deploy kit

`setup.sh` installs ferroping with Docker Compose on a Linux server; `update.sh`
keeps it up to date. They need Docker with the Compose plugin (`docker compose`),
`curl` and `tar`, nothing else.

## Install

Download the kit and the checksums from the
[latest release](https://github.com/keibuii/ferroping/releases/latest), check them,
extract, and run `setup.sh`:

```sh
VERSION=$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/keibuii/ferroping/releases/latest | sed 's|.*/||')
curl -fLO "https://github.com/keibuii/ferroping/releases/download/$VERSION/ferroping-deploy-$VERSION.tar.gz"
curl -fLO "https://github.com/keibuii/ferroping/releases/download/$VERSION/SHA256SUMS"
sha256sum -c --ignore-missing SHA256SUMS
tar -xzf "ferroping-deploy-$VERSION.tar.gz"
cd "ferroping-deploy-$VERSION" && ./setup.sh      # or: sudo ./setup.sh (see below)
```

It asks:

1. **where the install lives**: any folder you like (`~/ferroping`, `/opt/ferroping`,
   `/srv/ferroping`, ...). Run from the extracted kit, it suggests `/opt/ferroping`
   with sudo and `~/ferroping` without. It copies the kit there, so `update.sh` is at
   hand later;
2. how ferroping runs: **behind your reverse proxy**, or **standalone** (it gets a
   Let's Encrypt certificate itself and needs ports 80 and 443);
3. the public domain (and, standalone, an email for Let's Encrypt);
4. behind a proxy: which one (**Caddy**, **nginx** or **other**), whether it runs in
   Docker or on the host, and, in Docker, which Docker network ferroping shares with
   it (an existing one, or a new `ferroping-net`);
5. the time zone for alerts and the dashboard;
6. whether to start now.

It writes into the install folder:

| File | What it is |
|---|---|
| `.env` | The admin password, API key and metrics token, random, mode 600. Never overwritten (a missing metrics token is added): delete it yourself to get new ones. In standalone mode `/metrics` faces the internet, so it needs the token as `Authorization: Bearer <token>`. |
| `docker-compose.yml` | The Compose file for your answers. Running `setup.sh` again asks before replacing it (the old one is kept as `.bak`). |
| `proxy-config.txt` | The config to add to your proxy, also printed at the end. The script never edits your proxy's files. |

The data (database, `secret.key`, certificates) lives in the Docker volume
`ferroping-data`, not in the folder. An existing volume of that name is reused with
its data. Back it up with `docker compose exec ferroping /ferroping backup /data/backup.db`.

### With sudo, or as a member of the `docker` group

Pick one and keep to it for every later command:

- **`docker` group** (simplest for an install in your home folder): add yourself once
  with `sudo usermod -aG docker $USER`, log out and in, then run `./setup.sh` and
  later `./update.sh` without sudo. The files are yours. Note that anyone in the
  `docker` group can control Docker, which is as good as root on that machine.
- **sudo**: the files, `.env` included, belong to root, so every later command needs
  sudo too (`sudo ./update.sh`, `sudo docker compose logs`). The scripts stop with a
  hint if you forget.

## Update

In the install folder:

```sh
./update.sh          # or sudo ./update.sh
```

- **Patch release** (0.5.0 → 0.5.1): the Compose file uses the minor tag (`0.5`), so
  it pulls the new image and restarts.
- **New version** (0.5 → 0.6): it downloads the new deploy kit from GitHub, checks its
  checksum (and, when `gh` is logged in, the release's build attestation: proof that
  this repository's release workflow built it) and asks. Then it replaces the kit's files in the folder and upgrades: a
  backup of the database into the volume, the new image tag in the Compose file (the
  old file is kept as `.bak-<old tag>`), pull, restart, and a wait for the health
  check. If the new version does not come up, it prints the steps to go back; it
  never rolls back by itself. Downgrades are refused.

Running a newer kit's `setup.sh` from anywhere does the same upgrade.

## Moving from a `docker run` install

The kit only manages Compose installs. `setup.sh` stops when it finds a ferroping
container started with `docker run`, and prints how to move: back up, remove the
container (`docker rm -f ferroping`: the data stays in its volume), then run
`setup.sh` again, which reuses the `ferroping-data` volume. An install made by hand
with Compose (for example from `examples/`) is found and upgraded as it is.
