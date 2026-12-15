# swarmshare

Cross-platform (Windows / macOS / Linux) peer-to-peer file sharing, shipped as a single
standalone executable (desktop app + CLI). Swarm-style transfers (download from many peers
at once) between devices registered with a self-hosted coordinator. Resumable, chunked,
BLAKE3-verified. Open source under the MIT license.

## Repositories

- This repo (public, MIT): https://github.com/onebusiness-ai/swarmshare. App, coordinator,
  installers and generic deployment files. **Nothing private goes here**: no landing page, no
  host-specific infrastructure, no internal plans.
- Private companion repo `onebusiness-ai/swarmshare-web` (checked out next to this one as
  `../swarmshare-web`): the swarmshare.onebusiness.ai landing page (`web/`), brand sources,
  the production deployment (`deploy/ob/`), and the phased plan with its
  status tracking and decision log (`docs/plan/`). When a task from the plan is finished, tick
  it there too.

## Tech stack

- Rust (edition 2024) workspace. Toolchain via rustup (`source ~/.cargo/env` if `cargo` is missing from PATH).
- Networking: [iroh](https://docs.rs/iroh) 1.x (QUIC, hole punching, relay fallback). Peers are addressed by Ed25519 public key (`EndpointId`).
- Hashing: BLAKE3. Serialization: postcard (wire) and serde.
- GUI: eframe/egui (glow renderer). Coordinator: axum + SQLite. Planned: redb (resume state), cargo-dist (packaging).
- GUI screenshots without a display: `cargo run -p swarmshare --features dev-screenshot` with
  `SWARMSHARE_DEV_SCREENSHOT=out.png SWARMSHARE_DEV_PAGE=inbox|transfers|contacts|settings`
  (and `SWARMSHARE_DEV_WAIT`, `SWARMSHARE_DEV_ACCEPT=1`, `SWARMSHARE_DEV_SEND=<file>=<ID>` +
  `SWARMSHARE_DEV_PRESS=1`) saves the window and exits. Never enabled in release builds.
  `SWARMSHARE_DEV_HIDE=1` hides the window after 3 s as closing it does (a second launch shows it).
  `SWARMSHARE_DEV_CHAT=<ID>=<text>|<text>;<ID>=...` sends chat messages once that contact is known
  (works hidden too) and `SWARMSHARE_DEV_PAGE=chats` shows the Chats page. Instead of an ID:
  `group:<name>@<ID>,<ID>` creates a group, `in:<group>` posts in one; items may be `file:<path>` or
  `react:<emoji>`. `SWARMSHARE_DEV_SNAPSHOT=1` with `SWARMSHARE_DEV_TEST_SCREEN=1` opens the chat
  snapshot editor on a test picture (never capture the real screen in tests).
  While hidden, eframe calls only `App::logic`, never `ui`: anything that must work in the
  background (tray, notifications, updates) belongs in `logic`.

## Layout

```
crates/proto   shared wire types: Manifest, ShareId, Ticket, Request/Response, framing
crates/app     the `swarmshare` binary: egui desktop app (no args) + CLI (subcommands)
crates/server  the coordinator: downloads, registry, offers, tracker, relay access hook;
               serves the website from WEB_DIR (or a plain built-in page) and the installers
deploy/        generic docker-compose for coordinator + iroh-relay (Caddy TLS)
```

## Commands

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo run -p swarmshare                                   # opens the desktop app (first run sets up the device)
cargo run -p swarmshare -- id                             # CLI: show the Device ID
cargo run -p swarmshare -- rename "My laptop"             # optional: change the name contacts see
cargo run -p swarmshare -- contacts add <DEVICE-ID>       # both sides must add each other
cargo run -p swarmshare -- send <file>                    # prints a ticket
cargo run -p swarmshare -- get <ticket> -o <dir>
cargo run -p swarmshare -- folders share <dir> --with <ID>   # shared folder; `folders run` keeps it in step
# Several devices on one machine: SWARMSHARE_DATA_DIR=/tmp/alice ... ; local coordinator:
# SWARMSHARE_COORDINATOR=http://127.0.0.1:8099 ; skip contacts in dev: --open (hidden flag)
BIND=127.0.0.1:8080 DOWNLOADS_DIR=deploy/downloads cargo run -p swarmshare-server   # landing page
docker compose -f deploy/docker-compose.dev.yml up --build                          # coordinator + dev relay
```

The default public coordinator is `https://swarmshare.onebusiness.ai` (production deployment
lives in the private repo). Self-hosting: `deploy/README.md`.
The installers `crates/server/web/install.sh` (POSIX sh: macOS, Linux incl. BusyBox) and
`install.ps1` (Windows PowerShell 5.1+) are embedded too and served at `/install.sh`, `/install.ps1`.
They install per user without admin rights and must verify the SHA-256 from `/api/downloads`.
They add a launcher (macOS `~/Applications/SwarmShare.app`, Linux app-menu entry, Windows
Start menu shortcut) using the icons the coordinator serves at `/icons/`. Linux app builds are
glibc (built on Debian 11 for compatibility); musl builds are command-line only (`variant: cli`).

## Releases and self-update

`scripts/build-release.sh` builds every package and signs `release.json` with the release key, kept
outside the repo (`~/.config/swarmshare-release/release-key`, never on a server or in git). Builds
compiled with `SWARMSHARE_UPDATE_KEY` (= `scripts/update-key.pub`) update themselves
(`crates/app/src/update.rs`); others never do. Replacing that key strands every installed app.
Publish packages first and `release.json` last.
Version numbers: fixes bump the patch; features bump the minor, except that after x.9 the major goes
up (x.9 -> (x+1).0.0). 0.10.x predates this rule, so the next feature release after it is 1.0.0.

## Conventions

- Work on feature branches (`feat/...`, `fix/...`) and merge into `main` (`--no-ff`) at
  milestones. Commit at each meaningful step.
- Devices only exchange data with **mutual contacts**. Enforce on both sides: the sender checks every
  connection and request (`Gate`), the receiver refuses tickets from non-contacts.
- Friendly names and groups (`crates/app/src/book.rs`, `contact-book.json`) are private to the device:
  never send them to the coordinator or to contacts.
- Coordinator requests are signed with the device key (`swarmshare_proto::api::sign_request`); never add
  password/session auth or any endpoint that lists or searches devices.
- Everything received from a peer is untrusted: validate manifests and file names
  (`swarmshare_proto::validate_file_name`), bound all lengths (`MAX_FRAME`, `MAX_CHUNK_SIZE`),
  and verify every chunk hash before it counts as done.
- Swarm downloads (`get.rs`): sources are the ticket's sender plus the tracker's peers (mutual
  contacts only, checked again with the `Gate`). Downloaders serve verified chunks while running
  (`send::Have`, `Request::GetHave`) and the whole file afterwards (`seeds.rs`), unless "help
  contacts" is off in Settings. Older providers drop `GetHave`: treat them as complete.
- Background mode (`background.rs`, `gui/tray.rs`, `awake.rs`): closing the window hides it behind the
  tray icon; `--background` (the login item) starts hidden; a second launch asks the running app
  (`app.port`, localhost) to show its window. Only installed (self-updating) builds add or refresh
  the login item by themselves; dev builds never register. Linux tray uses D-Bus (`ksni`), never GTK.
- Folders (`crates/proto/src/folder.rs`) are one chunked stream plus a file list sent as an extra chunk
  (`Manifest::FOLDER_VERSION`). Single files keep `Manifest::VERSION`, which 0.2+ apps can receive.
  Never follow links when sending, and never open a path from a list before `FileList::validate`.
- Screen sharing (`crates/app/src/screen/`, wire types in `crates/proto/src/screen.rs`): the picture may
  **never** use the relay. Only send while the selected path is direct, and drop queued data when it
  isn't. Control needs the sharer's explicit OK each time, and the on-top bar must stay visible.
  Test with `SWARMSHARE_DEV_TEST_SCREEN=1` (dev-screenshot builds): a test picture, and input is
  printed instead of performed. Never let a test click or type on a real desktop.
- Shared folders (`crates/app/src/sync/`, wire types in `crates/proto/src/sync.rs`): no server ever
  holds folder data or member lists; invitations travel between devices. The owner signs the member
  list, the author signs every change, and receivers check both (`open_membership`, `open_record`)
  before using anything. Never write outside the folder or through a link (`disk::check_parents`),
  never overwrite or delete without moving the old file to `.swarmshare-versions`, and only pass on
  changes whose data this device has written. Receive-only members' changes are never sent.
- Chat (`crates/app/src/chat/`, wire types in `crates/proto/src/chat.rs`): device to device between
  mutual contacts only, gated on both sides like files; no server ever holds messages. Every message
  is signed by its author and checked (`open_message`) before it's stored. A message waits on the
  author's device until the contact is reachable. Deleting a chat keeps a marker so the contact's
  copy isn't taken back in.
- Bump the ALPN suffix (`swarmshare/transfer/N`) and `Manifest::VERSION` on breaking wire changes.
- Must build and behave identically on Windows, macOS and Linux: no Unix-only APIs without a
  `cfg(windows)` counterpart.
