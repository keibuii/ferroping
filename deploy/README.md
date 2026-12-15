# ferroping deploy kit

`setup.sh` installs ferroping with Docker Compose on a Linux server, and upgrades it
later. It needs Docker with the Compose plugin (`docker compose`), nothing else.

## Install

Download the kit and the checksums from the
[latest release](https://github.com/keibuii/ferroping/releases/latest), check them,
and run the script in the folder that will hold the install:

```sh
VERSION=$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/keibuii/ferroping/releases/latest | sed 's|.*/||')
curl -fLO "https://github.com/keibuii/ferroping/releases/download/$VERSION/ferroping-deploy-$VERSION.tar.gz"
curl -fLO "https://github.com/keibuii/ferroping/releases/download/$VERSION/SHA256SUMS"
sha256sum -c --ignore-missing SHA256SUMS

tar -xzf "ferroping-deploy-$VERSION.tar.gz"
sudo mkdir -p /opt/ferroping
sudo cp -R "ferroping-deploy-$VERSION"/. /opt/ferroping/
cd /opt/ferroping && sudo ./setup.sh
```

It asks:

1. how ferroping runs: **behind your reverse proxy**, or **standalone** (it gets a
   Let's Encrypt certificate itself and needs ports 80 and 443);
2. the public domain (and, standalone, an email for Let's Encrypt);
3. behind a proxy: which one (**Caddy**, **nginx** or **other**), whether it runs in
   Docker or on the host, and, in Docker, which Docker network ferroping shares with
   it (an existing one, or a new `ferroping-net`);
4. the time zone for alerts and the dashboard;
5. whether to start now.

It writes into the current folder:

| File | What it is |
|---|---|
| `.env` | The admin password and API key, random, mode 600. Never overwritten: delete it yourself to get new ones. |
| `docker-compose.yml` | The Compose file for your answers. Running the script again asks before replacing it (the old one is kept as `.bak`). |
| `proxy-config.txt` | The config to add to your proxy, also printed at the end. The script never edits your proxy's files. |

The data lives in the Docker volume `ferroping-data`. An existing volume of that name
is reused with its data.

## Upgrade

- **Patch release** (0.5.0 → 0.5.1): the Compose file uses the minor tag (`0.5`), so in
  the install folder run `docker compose pull && docker compose up -d`.
- **New version** (0.5 → 0.6): download the new kit and run its `setup.sh` (from any
  folder). It finds the running install and offers to upgrade it: it backs up the
  database into the volume, changes the image tag in the Compose file (keeping the old
  file as `.bak-<old tag>`), pulls, restarts and waits for the health check. If the
  new version does not come up, it prints the steps to go back; it never rolls back
  by itself. Downgrades are refused.

## Moving from a `docker run` install

The kit only manages Compose installs. `setup.sh` stops when it finds a ferroping
container started with `docker run`, and prints how to move: back up, remove the
container (`docker rm -f ferroping`: the data stays in its volume), then run
`setup.sh` again, which reuses the `ferroping-data` volume.
