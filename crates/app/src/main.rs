//! SwarmShare: peer-to-peer file sharing between mutual contacts.
//!
//! `swarmshare` on its own opens the desktop app; subcommands are the command-line tool.

// A GUI program on Windows: no console window when started from Explorer or the Start
// menu. Command-line use re-attaches to the calling terminal (see `attach_console`).
#![cfg_attr(windows, windows_subsystem = "windows")]

mod awake;
mod background;
mod book;
mod chat;
mod coordinator;
mod engine;
mod fileio;
mod get;
mod gui;
mod net;
mod screen;
mod seeds;
mod send;
mod snapshot;
mod sync;
mod update;

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use book::Book;
use clap::{Parser, Subcommand};
use coordinator::{Coordinator, Gate, Registration};
use iroh::{RelayUrl, SecretKey, protocol::Router};
use swarmshare_proto::{
    ALPN, Ticket,
    api::{
        Contact, ContactState, DEFAULT_COORDINATOR, SendOfferRequest, normalize_device_id,
        validate_device_name,
    },
};
use tracing::warn;
use tracing_subscriber::EnvFilter;

/// How often running transfers re-check the contact list.
const CONTACT_REFRESH: Duration = Duration::from_secs(30);
/// How often a sender re-announces its shares to the tracker.
const ANNOUNCE_EVERY: Duration = Duration::from_secs(10 * 60);

#[derive(Parser)]
#[command(
    name = "swarmshare",
    version,
    about = "Send files directly between devices that added each other"
)]
struct Cli {
    /// Where the device key and state are stored.
    #[arg(long, env = "SWARMSHARE_DATA_DIR", global = true)]
    data_dir: Option<PathBuf>,

    /// Coordinator (device registry) URL. Used when this device is first set up.
    #[arg(long, env = "SWARMSHARE_COORDINATOR", global = true, default_value = DEFAULT_COORDINATOR)]
    coordinator: String,

    /// Registration token, for coordinators that require one.
    #[arg(
        long,
        env = "SWARMSHARE_REGISTRATION_TOKEN",
        global = true,
        hide = true
    )]
    registration_token: Option<String>,

    /// Relay server to use. Defaults to the one advertised by your coordinator.
    #[arg(long, env = "SWARMSHARE_RELAY", global = true)]
    relay: Option<RelayUrl>,

    /// Development only: skip the coordinator and accept/connect to any device.
    #[arg(long, global = true, hide = true)]
    open: bool,

    /// Start the desktop app without its window (used when starting at login).
    #[arg(long, hide = true)]
    background: bool,

    /// With no command, shows this device's Device ID.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Show this device's Device ID (share it with people you want to exchange files with).
    Id,
    /// Change the name your contacts see for this device.
    Rename {
        /// New name, e.g. "Alex's laptop".
        name: String,
    },
    /// List, add or remove contacts.
    Contacts {
        #[command(subcommand)]
        action: Option<ContactsCmd>,
    },
    /// List, create or change groups of contacts. Only this device knows about them.
    Groups {
        #[command(subcommand)]
        action: Option<GroupsCmd>,
    },
    /// Folders kept the same on several devices: list, share, join, leave, and `run` to
    /// keep them in step (the desktop app does that while it's open).
    Folders {
        #[command(subcommand)]
        action: Option<FoldersCmd>,
    },
    /// Update SwarmShare to the newest version.
    Update {
        /// Only download it; it installs the next time the app opens.
        #[arg(long)]
        download_only: bool,
    },
    /// Share a file or folder with contacts. Runs until Ctrl-C.
    Send {
        path: PathBuf,
        /// Device ID of a contact to offer the file to (repeat for several). Without it,
        /// a ticket is printed for you to pass on.
        #[arg(long = "to", value_name = "DEVICE-ID")]
        to: Vec<String>,
        /// Offer the file to everyone in a group (repeat for several).
        #[arg(long = "group", value_name = "NAME")]
        group: Vec<String>,
    },
    /// Download a file or folder from a ticket. Resumes automatically if interrupted.
    Get {
        ticket: String,
        /// Directory to save into.
        #[arg(short, long, default_value = ".")]
        out: PathBuf,
        /// Chunks fetched in parallel.
        #[arg(long, default_value_t = 8)]
        parallel: usize,
    },
}

#[derive(Subcommand, Clone)]
enum ContactsCmd {
    /// Show contacts and pending requests.
    List,
    /// Add a device by its Device ID. You're connected once they add you too.
    Add {
        device_id: String,
        /// Your own name for them. Only this device sees it.
        #[arg(long)]
        name: Option<String>,
    },
    /// Set your own name for a contact. Leave the name out to clear it.
    Rename {
        device_id: String,
        name: Option<String>,
    },
    /// Remove a contact, or decline an incoming request.
    Remove { device_id: String },
}

#[derive(Subcommand, Clone)]
enum FoldersCmd {
    /// Show shared folders and invitations.
    List,
    /// Share a folder with contacts. Whatever anyone adds, changes or deletes in it reaches
    /// everyone.
    Share {
        dir: PathBuf,
        /// A contact who may change the folder (repeat for several).
        #[arg(long = "with", value_name = "DEVICE-ID")]
        with: Vec<String>,
        /// A contact who only receives: their changes aren't passed on.
        #[arg(long = "receive-only", value_name = "DEVICE-ID")]
        receive_only: Vec<String>,
    },
    /// Join a folder you were invited to, keeping it in DIR.
    Accept { folder: String, dir: PathBuf },
    /// Turn down an invitation.
    Decline { folder: String },
    /// Stop keeping a folder in step (the owner stops sharing it). Its files stay.
    Leave { folder: String },
    /// Keep the shared folders in step with the other members until Ctrl-C.
    Run,
}

#[derive(Subcommand, Clone)]
enum GroupsCmd {
    /// Show groups and who is in them.
    List,
    /// Create a group.
    Create {
        name: String,
        /// Device IDs of contacts to put in it.
        members: Vec<String>,
    },
    /// Add contacts to a group.
    Add {
        name: String,
        #[arg(required = true)]
        members: Vec<String>,
    },
    /// Take contacts out of a group.
    Remove {
        name: String,
        #[arg(required = true)]
        members: Vec<String>,
    },
    /// Rename a group.
    Rename { name: String, new_name: String },
    /// Delete a group. The contacts in it stay.
    Delete { name: String },
}

fn main() -> Result<()> {
    update::init();
    // No arguments, or only the one the login item adds.
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let wants_gui = (args.is_empty() || args == [background::BACKGROUND_ARG]) && gui::available();
    if !wants_gui {
        attach_console();
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("warn,swarmshare=info")),
        )
        .with_writer(std::io::stderr)
        .init();
    coordinator::init_tls();

    let cli = Cli::parse();
    let rt = tokio::runtime::Runtime::new()?;
    if wants_gui {
        let data_dir = data_dir(&cli)?;
        std::fs::create_dir_all(&data_dir)?;
        // One window per device: two would share the same identity and state.
        let lock = std::fs::File::create(data_dir.join("app.lock"))?;
        if lock.try_lock().is_err() {
            // Opened again (perhaps while in the background): bring up the window that's there.
            if !background::show_running(&data_dir) && !cli.background {
                show_error("SwarmShare is already open.");
            }
            return Ok(());
        }
        update::cleanup();
        // Downloaded while the app was last open.
        if update::has_pending(&data_dir) {
            match update::apply(&data_dir) {
                Ok(_) => {
                    drop(lock); // the new one needs it
                    return update::relaunch(cli.background);
                }
                // The app shows this in Settings; meanwhile the current version runs.
                Err(e) => warn!("{e:#}"),
            }
        }
        let key = net::load_or_create_key(&data_dir)?;
        let cfg = engine::Config {
            data_dir: data_dir.clone(),
            coordinator: cli.coordinator.clone(),
            registration_token: cli.registration_token.clone(),
            relay: cli.relay.clone(),
        };
        // The window must own the main thread (macOS requires it); the engine runs on
        // the runtime's worker threads.
        match gui::run(rt.handle().clone(), cfg, key, cli.background) {
            Ok(None) => return Ok(()),
            Ok(Some(hidden)) => {
                if let Err(e) = update::apply(&data_dir) {
                    show_error(&format!("{e:#}"));
                }
                // Even if that failed: they asked for a restart, so come back.
                drop(lock);
                return update::relaunch(hidden);
            }
            Err(e) => {
                attach_console();
                show_error(&format!(
                    "{e:#}\n\nThe command line still works: run `swarmshare --help` in a terminal."
                ));
                eprintln!("Showing your Device ID instead:\n");
            }
        }
    }
    rt.block_on(run_cli(cli))
}

fn data_dir(cli: &Cli) -> Result<PathBuf> {
    match cli.data_dir.clone() {
        Some(d) => Ok(d),
        None => Ok(dirs::data_dir()
            .context("no data directory on this OS; pass --data-dir")?
            .join("swarmshare")),
    }
}

/// On Windows, a GUI-subsystem program has no console. Attach to the terminal that
/// started us so command-line output shows up there.
#[cfg(windows)]
fn attach_console() {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    // SAFETY: plain Win32 call; failure (no parent console) is harmless.
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_console() {}

/// Reports a problem when the window can't be used. On Windows, a program started from
/// the Start menu has no console, so this shows a dialog instead.
fn show_error(text: &str) {
    eprintln!("{text}");
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONWARNING, MB_OK, MessageBoxW};
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (text, title) = (wide(text), wide("SwarmShare"));
        // SAFETY: both buffers are NUL-terminated UTF-16 and outlive the call.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONWARNING,
            );
        }
    }
}

async fn run_cli(cli: Cli) -> Result<()> {
    let data_dir = data_dir(&cli)?;
    let key = net::load_or_create_key(&data_dir)?;

    match cli.command {
        None | Some(Command::Id) => {
            let reg = ensure_registered(&cli, &data_dir, &key).await?;
            println!("Device ID:  {}", reg.device_id);
            println!("Name:       {}", reg.name);
            if cli.command.is_some() {
                println!("Endpoint:   {}", key.public());
                let coord = Coordinator::new(&reg.coordinator, key.clone())?;
                match coord.me().await {
                    Ok(_) => println!("Status:     registered with {}", coord.url()),
                    Err(e) => {
                        println!("Status:     could not confirm with {} ({e:#})", coord.url())
                    }
                }
            } else {
                println!();
                println!("Share your Device ID with people you want to exchange files with.");
                println!(
                    "  swarmshare contacts add <THEIR-DEVICE-ID>   connect (they add you too)"
                );
                println!(
                    "  swarmshare send <file>                      share a file with contacts"
                );
                println!("  swarmshare get <ticket>                     download a shared file");
                println!("  swarmshare --help                           all commands");
            }
        }
        Some(Command::Rename { ref name }) => {
            validate_device_name(name)?;
            let mut reg = ensure_registered(&cli, &data_dir, &key).await?;
            let coord = Coordinator::new(&reg.coordinator, key.clone())?;
            let device = coord
                .register(name.trim(), cli.registration_token.clone())
                .await?;
            reg.name = device.name;
            reg.save(&data_dir)?;
            println!("Renamed this device to \"{}\".", reg.name);
        }
        Some(Command::Contacts { ref action }) => {
            let (coord, _) = registered_client(&cli, &data_dir, &key).await?;
            match action.clone().unwrap_or(ContactsCmd::List) {
                ContactsCmd::List => {
                    let contacts = coordinator::fetch_contacts(&coord, &data_dir).await?;
                    print_contacts(&contacts, &Book::load(&data_dir)?);
                }
                ContactsCmd::Add { device_id, name } => {
                    let c = coord.add_contact(&device_id).await?;
                    let book = match name {
                        Some(name) => Book::update(&data_dir, |b| b.set_name(&c.device_id, &name))?,
                        None => Book::load(&data_dir)?,
                    };
                    match c.state {
                        ContactState::Mutual => println!(
                            "{} ({}) is now a contact. You can send files to each other.",
                            book.label(&c),
                            c.device_id
                        ),
                        _ => println!(
                            "Request sent to {}. You'll be connected once they add your Device ID too.",
                            c.device_id
                        ),
                    }
                }
                ContactsCmd::Rename { device_id, name } => {
                    let contacts = coordinator::fetch_contacts(&coord, &data_dir)
                        .await?
                        .contacts;
                    let id = known_contact(&contacts, &device_id)?;
                    let book = Book::update(&data_dir, |b| {
                        b.set_name(&id, name.as_deref().unwrap_or_default())
                    })?;
                    println!(
                        "{id} is now shown as \"{}\".",
                        book.label_for(&contacts, &id)
                    );
                }
                ContactsCmd::Remove { device_id } => {
                    coord.remove_contact(&device_id).await?;
                    let id = normalize_device_id(&device_id).unwrap_or(device_id);
                    Book::update(&data_dir, |b| {
                        b.forget(&id);
                        Ok(())
                    })?;
                    println!("Removed. Neither device can send to the other any more.");
                }
            }
        }
        Some(Command::Update { download_only }) => {
            let base = Registration::load(&data_dir)?
                .map_or_else(|| cli.coordinator.clone(), |r| r.coordinator);
            match update::fetch(&base, &data_dir, true).await? {
                None => println!("SwarmShare {} is the latest version.", update::VERSION),
                Some(version) if download_only => println!(
                    "Version {version} is downloaded. It installs the next time the app opens."
                ),
                Some(_) => {
                    let version = update::apply(&data_dir)?;
                    println!("Updated to {version}. If the app is open, restart it.");
                }
            }
        }
        Some(Command::Groups { ref action }) => {
            let (coord, _) = registered_client(&cli, &data_dir, &key).await?;
            let contacts = coordinator::fetch_contacts(&coord, &data_dir)
                .await?
                .contacts;
            groups(
                action.clone().unwrap_or(GroupsCmd::List),
                &data_dir,
                &contacts,
            )?;
        }
        Some(Command::Folders { ref action }) => {
            folders_cmd(
                &cli,
                action.clone().unwrap_or(FoldersCmd::List),
                &data_dir,
                key,
            )
            .await?;
        }
        Some(Command::Send {
            ref path,
            ref to,
            ref group,
        }) => {
            if cli.open && !(to.is_empty() && group.is_empty()) {
                bail!(
                    "--to and --group need the coordinator, so they can't be combined with --open"
                );
            }
            let book = Book::load(&data_dir)?;
            // A set, so that someone in two groups gets one offer.
            let mut recipients = BTreeSet::new();
            for id in to {
                recipients.insert(normalize_device_id(id).unwrap_or_else(|| id.clone()));
            }
            for name in group {
                let members = &book.expect_group(name)?.members;
                if members.is_empty() {
                    bail!("the group \"{name}\" is empty");
                }
                recipients.extend(members.iter().cloned());
            }
            let to: Vec<String> = recipients.into_iter().collect();
            let (gate, coord, relay) = transfer_setup(&cli, &data_dir, &key).await?;
            eprintln!("hashing {} ...", path.display());
            let provider = send::Provider::new(gate.clone());
            let share = provider.add(path).await?;
            let endpoint = net::bind(key, relay).await?;
            let router = Router::builder(endpoint.clone())
                .accept(ALPN, provider.clone())
                .spawn();
            net::wait_online(&endpoint, Duration::from_secs(10)).await;
            let ticket = Ticket {
                provider: endpoint.addr(),
                share: share.id,
            };
            let mut background = Vec::new();
            if let Some(coord) = coord {
                if !to.is_empty() {
                    let res = coord
                        .send_offer(&SendOfferRequest {
                            to: to.clone(),
                            ticket: ticket.to_string(),
                            name: share.manifest.name.clone(),
                            size: share.manifest.size,
                            files: share.files,
                        })
                        .await?;
                    for id in &res.delivered {
                        eprintln!("offered to {id}: it shows up in their SwarmShare inbox");
                    }
                    for id in &res.not_delivered {
                        eprintln!("not offered to {id}: you aren't mutual contacts");
                    }
                }
                background.push(gate.spawn_refresh(
                    coord.clone(),
                    data_dir.clone(),
                    CONTACT_REFRESH,
                ));
                let share_id = share.id;
                background.push(tokio::spawn(async move {
                    loop {
                        if let Err(e) = coord.announce(share_id, true).await {
                            warn!("announcing to tracker failed: {e:#}");
                        }
                        tokio::time::sleep(ANNOUNCE_EVERY).await;
                    }
                }));
            }
            let m = &share.manifest;
            eprintln!(
                "sharing {} ({}{}) with your contacts\nor run on the other device:\n",
                m.name,
                share
                    .files
                    .map(|n| format!("folder, {}, ", get::files(n)))
                    .unwrap_or_default(),
                get::human(m.size as f64),
            );
            if share.skipped > 0 {
                eprintln!("(links aren't sent: {} left out)\n", share.skipped);
            }
            println!("swarmshare get {ticket}");
            eprintln!("\npress Ctrl-C to stop sharing");
            tokio::signal::ctrl_c().await?;
            background.iter().for_each(|t| t.abort());
            router.shutdown().await.context("shutting down")?;
        }
        Some(Command::Get {
            ref ticket,
            ref out,
            parallel,
        }) => {
            let ticket: Ticket = ticket.parse()?;
            let (gate, coord, relay) = transfer_setup(&cli, &data_dir, &key).await?;
            let endpoint = net::bind(key, relay).await?;
            // Contacts fetching the same thing can get the parts already here.
            let provider = send::Provider::new(gate.clone());
            let router = Router::builder(endpoint.clone())
                .accept(ALPN, provider.clone())
                .spawn();
            net::wait_online(&endpoint, Duration::from_secs(5)).await;
            let opts = get::Options {
                out_dir: out.clone(),
                parallel,
                max_attempts: None,
                quiet: false,
                gate,
                progress: None,
                unique_name: false,
                tracker: coord.map(|c| get::Tracker::Coordinator(Box::new(c))),
                provider: Some(provider),
                seed_dir: None,
            };
            let result = get::download(&endpoint, &ticket, &opts).await;
            router.shutdown().await.ok();
            let path = result?;
            eprintln!("saved {}", path.display());
        }
    }
    Ok(())
}

/// This device's registration; the first run registers automatically.
async fn ensure_registered(cli: &Cli, data_dir: &Path, key: &SecretKey) -> Result<Registration> {
    coordinator::ensure_registered(
        &cli.coordinator,
        cli.registration_token.clone(),
        data_dir,
        key,
        true,
    )
    .await
}

/// A coordinator client for this device, registering it first if needed.
async fn registered_client(
    cli: &Cli,
    data_dir: &Path,
    key: &SecretKey,
) -> Result<(Coordinator, Registration)> {
    let reg = ensure_registered(cli, data_dir, key).await?;
    Ok((Coordinator::new(&reg.coordinator, key.clone())?, reg))
}

/// Works out who this device may talk to and which relay to use.
async fn transfer_setup(
    cli: &Cli,
    data_dir: &Path,
    key: &SecretKey,
) -> Result<(Gate, Option<Coordinator>, Option<RelayUrl>)> {
    if cli.open {
        eprintln!("warning: --open: contacts are not enforced");
        return Ok((Gate::Open, None, cli.relay.clone()));
    }
    let (coord, reg) = registered_client(cli, data_dir, key).await?;
    let contacts = coordinator::fetch_contacts(&coord, data_dir).await?;
    let gate = Gate::contacts(contacts.mutual_endpoints());
    let relay = match &cli.relay {
        Some(r) => Some(r.clone()),
        None => reg
            .relay_url
            .as_deref()
            .map(|u| {
                u.parse()
                    .with_context(|| format!("coordinator advertised an invalid relay URL {u:?}"))
            })
            .transpose()?,
    };
    Ok((gate, Some(coord), relay))
}

use std::sync::Arc;

fn open_folders(data_dir: &Path, key: &SecretKey, gate: Gate) -> sync::Folders {
    sync::Folders::new(
        key.clone(),
        data_dir.to_owned(),
        gate,
        Arc::new(|| {}),
        |text, _| eprintln!("{text}"),
    )
}

async fn folders_cmd(cli: &Cli, action: FoldersCmd, data_dir: &Path, key: SecretKey) -> Result<()> {
    // Changing folders while the app (or `folders run`) is keeping them in step would race it.
    let lock = std::fs::File::create(data_dir.join("app.lock"))?;
    let locked = lock.try_lock().is_ok();
    if !locked && !matches!(action, FoldersCmd::List) {
        bail!("SwarmShare is open on this device: use its Folders page, or close it first");
    }
    match action {
        FoldersCmd::List => {
            let folders = open_folders(data_dir, &key, Gate::contacts([]));
            let (list, invites) = folders.view();
            if list.is_empty() && invites.is_empty() {
                println!(
                    "No shared folders. Share one with: swarmshare folders share <DIR> --with <DEVICE-ID>"
                );
            }
            for f in list {
                let id = f.id.to_string();
                let state = if f.removed {
                    "removed from it".to_owned()
                } else if let Some(e) = f.error {
                    e
                } else if f.waiting > 0 {
                    format!("{} waiting", get::files(f.waiting as u32))
                } else {
                    format!(
                        "{}, {}",
                        get::files(f.files as u32),
                        get::human(f.bytes as f64)
                    )
                };
                let role = if f.mine {
                    "owner"
                } else if f.can_edit {
                    "can edit"
                } else {
                    "receives only"
                };
                println!(
                    "{}  {}  ({role}, {} members)  {}",
                    &id[..8],
                    f.name,
                    f.members.len(),
                    f.root.display()
                );
                println!("          {state}");
            }
            for i in invites {
                let id = i.folder.to_string();
                println!(
                    "{}  {}  invitation ({})\n          accept: swarmshare folders accept {} <DIR>",
                    &id[..8],
                    i.name,
                    if i.can_edit {
                        "can edit"
                    } else {
                        "receives only"
                    },
                    &id[..8]
                );
            }
        }
        FoldersCmd::Share {
            dir,
            with,
            receive_only,
        } => {
            if with.is_empty() && receive_only.is_empty() {
                bail!("say who to share it with: --with <DEVICE-ID> or --receive-only <DEVICE-ID>");
            }
            let (coord, _) = registered_client(cli, data_dir, &key).await?;
            let contacts = coordinator::fetch_contacts(&coord, data_dir)
                .await?
                .contacts;
            let mut members = Vec::new();
            for (ids, can_edit) in [(&with, true), (&receive_only, false)] {
                for input in ids {
                    let id = known_contact(&contacts, input)?;
                    let endpoint = contacts
                        .iter()
                        .find(|c| c.device_id == id && c.state == ContactState::Mutual)
                        .and_then(|c| c.endpoint_id)
                        .with_context(|| format!("{id} hasn't added you back yet"))?;
                    members.push((endpoint, can_edit));
                }
            }
            let folders = open_folders(data_dir, &key, Gate::contacts([]));
            let id = folders.create(dir.clone(), members)?;
            println!(
                "Sharing {} (folder {}). It is kept in step while SwarmShare is open, or run:\n\n    swarmshare folders run",
                dir.display(),
                &id.to_string()[..8]
            );
        }
        FoldersCmd::Accept { folder, dir } => {
            let folders = open_folders(data_dir, &key, Gate::contacts([]));
            let id = folders.find(&folder)?;
            folders.accept(id, dir.clone())?;
            println!(
                "Joined. Files arrive in {} while SwarmShare is open, or with `swarmshare folders run`.",
                dir.display()
            );
        }
        FoldersCmd::Decline { folder } => {
            let folders = open_folders(data_dir, &key, Gate::contacts([]));
            folders.decline(folders.find(&folder)?);
        }
        FoldersCmd::Leave { folder } => {
            let folders = open_folders(data_dir, &key, Gate::contacts([]));
            folders.leave(folders.find(&folder)?)?;
            println!("Left. The files stay where they are.");
        }
        FoldersCmd::Run => {
            let (gate, coord, relay) = transfer_setup(cli, data_dir, &key).await?;
            let folders = open_folders(data_dir, &key, gate.clone());
            let endpoint = net::bind(key, relay.clone()).await?;
            let router = Router::builder(endpoint.clone())
                .accept(sync::ALPN, folders.clone())
                .spawn();
            folders.start(
                endpoint,
                Arc::new(move |peer| {
                    let to = iroh::EndpointAddr::new(peer);
                    match &relay {
                        Some(r) => to.with_relay_url(r.clone()),
                        None => to,
                    }
                }),
            );
            let refresh =
                coord.map(|c| gate.spawn_refresh(c, data_dir.to_owned(), CONTACT_REFRESH));
            eprintln!("keeping shared folders in step; press Ctrl-C to stop");
            tokio::signal::ctrl_c().await?;
            if let Some(r) = refresh {
                r.abort();
            }
            folders.save_all();
            router.shutdown().await.context("shutting down")?;
        }
    }
    drop(lock);
    Ok(())
}

/// The canonical Device ID of someone in the contact list.
fn known_contact(contacts: &[Contact], input: &str) -> Result<String> {
    let id = normalize_device_id(input).with_context(|| format!("{input:?} is not a Device ID"))?;
    if !contacts.iter().any(|c| c.device_id == id) {
        bail!("{id} is not one of your contacts");
    }
    Ok(id)
}

fn groups(action: GroupsCmd, data_dir: &Path, contacts: &[Contact]) -> Result<()> {
    let known = |members: &[String]| -> Result<BTreeSet<String>> {
        members.iter().map(|m| known_contact(contacts, m)).collect()
    };
    match action {
        GroupsCmd::List => {
            let book = Book::load(data_dir)?;
            if book.groups().is_empty() {
                println!(
                    "No groups yet. Create one with: swarmshare groups create <NAME> <DEVICE-ID>..."
                );
            }
            for g in book.groups() {
                println!("{}:", g.name);
                for id in &g.members {
                    println!("  {id}  {}", book.label_for(contacts, id));
                }
            }
        }
        GroupsCmd::Create { name, members } => {
            let members = known(&members)?;
            Book::update(data_dir, |b| b.save_group(None, &name, members))?;
            println!("Created \"{}\".", name.trim());
        }
        GroupsCmd::Add { name, members } => {
            let members = known(&members)?;
            change_members(data_dir, &name, |m| m.extend(members))?;
        }
        GroupsCmd::Remove { name, members } => change_members(data_dir, &name, |m| {
            for id in members {
                m.remove(&normalize_device_id(&id).unwrap_or(id));
            }
        })?,
        GroupsCmd::Rename { name, new_name } => {
            Book::update(data_dir, |b| {
                let members = b.expect_group(&name)?.members.clone();
                b.save_group(Some(&name), &new_name, members)
            })?;
            println!("Renamed to \"{}\".", new_name.trim());
        }
        GroupsCmd::Delete { name } => {
            Book::update(data_dir, |b| b.delete_group(&name))?;
            println!("Deleted the group. Its contacts are still your contacts.");
        }
    }
    Ok(())
}

fn change_members(
    data_dir: &Path,
    group: &str,
    change: impl FnOnce(&mut BTreeSet<String>),
) -> Result<()> {
    let book = Book::update(data_dir, |b| {
        let mut g = b.expect_group(group)?.clone();
        change(&mut g.members);
        b.save_group(Some(group), &g.name, g.members)
    })?;
    let g = book.expect_group(group)?;
    let n = g.members.len();
    println!(
        "\"{}\" now has {n} contact{}.",
        g.name,
        if n == 1 { "" } else { "s" }
    );
    Ok(())
}

fn print_contacts(contacts: &swarmshare_proto::api::ContactsResponse, book: &Book) {
    if contacts.contacts.is_empty() {
        println!("No contacts yet. Add one with: swarmshare contacts add <DEVICE-ID>");
        return;
    }
    for (state, title) in [
        (ContactState::Mutual, "Contacts"),
        (
            ContactState::Incoming,
            "Wants to connect (add them back to accept)",
        ),
        (ContactState::Outgoing, "Waiting for them to add you back"),
    ] {
        let group: Vec<_> = contacts
            .contacts
            .iter()
            .filter(|c| c.state == state)
            .collect();
        if group.is_empty() {
            continue;
        }
        println!("{title}:");
        for c in group {
            let mut line = format!("  {}", c.device_id);
            match (book.name(&c.device_id), c.name.as_deref()) {
                (Some(mine), Some(own)) => line += &format!("  {mine} ({own})"),
                (Some(name), None) | (None, Some(name)) => line += &format!("  {name}"),
                (None, None) => {}
            }
            if let Some(since) = book::since(c) {
                line += &format!("  [{since}]");
            }
            println!("{line}");
        }
        println!();
    }
}

/// Devices for tests: on this computer only, without relay or discovery.
#[cfg(test)]
mod test_util {
    use iroh::{Endpoint, EndpointAddr, TransportAddr, endpoint::presets};

    /// Binds a local-only endpoint (no relay, no discovery) for tests.
    pub async fn local_endpoint() -> Endpoint {
        Endpoint::builder(presets::Minimal).bind().await.unwrap()
    }

    pub fn local_addr(ep: &Endpoint) -> EndpointAddr {
        let addrs = ep.bound_sockets().into_iter().map(|mut s| {
            if s.ip().is_unspecified() {
                s.set_ip(if s.is_ipv4() {
                    [127, 0, 0, 1].into()
                } else {
                    std::net::Ipv6Addr::LOCALHOST.into()
                });
            }
            TransportAddr::Ip(s)
        });
        EndpointAddr::from_parts(ep.id(), addrs)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    use crate::test_util::{local_addr, local_endpoint};

    fn write_random_file(path: &std::path::Path, len: usize) -> Vec<u8> {
        let mut x: u64 = 0x9E3779B97F4A7C15;
        let data: Vec<u8> = (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        std::fs::File::create(path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        data
    }

    async fn serve_gated(path: &std::path::Path, gate: Gate) -> (Router, Ticket) {
        let provider = send::Provider::new(gate);
        let share = provider.add(path).await.unwrap();
        let ep = local_endpoint().await;
        let ticket = Ticket {
            provider: local_addr(&ep),
            share: share.id,
        };
        (Router::builder(ep).accept(ALPN, provider).spawn(), ticket)
    }

    async fn serve(path: &std::path::Path) -> (Router, Ticket) {
        serve_gated(path, Gate::Open).await
    }

    fn opts(out: &std::path::Path) -> get::Options {
        get::Options {
            out_dir: out.to_owned(),
            parallel: 4,
            max_attempts: Some(3),
            quiet: true,
            gate: Gate::Open,
            progress: None,
            unique_name: false,
            tracker: None,
            provider: None,
            seed_dir: None,
        }
    }

    #[tokio::test]
    async fn mutual_contacts_can_transfer() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let path = src.path().join("ok.bin");
        let data = write_random_file(&path, 300_000);
        let client = local_endpoint().await;
        let (router, ticket) = serve_gated(&path, Gate::contacts([client.id()])).await;
        let o = get::Options {
            gate: Gate::contacts([ticket.provider.id]),
            progress: None,
            unique_name: false,
            ..opts(dst.path())
        };
        let saved = get::download(&client, &ticket, &o).await.unwrap();
        assert_eq!(std::fs::read(saved).unwrap(), data);
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn sender_rejects_non_contacts() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let path = src.path().join("secret.bin");
        write_random_file(&path, 1000);
        let stranger = iroh::SecretKey::generate().public();
        let (router, ticket) = serve_gated(&path, Gate::contacts([stranger])).await;
        let client = local_endpoint().await;
        let err = get::download(&client, &ticket, &opts(dst.path()))
            .await
            .unwrap_err();
        assert!(err.is::<get::Fatal>(), "{err:#}");
        assert!(format!("{err}").contains("hasn't added you"), "{err}");
        assert!(!dst.path().join("secret.bin").exists());
        assert!(
            !dst.path().join("secret.bin.part").exists(),
            "nothing written before authorization"
        );
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn receiver_refuses_tickets_from_non_contacts() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let path = src.path().join("x.bin");
        write_random_file(&path, 1000);
        let (router, ticket) = serve(&path).await;
        let client = local_endpoint().await;
        let o = get::Options {
            gate: Gate::contacts([]),
            progress: None,
            unique_name: false,
            ..opts(dst.path())
        };
        let err = get::download(&client, &ticket, &o).await.unwrap_err();
        assert!(err.is::<get::Fatal>(), "{err:#}");
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn transfers_file_end_to_end() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let path = src.path().join("payload.bin");
        let data = write_random_file(&path, 5 * 1024 * 1024 + 777);

        let (router, ticket) = serve(&path).await;
        let client = local_endpoint().await;
        let saved = get::download(&client, &ticket, &opts(dst.path()))
            .await
            .unwrap();

        assert_eq!(saved, dst.path().join("payload.bin"));
        assert_eq!(std::fs::read(&saved).unwrap(), data);
        assert!(!dst.path().join("payload.bin.part").exists());
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn resumes_from_partial_file_and_repairs_corruption() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let path = src.path().join("movie.mkv");
        let data = write_random_file(&path, 4 * 1024 * 1024 + 5);

        // Simulate an interrupted download: first 2.5 chunks present, one byte corrupted.
        let mut partial = data[..2 * 1024 * 1024 + 512 * 1024].to_vec();
        partial[100] ^= 0xFF;
        std::fs::write(dst.path().join("movie.mkv.part"), &partial).unwrap();

        let (router, ticket) = serve(&path).await;
        let client = local_endpoint().await;
        let saved = get::download(&client, &ticket, &opts(dst.path()))
            .await
            .unwrap();
        assert_eq!(std::fs::read(saved).unwrap(), data);
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn refuses_to_overwrite_existing_file() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let path = src.path().join("a.txt");
        write_random_file(&path, 10);
        std::fs::write(dst.path().join("a.txt"), b"keep me").unwrap();

        let (router, ticket) = serve(&path).await;
        let client = local_endpoint().await;
        let err = get::download(&client, &ticket, &opts(dst.path()))
            .await
            .unwrap_err();
        assert!(err.is::<get::Fatal>(), "{err:#}");
        assert_eq!(std::fs::read(dst.path().join("a.txt")).unwrap(), b"keep me");
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn transfers_empty_file() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let path = src.path().join("empty");
        write_random_file(&path, 0);
        let (router, ticket) = serve(&path).await;
        let client = local_endpoint().await;
        let saved = get::download(&client, &ticket, &opts(dst.path()))
            .await
            .unwrap();
        assert_eq!(std::fs::metadata(saved).unwrap().len(), 0);
        router.shutdown().await.unwrap();
    }

    /// Relative paths and contents of everything in a folder; folders have no contents.
    fn tree(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        let mut out = Vec::new();
        let mut todo = vec![root.to_owned()];
        while let Some(dir) = todo.pop() {
            for e in std::fs::read_dir(dir).unwrap() {
                let path = e.unwrap().path();
                let rel = path.strip_prefix(root).unwrap().to_owned();
                if path.is_dir() {
                    out.push((rel, None));
                    todo.push(path);
                } else {
                    out.push((rel, Some(std::fs::read(&path).unwrap())));
                }
            }
        }
        out.sort();
        out
    }

    fn sample_folder(root: &Path) {
        std::fs::create_dir_all(root.join("deep/er/still")).unwrap();
        std::fs::create_dir_all(root.join("empty")).unwrap();
        write_random_file(&root.join("big.bin"), 2 * 1024 * 1024 + 99);
        write_random_file(&root.join("deep/er/mid.bin"), 1024 * 1024);
        write_random_file(&root.join("deep/nothing"), 0);
        for i in 0..500 {
            let data = format!("small file {i}").repeat(i % 7);
            std::fs::write(root.join(format!("deep/er/still/{i}.txt")), data).unwrap();
        }
    }

    #[tokio::test]
    async fn transfers_folder_end_to_end() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let root = src.path().join("My project.v2");
        sample_folder(&root);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let run = root.join("run.sh");
            std::fs::write(&run, "#!/bin/sh").unwrap();
            std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let (router, ticket) = serve(&root).await;
        let client = local_endpoint().await;
        let saved = get::download(&client, &ticket, &opts(dst.path()))
            .await
            .unwrap();
        assert_eq!(saved, dst.path().join("My project.v2"));
        assert_eq!(tree(&saved), tree(&root));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &str| saved.join(p).metadata().unwrap().permissions().mode() & 0o111;
            assert_eq!(mode("run.sh"), 0o111);
            assert_eq!(mode("big.bin"), 0);
        }

        // An existing folder is never merged into.
        let err = get::download(&client, &ticket, &opts(dst.path()))
            .await
            .unwrap_err();
        assert!(err.is::<get::Fatal>(), "{err:#}");
        let again = get::Options {
            unique_name: true,
            ..opts(dst.path())
        };
        let second = get::download(&client, &ticket, &again).await.unwrap();
        assert_eq!(second, dst.path().join("My project.v2 (1)"));
        assert_eq!(tree(&second), tree(&root));
        assert_eq!(
            std::fs::read_dir(dst.path()).unwrap().count(),
            2,
            "no leftovers"
        );
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn resumes_a_partial_folder() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let root = src.path().join("Photos");
        sample_folder(&root);
        let (router, ticket) = serve(&root).await;
        let client = local_endpoint().await;
        let saved = get::download(&client, &ticket, &opts(dst.path()))
            .await
            .unwrap();

        // Turn the finished download back into a damaged, partial one.
        let part = format!("Photos.{}.part", &ticket.share.to_string()[..8]);
        let part = dst.path().join(part);
        std::fs::rename(&saved, &part).unwrap();
        std::fs::remove_file(part.join("big.bin")).unwrap();
        std::fs::remove_dir(part.join("empty")).unwrap();
        std::fs::write(part.join("deep/er/still/6.txt"), "wrong").unwrap();

        let (tx, rx) = tokio::sync::watch::channel(get::Progress::default());
        let o = get::Options {
            progress: Some(tx),
            ..opts(dst.path())
        };
        let saved = get::download(&client, &ticket, &o).await.unwrap();
        assert_eq!(tree(&saved), tree(&root));
        assert_eq!(rx.borrow().done, rx.borrow().total);
        assert!(!part.exists());
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn transfers_a_folder_without_data() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let root = src.path().join("Empty");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("zero"), b"").unwrap();
        let (router, ticket) = serve(&root).await;
        let client = local_endpoint().await;
        let saved = get::download(&client, &ticket, &opts(dst.path()))
            .await
            .unwrap();
        assert_eq!(tree(&saved), tree(&root));
        router.shutdown().await.unwrap();
    }

    // ---------- swarm ----------

    /// A device serving `path` (already hashed elsewhere: hashed again here, the same).
    async fn serve_also(path: &std::path::Path) -> (Router, send::Provider, iroh::EndpointAddr) {
        let provider = send::Provider::new(Gate::Open);
        provider.add(path).await.unwrap();
        let ep = local_endpoint().await;
        let addr = local_addr(&ep);
        let router = Router::builder(ep).accept(ALPN, provider.clone()).spawn();
        (router, provider, addr)
    }

    fn served(p: &send::Provider) -> u64 {
        p.shares().iter().map(|s| s.served_bytes()).sum()
    }

    #[tokio::test]
    async fn downloads_from_several_devices_at_once() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let path = src.path().join("big.bin");
        let data = write_random_file(&path, 12 * 1024 * 1024 + 5);
        let (a, pa, a_addr) = serve_also(&path).await;
        let (b, pb, b_addr) = serve_also(&path).await;
        let ticket = Ticket {
            provider: a_addr,
            share: pa.shares()[0].id,
        };
        let client = local_endpoint().await;
        let (tx, rx) = tokio::sync::watch::channel(get::Progress::default());
        let o = get::Options {
            parallel: 2,
            tracker: Some(get::Tracker::Fixed(vec![b_addr])),
            progress: Some(tx),
            ..opts(dst.path())
        };
        let saved = get::download(&client, &ticket, &o).await.unwrap();
        assert_eq!(std::fs::read(saved).unwrap(), data);
        let (from_a, from_b) = (served(&pa), served(&pb));
        assert_eq!(from_a + from_b, data.len() as u64);
        assert!(from_a > 0 && from_b > 0, "a {from_a}, b {from_b}");
        assert_eq!(rx.borrow().sources, 0, "connections are closed at the end");
        for r in [a, b] {
            r.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn another_contact_stands_in_for_a_sender_who_is_gone() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let path = src.path().join("f.bin");
        let data = write_random_file(&path, 3 * 1024 * 1024);
        let (gone, pg, gone_addr) = serve_also(&path).await;
        gone.shutdown().await.unwrap();
        let (b, _pb, b_addr) = serve_also(&path).await;
        let ticket = Ticket {
            provider: gone_addr,
            share: pg.shares()[0].id,
        };
        let client = local_endpoint().await;
        let o = get::Options {
            max_attempts: Some(1),
            tracker: Some(get::Tracker::Fixed(vec![b_addr])),
            ..opts(dst.path())
        };
        let saved = get::download(&client, &ticket, &o).await.unwrap();
        assert_eq!(std::fs::read(saved).unwrap(), data);
        b.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn devices_with_part_of_it_serve_only_that_part() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let path = src.path().join("f.bin");
        let data = write_random_file(&path, 8 * 1024 * 1024);
        let (a, pa, a_addr) = serve_also(&path).await;
        let share = pa.shares()[0].clone();
        // B holds the even chunks only (its "download" is half done).
        let pb = send::Provider::new(Gate::Open);
        let chunks = share.manifest.data_chunks().len();
        let done: Vec<bool> = (0..chunks).map(|i| i % 2 == 0).collect();
        let store = fileio::open_received(&path, &share.manifest, None).unwrap();
        pb.add_store(
            share.manifest.clone(),
            Arc::new(store),
            None,
            None,
            Some(Arc::new(send::Have::new(&done))),
        );
        let ep = local_endpoint().await;
        let b_addr = local_addr(&ep);
        let b = Router::builder(ep).accept(ALPN, pb.clone()).spawn();

        let client = local_endpoint().await;
        let o = get::Options {
            parallel: 1,
            tracker: Some(get::Tracker::Fixed(vec![b_addr])),
            ..opts(dst.path())
        };
        let ticket = Ticket {
            provider: a_addr,
            share: share.id,
        };
        let saved = get::download(&client, &ticket, &o).await.unwrap();
        assert_eq!(std::fs::read(saved).unwrap(), data);
        let from_b = served(&pb);
        assert!(from_b > 0, "B was asked for nothing");
        assert!(from_b <= 4 * 1024 * 1024, "B served chunks it doesn't have");
        assert_eq!(served(&pa) + from_b, data.len() as u64);
        for r in [a, b] {
            r.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn received_files_are_offered_on_and_after_a_restart() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let path = src.path().join("f.bin");
        write_random_file(&path, 2 * 1024 * 1024 + 7);
        let (a, ticket) = serve(&path).await;
        let mine = send::Provider::new(Gate::Open);
        let client = local_endpoint().await;
        let o = get::Options {
            provider: Some(mine.clone()),
            seed_dir: Some(data_dir.path().to_owned()),
            ..opts(dst.path())
        };
        let saved = get::download(&client, &ticket, &o).await.unwrap();
        let offered = mine.get(&ticket.share).expect("offered once received");
        assert!(offered.is_complete());
        a.shutdown().await.unwrap();

        // A third device gets it from the one that received it.
        let ep = client;
        let c_addr = local_addr(&ep);
        let c = Router::builder(ep).accept(ALPN, mine.clone()).spawn();
        let other = tempfile::tempdir().unwrap();
        let third = local_endpoint().await;
        let again = get::download(
            &third,
            &Ticket {
                provider: c_addr,
                share: ticket.share,
            },
            &opts(other.path()),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(again).unwrap(),
            std::fs::read(&saved).unwrap()
        );
        c.shutdown().await.unwrap();

        // After a restart: offered again from the saved record, without hashing.
        let restarted = send::Provider::new(Gate::Open);
        assert_eq!(
            seeds::serve_all(data_dir.path(), &restarted),
            vec![ticket.share]
        );
        // Gone from disk: forgotten.
        std::fs::remove_file(&saved).unwrap();
        let after = send::Provider::new(Gate::Open);
        assert!(seeds::serve_all(data_dir.path(), &after).is_empty());
        assert!(seeds::serve_all(data_dir.path(), &after).is_empty());
    }
}
