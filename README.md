# SwarmShare

Send big files straight to people you trust. SwarmShare moves files directly between
devices (Windows, macOS, Linux), with no cloud storage in between and no size limit. If a
connection drops, it picks up exactly where it left off.

- **Mutual contacts only.** Each device gets a short Device ID (like `K7Q2-9XMA-3FDP`). Two
  devices can exchange files only after both have added each other. There is no directory and
  no search.
- **Direct and encrypted.** Connections use QUIC via [iroh](https://iroh.computer): hole
  punching when possible, an end-to-end encrypted relay when not.
- **Verified and resumable.** Files move in 1 MiB chunks, each checked with BLAKE3 before it
  counts. Downloads survive restarts and network changes.
- **Swarm speed.** When several of your contacts have the same file, you download different
  pieces from each of them at once, including from contacts still downloading it themselves.
  If the sender goes offline, a contact who has the file can stand in. Only mutual contacts
  take part, and each piece is checked against its hash as always. (Turn off sharing what you
  received in Settings.)
- **Screen sharing.** Show your screen to a contact, and let them control it if you allow it. The
  picture only ever travels directly between the two devices. Share from macOS 12.3+ or Windows;
  watch from anywhere.
- **Shared folders.** Share a folder with contacts and it stays the same on every device: what
  anyone adds, changes or deletes reaches everyone, passing through members who are each other's
  contacts. Files go directly from device to device; no server keeps a copy. The owner decides
  who may change it and who only receives. When two people change a file at once, both versions
  are kept, and replaced or deleted files stay in `.swarmshare-versions` for 30 days.
  `swarmshare folders --help` for the command line.
- **Always reachable.** Closing the window keeps SwarmShare running behind its icon in the menu
  bar (macOS), notification area (Windows) or panel (Linux), and it starts at login, so contacts
  can send to you and shared folders stay in step. A notification tells you when files arrive
  in your Inbox. All three can be switched off in Settings.
- **One program.** `swarmshare` opens the desktop app; `swarmshare <command>` is the CLI.

## Install

macOS and Linux:
```sh
curl -fsSL https://swarmshare.onebusiness.ai/install.sh | sh
```
Windows (PowerShell):
```powershell
irm https://swarmshare.onebusiness.ai/install.ps1 | iex
```
The installers need no admin rights, verify the download's SHA-256, add SwarmShare to your
Applications folder, Start menu or app menu, and update it when run again. Builds are also on
the [download page](https://swarmshare.onebusiness.ai/#download).

## Use

Open SwarmShare, copy your Device ID and send it to a friend; add theirs under **Contacts**.
Then drop files on the **Send** page and tick who gets them. They see the file in their
**Inbox** and accept it; it downloads straight from your device.

SwarmShare downloads new versions by itself and asks you to restart; turn that off under
**Settings**. Only releases signed with the project's release key are installed, and copies
you build yourself are never replaced.

Give contacts your own names, and put them in groups to send to everyone at once. Names and
groups stay on your device.

From a terminal:
```sh
swarmshare id                          # your Device ID
swarmshare contacts add K7Q2-9XMA-3FDP # both sides add each other
swarmshare send report.pdf --to K7Q2-9XMA-3FDP
swarmshare contacts rename K7Q2-9XMA-3FDP "Ann" # your own name for a contact
swarmshare groups create Family K7Q2-9XMA-3FDP # then: send report.pdf --group Family
swarmshare --help
```

## How it works

```
crates/app     the swarmshare program: egui desktop app + CLI, transfer engine
crates/proto   wire types shared by app and server
crates/server  the coordinator: device registry, contacts, offers, tracker, relay access
deploy/        Docker Compose files for running your own coordinator and relay
```

The coordinator only introduces devices: it stores Device IDs, names and contact lists,
and passes on "X wants to send you Y" offers. File data never goes through it. Requests to
it are signed with each device's key; there are no passwords.

## Self-hosting

Run your own coordinator and relay with Docker; see [deploy/README.md](deploy/README.md).
Point devices at it with `SWARMSHARE_COORDINATOR=https://your-server`.

## Building

Needs a recent stable Rust (edition 2024).
```sh
cargo build --release -p swarmshare        # the app
cargo test --workspace
cargo run -p swarmshare-server             # a local coordinator on :8080
```
Release packages for every platform: `scripts/build-release.sh`.

## Status

Early but working: the desktop app, contacts, offers inbox and resumable
transfers work on macOS and Linux; the Windows build is new and still being tested. Folders
can be sent too. Swarm downloads are next. Builds are not yet code-signed by Apple or Microsoft; the installers avoid the
"unverified app" prompts. Contributions and bug reports are welcome.

## License

[MIT](LICENSE)
