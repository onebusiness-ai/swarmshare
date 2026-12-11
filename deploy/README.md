# Deploying the coordinator

Everything runs on one host (the public instance is `https://swarmshare.onebusiness.ai`):

| Path | Served by |
|---|---|
| `/` | Website from `WEB_DIR` (`index.html`, `favicon.svg`), or a plain built-in page |
| `/install.sh`, `/install.ps1` | One-command installers (embedded) |
| `/icons/...` | App icons the installers use for launchers (embedded) |
| `/downloads/<file>` | Release binaries from `deploy/downloads/` |
| `/api/downloads` | JSON list of releases (version, OS, arch, size, SHA-256) |
| `/relay`, `/ping`, `/generate_204` | iroh-relay (fallback when devices can't connect directly) |
| `/api/v1/...` | Device registry, contacts, offers, tracker |

## Server requirements
- DNS `A`/`AAAA` record for `swarmshare.onebusiness.ai` → the server.
- Open ports: **TCP 80, TCP 443, UDP 443, UDP 7842**.
- Docker with Compose v2.

## First deploy
```sh
cp deploy/.env.example deploy/.env      # set ACME_EMAIL
docker compose -f deploy/docker-compose.yml --env-file deploy/.env up -d --build
```
Caddy obtains the TLS certificate on first start. The relay restarts until the
certificate files exist (usually under a minute), then picks up renewals automatically.

## Publishing a release
Build with `scripts/build-release.sh` (macOS host with Xcode command line tools and Docker),
then copy `dist/<version>/*` into the downloads folder. Names follow
`swarmshare-<version>-<target>.<ext>`:

```
swarmshare-0.2.0-universal-apple-darwin.tar.gz      macOS app (Apple silicon + Intel)
swarmshare-0.2.0-x86_64-pc-windows-gnu.exe          Windows app
swarmshare-0.2.0-x86_64-unknown-linux-gnu.tar.gz    Linux app (glibc 2.31+)
swarmshare-0.2.0-aarch64-unknown-linux-gnu.tar.gz   Linux app, ARM64
swarmshare-0.2.0-x86_64-unknown-linux-musl.tar.gz   Linux command line only (Alpine, servers)
```
`/api/downloads` lists the newest version with SHA-256 checksums; musl builds are marked
`"variant": "cli"`. No restart needed.

## Clients
The app and CLI use `https://swarmshare.onebusiness.ai` by default. To use your own server:
```sh
SWARMSHARE_COORDINATOR=https://files.example.com swarmshare
```

## Local development
```sh
docker compose -f deploy/docker-compose.dev.yml up --build   # set COORDINATOR_PORT=8088 if 8080 is taken
cargo run -p swarmshare -- --relay http://localhost:3340 send <file>
```
