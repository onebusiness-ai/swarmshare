//! The desktop app: an egui window over the [`engine`](crate::engine).
//!
//! Styled after the landing page: dark surfaces, cyan/violet accents, rounded cards.

mod chats;
mod folders;
mod notify;
mod screen;
mod snap;
mod tray;

use std::{
    collections::{BTreeSet, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Frame, Layout, Margin, RichText, Sense,
    Stroke, TextStyle, Ui, vec2,
};
use iroh::{PublicKey, SecretKey};
use swarmshare_proto::{
    api::{Contact, ContactState, MAX_DEVICE_NAME, Offer},
    chat::ConversationId,
};

use self::tray::Wake;
use crate::{
    book, chat,
    engine::{self, Command, Handle, Snapshot, Status, TransferState},
    get::{self, Phase},
    update,
};

/// The window's colours. Dark comes from crates/server/web/index.html; light is its daytime
/// counterpart, with darker accents so they read on white.
mod pal {
    use std::sync::atomic::{AtomicBool, Ordering};

    use eframe::egui::Color32;

    static LIGHT: AtomicBool = AtomicBool::new(false);

    pub fn set_light(light: bool) {
        LIGHT.store(light, Ordering::Relaxed);
    }

    pub fn is_light() -> bool {
        LIGHT.load(Ordering::Relaxed)
    }

    const fn rgb(c: u32) -> Color32 {
        Color32::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8)
    }

    macro_rules! colours {
        ($($name:ident: $dark:literal, $light:literal;)*) => {
            $(
                pub fn $name() -> Color32 {
                    if is_light() { rgb($light) } else { rgb($dark) }
                }
            )*
        };
    }

    colours! {
        bg: 0x0b0d12, 0xf4f6fa;
        bg2: 0x0f1219, 0xffffff;
        surface: 0x141822, 0xffffff;
        surface_hi: 0x1b212f, 0xebeef4;
        line: 0x232838, 0xd9dee8;
        text: 0xe9edf5, 0x151a24;
        muted: 0x9aa4b6, 0x4d576a;
        faint: 0x6b7486, 0x7a8396;
        cyan: 0x22d3ee, 0x0891b2;
        violet: 0xa78bfa, 0x7c3aed;
        ok: 0x34d399, 0x059669;
        warn: 0xfbbf24, 0xb45309;
        err: 0xf87171, 0xdc2626;
        on_accent: 0x071018, 0xffffff;
        hovered: 0x242b3d, 0xe1e6ef;
        active: 0x2b3348, 0xd3dae6;
        // My chat bubbles.
        mine: 0x123a45, 0xd5f1f7;
    }

    /// A light wash over surfaces: hover highlights and quotes.
    pub fn wash(alpha: u8) -> Color32 {
        if is_light() {
            Color32::from_black_alpha(alpha / 2 + 4)
        } else {
            Color32::from_white_alpha(alpha)
        }
    }

    /// A darker inset, like a quoted message.
    pub fn inset() -> Color32 {
        if is_light() {
            Color32::from_black_alpha(14)
        } else {
            Color32::from_black_alpha(60)
        }
    }
}

/// Whether a window can be shown here (not over SSH or on a headless server).
pub fn available() -> bool {
    if std::env::var_os("SWARMSHARE_NO_GUI").is_some() {
        return false;
    }
    if cfg!(any(target_os = "linux", target_os = "freebsd")) {
        return std::env::var_os("DISPLAY").is_some()
            || std::env::var_os("WAYLAND_DISPLAY").is_some();
    }
    true
}

/// Opens the window and runs until it is closed.
/// Shows the window until it is closed. Returns whether to restart into an update.
/// Opens the window, or with `start_hidden` (at login) only the menu-bar / tray icon.
///
/// Returns whether to restart into an update: `Some(hidden)`, to come back as it was.
pub fn run(
    rt: tokio::runtime::Handle,
    cfg: engine::Config,
    key: SecretKey,
    start_hidden: bool,
) -> Result<Option<bool>> {
    // Contacts would see this device drop out while the window is in the background.
    let _awake = crate::awake::keep_awake();
    let restart = Arc::new(AtomicBool::new(false));
    let restart_flag = restart.clone();
    let restart_hidden = Arc::new(AtomicBool::new(false));
    let hidden_flag = restart_hidden.clone();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("SwarmShare")
            .with_app_id("swarmshare")
            .with_visible(!start_hidden)
            .with_inner_size([1000.0, 700.0])
            .with_min_inner_size([780.0, 540.0])
            .with_icon(egui::IconData {
                // docs/brand/swarmshare-app-icon.svg rendered to 256x256 RGBA. macOS
                // gets the version with the standard Dock margin.
                rgba: if cfg!(target_os = "macos") {
                    include_bytes!("../assets/icon-256-macos.rgba").to_vec()
                } else {
                    include_bytes!("../assets/icon-256.rgba").to_vec()
                },
                width: 256,
                height: 256,
            }),
        ..Default::default()
    };
    eframe::run_native(
        "SwarmShare",
        options,
        Box::new(move |cc| {
            apply_theme(&cc.egui_ctx);
            let data_dir = cfg.data_dir.clone();
            let ctx = cc.egui_ctx.clone();
            let engine = engine::start(&rt, cfg, key, Arc::new(move || ctx.request_repaint()));

            // The icon, and other launches of the app, ask the window to show or quit.
            let (wake_tx, wake_rx) = std::sync::mpsc::channel();
            let ctx = cc.egui_ctx.clone();
            let tray = tray::Tray::new(wake_tx.clone(), move || ctx.request_repaint());
            let ctx = cc.egui_ctx.clone();
            let notifier =
                notify::Notifier::new(&data_dir, wake_tx.clone(), move || ctx.request_repaint());
            let ctx = cc.egui_ctx.clone();
            if let Err(e) = crate::background::listen(&data_dir, move || {
                let _ = wake_tx.send(Wake::Show);
                ctx.request_repaint();
            }) {
                tracing::warn!("other launches can't reach this one: {e:#}");
            }
            // Without an icon there would be no way back to a hidden window.
            let hidden = start_hidden && tray.is_some();
            if start_hidden && !hidden {
                cc.egui_ctx
                    .send_viewport_cmd(egui::ViewportCommand::Visible(true));
            }
            if hidden {
                hide_window(&cc.egui_ctx);
            }
            let mut app = App::new(engine, restart_flag, tray, wake_rx, hidden);
            app.restart_hidden = hidden_flag;
            app.notifier = Some(notifier);
            app.known_offers = notify::load_announced(&data_dir);
            app.data_dir = Some(data_dir.clone());
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("could not open the SwarmShare window: {e}"))?;
    Ok(restart
        .load(Ordering::SeqCst)
        .then(|| restart_hidden.load(Ordering::SeqCst)))
}

/// Puts the window away; the app keeps running behind the menu-bar / tray icon.
fn hide_window(ctx: &egui::Context) {
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    // Wayland can't hide a window: it goes to the dock / task list instead.
    #[cfg(target_os = "linux")]
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
    dock_icon(false);
}

fn show_window(ctx: &egui::Context) {
    dock_icon(true);
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    ctx.request_repaint();
}

/// macOS: a Dock icon only while the window is open, like other menu-bar apps.
fn dock_icon(show: bool) {
    #[cfg(target_os = "macos")]
    {
        use objc2::MainThreadMarker;
        use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(if show {
            NSApplicationActivationPolicy::Regular
        } else {
            NSApplicationActivationPolicy::Accessory
        });
        if show {
            #[allow(deprecated)] // `activate` needs macOS 14
            app.activateIgnoringOtherApps(true);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = show;
}

/// What a notification about new Inbox files says.
fn offers_notification(snap: &Snapshot, new: &[&Offer]) -> (String, String) {
    if let [o] = new {
        let what = if o.files.is_some() { "folder" } else { "file" };
        let size = match o.files {
            Some(n) => format!("{}, {}", get::files(n), human(o.size)),
            None => human(o.size),
        };
        return (
            format!("New {what} from {}", snap.offer_sender(o)),
            format!("{} · {size}. Click to open your Inbox.", o.name),
        );
    }
    let mut from: Vec<String> = Vec::new();
    for o in new {
        let s = snap.offer_sender(o);
        if !from.contains(&s) {
            from.push(s);
        }
    }
    let from = match from.as_slice() {
        [one] => one.clone(),
        [a, b] => format!("{a} and {b}"),
        [a, b, rest @ ..] => format!("{a}, {b} and {} more", rest.len()),
        [] => String::new(),
    };
    (
        format!("{} new files in your Inbox", new.len()),
        format!("From {from}. Click to open your Inbox."),
    )
}

/// The menu-bar / tray menu's first line.
fn tray_status(snap: &Snapshot) -> String {
    let status = match &snap.status {
        Status::Online => "SwarmShare is online",
        Status::Starting => "SwarmShare is connecting…",
        Status::Offline(_) => "SwarmShare is offline, retrying",
    };
    match snap.offers.len() {
        0 => status.to_owned(),
        1 => format!("{status} · 1 file in your Inbox"),
        n => format!("{status} · {n} files in your Inbox"),
    }
}

/// Follows the Theme setting (and, on System, the system's), restyling when it changes.
fn follow_theme(ctx: &egui::Context, choice: engine::Theme) {
    let light = match choice {
        engine::Theme::Light => true,
        engine::Theme::Dark => false,
        engine::Theme::System => ctx.system_theme() == Some(egui::Theme::Light),
    };
    if light != pal::is_light() {
        pal::set_light(light);
        apply_theme(ctx);
        ctx.request_repaint();
    }
}

fn apply_theme(ctx: &egui::Context) {
    let light = pal::is_light();
    ctx.set_theme(if light {
        egui::Theme::Light
    } else {
        egui::Theme::Dark
    });
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Heading, FontId::proportional(26.0)),
            (TextStyle::Body, FontId::proportional(15.0)),
            (TextStyle::Button, FontId::proportional(15.0)),
            (TextStyle::Small, FontId::proportional(12.5)),
            (TextStyle::Monospace, FontId::monospace(14.0)),
        ]
        .into();
        style.spacing.item_spacing = vec2(10.0, 10.0);
        style.spacing.button_padding = vec2(14.0, 7.0);
        style.spacing.interact_size.y = 32.0;

        style.visuals = if light {
            egui::Visuals::light()
        } else {
            egui::Visuals::dark()
        };
        let v = &mut style.visuals;
        v.dark_mode = !light;
        v.panel_fill = pal::bg();
        v.window_fill = pal::surface();
        v.extreme_bg_color = pal::bg2();
        v.faint_bg_color = pal::surface();
        v.override_text_color = Some(pal::text());
        v.hyperlink_color = pal::cyan();
        v.selection.bg_fill = pal::cyan().gamma_multiply(0.35);
        v.selection.stroke = Stroke::new(1.0, pal::cyan());
        v.window_stroke = Stroke::new(1.0, pal::line());
        v.window_corner_radius = CornerRadius::same(14);
        let w = &mut v.widgets;
        for (state, fill) in [
            (&mut w.noninteractive, pal::surface()),
            (&mut w.inactive, pal::surface_hi()),
            (&mut w.hovered, pal::hovered()),
            (&mut w.active, pal::active()),
            (&mut w.open, pal::surface_hi()),
        ] {
            state.bg_fill = fill;
            state.weak_bg_fill = fill;
            state.corner_radius = CornerRadius::same(9);
        }
        w.noninteractive.bg_stroke = Stroke::new(1.0, pal::line());
        w.noninteractive.fg_stroke = Stroke::new(1.0, pal::muted());
        w.inactive.bg_stroke = Stroke::new(1.0, pal::line());
        w.inactive.fg_stroke = Stroke::new(1.0, pal::text());
        w.hovered.bg_stroke = Stroke::new(1.0, pal::cyan().gamma_multiply(0.6));
        w.hovered.fg_stroke = Stroke::new(1.0, pal::text());
        w.active.bg_stroke = Stroke::new(1.0, pal::cyan());
        w.active.fg_stroke = Stroke::new(1.0, pal::text());
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Send,
    Inbox,
    Chats,
    Transfers,
    Contacts,
    Folders,
    Settings,
}

#[cfg(feature = "dev-screenshot")]
enum DevTarget {
    Direct(PublicKey),
    NewGroup(String, BTreeSet<PublicKey>),
    Existing(ConversationId),
}

/// The group editor's contents.
struct GroupEdit {
    /// The group being changed; `None` for a new one.
    original: Option<String>,
    name: String,
    members: BTreeSet<String>,
}

struct App {
    #[cfg(feature = "dev-screenshot")]
    shot: dev::Shot,
    engine: Handle,
    page: Page,
    files: Vec<PathBuf>,
    recipients: BTreeSet<String>,
    add_contact: String,
    add_contact_name: String,
    /// The contact being renamed (Device ID) and the text so far.
    edit_contact: Option<(String, String)>,
    edit_group: Option<GroupEdit>,
    confirm_delete_group: Option<String>,
    rename: Option<String>,
    confirm_remove: Option<String>,
    /// Set when the app should come back, updated, after closing.
    restart: Arc<AtomicBool>,
    /// The update version whose banner was closed.
    update_later: Option<String>,
    screen: screen::ScreenUi,
    folders: folders::FoldersUi,
    chats: chats::ChatsUi,
    /// A snapshot being taken or cropped for a chat.
    snap: Option<snap::Snap>,
    /// The menu-bar / tray icon; `None` where the system has no place for one.
    tray: Option<tray::Tray>,
    /// Asks from the icon and from other launches.
    wake: std::sync::mpsc::Receiver<Wake>,
    /// The window is put away and the app runs in the background.
    hidden: bool,
    /// Quit was chosen: closing really closes.
    quitting: bool,
    /// Set when restarting while in the background, to come back the same way.
    restart_hidden: Arc<AtomicBool>,
    notifier: Option<notify::Notifier>,
    /// Set by `logic` when this frame draws nothing (hidden, or about to quit or restart).
    skip_ui: bool,
    /// Where announced offers are remembered (None in tests).
    data_dir: Option<PathBuf>,
    /// Inbox offers already shown or notified, so each is announced once.
    known_offers: HashSet<String>,
}

impl App {
    fn new(
        engine: Handle,
        restart: Arc<AtomicBool>,
        tray: Option<tray::Tray>,
        wake: std::sync::mpsc::Receiver<Wake>,
        hidden: bool,
    ) -> Self {
        Self {
            #[cfg(feature = "dev-screenshot")]
            shot: dev::Shot::from_env(),
            engine,
            page: dev_page().unwrap_or(Page::Send),
            files: Vec::new(),
            recipients: BTreeSet::new(),
            add_contact: String::new(),
            add_contact_name: String::new(),
            edit_contact: None,
            edit_group: dev_group(),
            confirm_delete_group: None,
            rename: None,
            confirm_remove: None,
            restart,
            update_later: None,
            screen: screen::ScreenUi::default(),
            folders: folders::FoldersUi::default(),
            chats: chats::ChatsUi::default(),
            snap: None,
            tray,
            wake,
            hidden,
            quitting: false,
            restart_hidden: Arc::default(),
            notifier: None,
            skip_ui: false,
            data_dir: None,
            known_offers: HashSet::new(),
        }
    }

    /// Shows or quits as asked, and puts the window away instead of closing it while the
    /// app should keep running. True while there's no window to draw.
    fn background(&mut self, ctx: &egui::Context, snap: &Snapshot) -> bool {
        while let Ok(w) = self.wake.try_recv() {
            match w {
                Wake::Show => {
                    self.hidden = false;
                    show_window(ctx);
                }
                Wake::Inbox => {
                    self.hidden = false;
                    self.page = Page::Inbox;
                    show_window(ctx);
                }
                Wake::Chat(id) => {
                    self.hidden = false;
                    self.page = Page::Chats;
                    self.chats.open = Some(id);
                    show_window(ctx);
                }
                Wake::Quit => {
                    self.quitting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        let keep_running = snap.background
            && self.tray.is_some()
            && !self.quitting
            && !self.restart.load(Ordering::SeqCst)
            && !cfg!(feature = "dev-screenshot");
        if keep_running && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hidden = true;
            hide_window(ctx);
        }
        if let Some(t) = &mut self.tray {
            t.set_status(&tray_status(snap));
        }
        self.notify_new_offers(ctx, snap);
        self.notify_messages(ctx, snap);
        // Nobody is looking and nothing would be cut short: install a downloaded update now
        // rather than at a next start that may be weeks away.
        let idle = !snap
            .transfers
            .iter()
            .any(|t| t.state == TransferState::Running)
            && matches!(self.engine.screen.view(), crate::screen::View::Idle);
        if self.hidden && snap.update.ready.is_some() && idle && !self.quitting {
            self.restart_into_update(ctx);
        }
        self.hidden
    }
}

impl eframe::App for App {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.engine.shutdown(Duration::from_secs(3));
    }

    /// Runs before every frame, and also while the window is hidden (when `ui` doesn't):
    /// the tray menu, notifications and updates must work then too.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let snap = self.engine.snapshot();
        follow_theme(ctx, snap.theme);
        self.skip_ui = self.background(ctx, &snap);
        self.poll_snapshot(ctx);
        #[cfg(feature = "dev-screenshot")]
        self.dev_chat(&snap);
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        if self.skip_ui {
            return;
        }
        let snap = self.engine.snapshot();

        // Files dropped anywhere go to the Send page.
        let dropped: Vec<PathBuf> = ui.ctx().input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            // On an open chat, files go into it; anywhere else, to the Send page.
            match self.drop_target() {
                Some(id) => self.attach(id, dropped),
                None => {
                    self.add_files(dropped);
                    self.page = Page::Send;
                }
            }
        }
        let hovering = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());

        egui::Panel::left("nav")
            .exact_size(236.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(pal::bg2())
                    .inner_margin(Margin::symmetric(16, 20))
                    .stroke(Stroke::new(1.0, pal::line())),
            )
            .show(ui, |ui| self.sidebar(ui, &snap));

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(pal::bg())
                    .inner_margin(Margin::symmetric(36, 28)),
            )
            .show(ui, |ui| {
                self.screen_banner(ui, &snap);
                self.update_banner(ui, &snap);
                if self.page == Page::Chats {
                    // Chats scroll their own parts.
                    self.chats_page(ui, &snap);
                    return;
                }
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_max_width(ui.available_width().min(820.0));
                        match self.page {
                            Page::Send => self.send_page(ui, &snap),
                            Page::Inbox => self.inbox_page(ui, &snap),
                            Page::Chats => {}
                            Page::Transfers => self.transfers_page(ui, &snap),
                            Page::Contacts => self.contacts_page(ui, &snap),
                            Page::Folders => self.folders_page(ui, &snap),
                            Page::Settings => self.settings_page(ui, &snap),
                        }
                        ui.add_space(24.0);
                    });
            });

        self.screen_windows(ui.ctx(), &snap);
        self.snapshot_window(ui.ctx());
        toasts(ui.ctx(), &snap);
        if hovering {
            drop_overlay(ui.ctx());
        }
        #[cfg(feature = "dev-screenshot")]
        {
            if !self.shot.sent
                && let Ok(spec) = std::env::var("SWARMSHARE_DEV_SEND")
                && let Some((path, to)) = spec.split_once('=')
            {
                self.shot.sent = true;
                self.add_files(vec![PathBuf::from(path)]);
                self.recipients.insert(to.to_owned());
                if std::env::var_os("SWARMSHARE_DEV_PRESS").is_some() {
                    self.engine.send(Command::Share {
                        paths: std::mem::take(&mut self.files),
                        to: std::mem::take(&mut self.recipients).into_iter().collect(),
                    });
                }
            }
            if !self.shot.accepted
                && std::env::var_os("SWARMSHARE_DEV_ACCEPT").is_some()
                && let Some(o) = snap.offers.first()
            {
                self.shot.accepted = true;
                self.engine.send(Command::Accept(o.id.clone()));
            }
            if std::env::var_os("SWARMSHARE_DEV_RESTART").is_some() && snap.update.ready.is_some() {
                self.restart_into_update(ui.ctx());
            }
            if self.shot.hide_now() {
                self.hidden = true;
                hide_window(ui.ctx());
            }
            // SWARMSHARE_DEV_SNAPSHOT=1 (with SWARMSHARE_DEV_TEST_SCREEN=1): opens the
            // snapshot editor on the open chat.
            if !self.shot.snapped
                && std::env::var_os("SWARMSHARE_DEV_SNAPSHOT").is_some()
                && let Some(id) = self.chats_open()
            {
                self.shot.snapped = true;
                self.start_snapshot(ui.ctx(), id);
            }
            self.dev_screen(ui.ctx());
            self.shot.tick(ui.ctx());
        }
    }
}

fn dev_page() -> Option<Page> {
    if !cfg!(feature = "dev-screenshot") {
        return None;
    }
    Some(match std::env::var("SWARMSHARE_DEV_PAGE").ok()?.as_str() {
        "inbox" => Page::Inbox,
        "chats" => Page::Chats,
        "transfers" => Page::Transfers,
        "contacts" => Page::Contacts,
        "folders" => Page::Folders,
        "settings" => Page::Settings,
        _ => Page::Send,
    })
}

/// Opens the group editor for screenshots: SWARMSHARE_DEV_GROUP=<name>.
fn dev_group() -> Option<GroupEdit> {
    if !cfg!(feature = "dev-screenshot") {
        return None;
    }
    Some(GroupEdit {
        original: None,
        name: std::env::var("SWARMSHARE_DEV_GROUP").ok()?,
        members: BTreeSet::new(),
    })
}

#[cfg(feature = "dev-screenshot")]
mod dev {
    use std::time::Instant;

    use eframe::egui;

    pub struct Shot {
        pub shared: bool,
        pub asked: bool,
        pub typed: bool,
        path: Option<String>,
        started: Instant,
        requested: bool,
        pub accepted: bool,
        pub sent: bool,
        pub hid: bool,
        pub chatted: bool,
        pub snapped: bool,
    }

    impl Shot {
        pub fn from_env() -> Self {
            Self {
                shared: false,
                asked: false,
                typed: false,
                path: std::env::var("SWARMSHARE_DEV_SCREENSHOT").ok(),
                started: Instant::now(),
                requested: false,
                accepted: false,
                sent: false,
                hid: false,
                chatted: false,
                snapped: false,
            }
        }

        /// SWARMSHARE_DEV_CHAT=<DEVICE-ID>=<text>|<text>;...: sends these messages once the
        /// contact is known, and opens the last chat. Works while hidden too.
        pub fn chats_due(&mut self) -> Option<String> {
            if self.chatted {
                return None;
            }
            std::env::var("SWARMSHARE_DEV_CHAT").ok()
        }

        /// SWARMSHARE_DEV_HIDE=1: hide the window after 3 seconds, as closing it does.
        pub fn hide_now(&mut self) -> bool {
            let due = !self.hid
                && std::env::var_os("SWARMSHARE_DEV_HIDE").is_some()
                && self.started.elapsed().as_secs_f32() > 3.0;
            self.hid |= due;
            due
        }

        pub fn tick(&mut self, ctx: &egui::Context) {
            let Some(path) = self.path.clone() else {
                return;
            };
            let wait: f32 = std::env::var("SWARMSHARE_DEV_WAIT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(6.0);
            if !self.requested && self.started.elapsed().as_secs_f32() > wait {
                self.requested = true;
                let ctx2 = ctx.clone();
                let callback = egui::ScreenshotCallback::new(move |image| {
                    let file = std::fs::File::create(&path).expect("create screenshot file");
                    let mut enc = png::Encoder::new(
                        std::io::BufWriter::new(file),
                        image.resolution()[0] as u32,
                        image.resolution()[1] as u32,
                    );
                    enc.set_color(png::ColorType::Rgba);
                    enc.set_depth(png::BitDepth::Eight);
                    let mut w = enc.write_header().expect("png header");
                    w.write_image_data(image.as_raw()).expect("png data");
                    drop(w);
                    ctx2.send_viewport_cmd(egui::ViewportCommand::Close);
                    ctx2.request_repaint();
                });
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(callback));
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
    }
}

// ---------- building blocks ----------

fn card(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(pal::surface())
        .stroke(Stroke::new(1.0, pal::line()))
        .corner_radius(14)
        .inner_margin(Margin::same(18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}

fn primary(ui: &mut Ui, text: &str, enabled: bool) -> bool {
    let (fg, bg) = if enabled {
        (pal::on_accent(), pal::cyan())
    } else {
        (pal::faint(), pal::surface_hi())
    };
    let button = egui::Button::new(RichText::new(text).color(fg).strong())
        .fill(bg)
        .corner_radius(10)
        .min_size(vec2(110.0, 38.0));
    ui.add_enabled(enabled, button).clicked()
}

fn secondary(ui: &mut Ui, text: &str) -> bool {
    ui.add(
        egui::Button::new(text)
            .corner_radius(10)
            .min_size(vec2(0.0, 34.0)),
    )
    .clicked()
}

fn danger(ui: &mut Ui, text: &str) -> bool {
    ui.add(
        egui::Button::new(RichText::new(text).color(pal::err()))
            .corner_radius(10)
            .min_size(vec2(0.0, 34.0)),
    )
    .clicked()
}

/// A pill that toggles: a ring that fills with a check mark when selected.
fn chip(ui: &mut Ui, text: &str, on: bool) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        text.to_owned(),
        FontId::proportional(15.0),
        if on { pal::text() } else { pal::muted() },
    );
    let size = vec2(galley.size().x + 58.0, 40.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let p = ui.painter();
    let (fill, stroke) = if on {
        (pal::cyan().gamma_multiply(0.14), pal::cyan())
    } else if response.hovered() {
        (pal::surface_hi(), pal::cyan().gamma_multiply(0.5))
    } else {
        (pal::surface_hi(), pal::line())
    };
    p.rect(
        rect,
        20,
        fill,
        Stroke::new(1.0, stroke),
        egui::StrokeKind::Inside,
    );
    let dot = rect.left_center() + vec2(22.0, 0.0);
    if on {
        p.circle_filled(dot, 9.0, pal::cyan());
        p.add(egui::Shape::line(
            vec![
                dot + vec2(-4.0, 0.0),
                dot + vec2(-1.0, 3.5),
                dot + vec2(4.5, -3.5),
            ],
            Stroke::new(2.0, pal::on_accent()),
        ));
    } else {
        p.circle_stroke(dot, 8.5, Stroke::new(1.5, pal::faint()));
    }
    p.galley(
        rect.left_center() + vec2(40.0, -galley.size().y / 2.0),
        galley,
        pal::text(),
    );
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn page_title(ui: &mut Ui, title: &str, subtitle: &str) {
    ui.label(RichText::new(title).heading().strong());
    ui.label(RichText::new(subtitle).color(pal::muted()));
    ui.add_space(14.0);
}

fn section(ui: &mut Ui, text: &str) {
    ui.add_space(10.0);
    ui.label(
        RichText::new(text.to_uppercase())
            .small()
            .strong()
            .color(pal::faint()),
    );
}

fn empty_state(ui: &mut Ui, title: &str, text: &str) {
    card(ui, |ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(18.0);
            ui.label(RichText::new(title).size(17.0).strong());
            ui.label(RichText::new(text).color(pal::muted()));
            ui.add_space(18.0);
        });
    });
}

/// "1.2 MiB", or for a folder "1.2 MiB · folder, 12 files".
fn size_text(size: u64, files: Option<u32>) -> String {
    match files {
        Some(n) => format!("{} · folder, {}", human(size), get::files(n)),
        None => human(size),
    }
}

fn human(bytes: u64) -> String {
    get::human(bytes as f64)
}

fn ago(unix: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(unix);
    match now.saturating_sub(unix) {
        s if s < 60 => "just now".into(),
        s if s < 3600 => format!("{} min ago", s / 60),
        s if s < 86_400 => format!("{} h ago", s / 3600),
        s => format!("{} days ago", s / 86_400),
    }
}

/// "Online", or when the contact was last seen; None when the coordinator doesn't say.
fn presence(c: &Contact) -> Option<String> {
    let seen = c.last_seen?;
    Some(if crate::engine::online(c) {
        "Online".to_owned()
    } else {
        format!("Last seen {}", ago(seen))
    })
}

fn eta(remaining: u64, rate: f64) -> String {
    if rate < 1.0 {
        return String::new();
    }
    let secs = Duration::from_secs_f64(remaining as f64 / rate).as_secs();
    match secs {
        s if s < 60 => format!(" · {s}s left"),
        s if s < 3600 => format!(" · {}m {}s left", s / 60, s % 60),
        s => format!(" · {}h {}m left", s / 3600, (s % 3600) / 60),
    }
}

fn people(n: usize) -> String {
    format!("{n} {}", if n == 1 { "contact" } else { "contacts" })
}

/// "Ann, Bob, Cy and 4 more"; the full list when it's short.
fn name_list(names: &[String]) -> String {
    match names.len() {
        0..=4 => names.join(", "),
        n => format!("{} and {} more", names[..3].join(", "), n - 3),
    }
}

// ---------- sidebar ----------

impl App {
    fn add_files(&mut self, paths: Vec<PathBuf>) {
        for p in paths {
            if !self.files.contains(&p) {
                self.files.push(p);
            }
        }
    }

    fn nav_item(&mut self, ui: &mut Ui, page: Page, icon: Icon, label: &str, badge: usize) {
        let selected = self.page == page;
        let (rect, response) =
            ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::click());
        let painter = ui.painter();
        if selected {
            painter.rect_filled(rect, 10, pal::surface_hi());
            painter.rect_filled(
                egui::Rect::from_min_size(rect.min + vec2(0.0, 10.0), vec2(3.0, 20.0)),
                2,
                pal::cyan(),
            );
        } else if response.hovered() {
            painter.rect_filled(rect, 10, pal::surface());
        }
        let color = if selected { pal::text() } else { pal::muted() };
        paint_icon(
            painter,
            egui::Rect::from_center_size(rect.left_center() + vec2(24.0, 0.0), vec2(18.0, 18.0)),
            icon,
            if selected { pal::cyan() } else { pal::faint() },
        );
        painter.text(
            rect.left_center() + vec2(44.0, 0.0),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(15.0),
            color,
        );
        if badge > 0 {
            let center = rect.right_center() - vec2(22.0, 0.0);
            painter.circle_filled(center, 11.0, pal::violet());
            painter.text(
                center,
                Align2::CENTER_CENTER,
                badge.to_string(),
                FontId::proportional(12.0),
                pal::on_accent(),
            );
        }
        if response.clicked() {
            self.page = page;
        }
        response.on_hover_cursor(egui::CursorIcon::PointingHand);
    }

    fn sidebar(&mut self, ui: &mut Ui, snap: &Snapshot) {
        egui::Panel::bottom("device")
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::new())
            .show(ui, |ui| device_card(ui, snap));
        ui.horizontal(|ui| {
            icon(ui, Icon::Logo, 34.0, pal::cyan());
            ui.label(RichText::new("SwarmShare").size(20.0).strong());
        });
        ui.add_space(22.0);

        let incoming = snap
            .contacts
            .iter()
            .filter(|c| c.state == ContactState::Incoming)
            .count();
        let active = snap
            .transfers
            .iter()
            .filter(|t| t.state == TransferState::Running)
            .count();
        self.nav_item(ui, Page::Send, Icon::Send, "Send", 0);
        self.nav_item(ui, Page::Inbox, Icon::Inbox, "Inbox", snap.offers.len());
        let unread = self.engine.chats.unread();
        self.nav_item(ui, Page::Chats, Icon::Chat, "Chats", unread);
        self.nav_item(ui, Page::Transfers, Icon::Transfers, "Transfers", active);
        self.nav_item(ui, Page::Contacts, Icon::Contacts, "Contacts", incoming);
        let invites = self.engine.folders.view().1.len();
        self.nav_item(ui, Page::Folders, Icon::Folder, "Folders", invites);
        self.nav_item(ui, Page::Settings, Icon::Settings, "Settings", 0);
    }
}

fn device_card(ui: &mut Ui, snap: &Snapshot) {
    Frame::new()
        .fill(pal::surface())
        .stroke(Stroke::new(1.0, pal::line()))
        .corner_radius(12)
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical(|ui| {
                ui.label(
                    RichText::new("YOUR DEVICE ID")
                        .small()
                        .strong()
                        .color(pal::faint()),
                );
                match &snap.device {
                    Some(d) => {
                        ui.label(
                            RichText::new(&d.device_id)
                                .font(FontId::monospace(18.0))
                                .strong()
                                .color(pal::cyan()),
                        );
                        ui.label(RichText::new(&d.name).small().color(pal::muted()));
                        if secondary(ui, "Copy ID") {
                            ui.ctx().copy_text(d.device_id.clone());
                        }
                    }
                    None => {
                        ui.label(RichText::new("Setting up…").color(pal::muted()));
                    }
                }
            });
        });
    ui.add_space(8.0);
    let (dot, text) = match &snap.status {
        Status::Online => (pal::ok(), "Online".to_owned()),
        Status::Starting => (pal::warn(), "Connecting…".to_owned()),
        Status::Offline(_) => (pal::err(), "Offline, retrying".to_owned()),
    };
    let status = ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
        ui.painter().circle_filled(r.center(), 4.5, dot);
        ui.label(RichText::new(text).small().color(pal::muted()));
    });
    if let Status::Offline(e) = &snap.status {
        status.response.on_hover_text(e);
    }
}

// ---------- pages ----------

impl App {
    fn send_page(&mut self, ui: &mut Ui, snap: &Snapshot) {
        page_title(
            ui,
            "Send files",
            "Drop files or folders in, pick who gets them, press Send. They download straight from this device.",
        );

        // Drop zone.
        let zone = Frame::new()
            .fill(pal::bg2())
            .stroke(Stroke::new(1.5, pal::line()))
            .corner_radius(16)
            .inner_margin(Margin::same(26))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    icon(ui, Icon::Send, 34.0, pal::cyan());
                    ui.label(
                        RichText::new("Drop files or folders here")
                            .size(17.0)
                            .strong(),
                    );
                    ui.label(RichText::new("or").color(pal::faint()));
                    ui.horizontal(|ui| {
                        // Centered by hand: a row takes the full width.
                        ui.add_space(((ui.available_width() - 270.0) / 2.0).max(0.0));
                        if secondary(ui, "Choose files…")
                            && let Some(paths) = rfd::FileDialog::new().pick_files()
                        {
                            self.add_files(paths);
                        }
                        if secondary(ui, "Choose folder…")
                            && let Some(paths) = rfd::FileDialog::new().pick_folders()
                        {
                            self.add_files(paths);
                        }
                    });
                });
            });
        zone.response.on_hover_cursor(egui::CursorIcon::Copy);

        if !self.files.is_empty() {
            ui.add_space(6.0);
            let mut remove = None;
            for (i, path) in self.files.iter().enumerate() {
                card(ui, |ui| {
                    ui.horizontal(|ui| {
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string());
                        let meta = std::fs::metadata(path).ok();
                        let folder = meta.as_ref().is_some_and(|m| m.is_dir());
                        let kind = if folder { Icon::Folder } else { Icon::File };
                        icon(ui, kind, 18.0, pal::violet());
                        ui.label(RichText::new(name).strong());
                        if folder {
                            ui.label(RichText::new("Folder").color(pal::faint()));
                        } else if let Some(m) = meta {
                            ui.label(RichText::new(human(m.len())).color(pal::faint()));
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("Remove").clicked() {
                                remove = Some(i);
                            }
                        });
                    });
                });
            }
            if let Some(i) = remove {
                self.files.remove(i);
            }
        }

        section(ui, "Send to");
        let mutual: Vec<&Contact> = snap.mutual_contacts().collect();
        if mutual.is_empty() {
            card(ui, |ui| {
                ui.label(RichText::new("No contacts yet").strong());
                ui.label(
                    RichText::new(
                        "Files only go to people you've added and who added you back. Share your Device ID to get started.",
                    )
                    .color(pal::muted()),
                );
                if secondary(ui, "Add a contact") {
                    self.page = Page::Contacts;
                }
            });
        } else {
            card(ui, |ui| {
                let groups = snap.book.groups();
                if !groups.is_empty() {
                    ui.label(RichText::new("Groups").small().color(pal::faint()));
                    ui.horizontal_wrapped(|ui| {
                        for g in groups {
                            // Picking a group ticks its contacts below, so it's always
                            // clear who gets the files, and anyone can be left out.
                            let ids: Vec<&String> = mutual
                                .iter()
                                .map(|c| &c.device_id)
                                .filter(|id| g.members.contains(*id))
                                .collect();
                            let on = !ids.is_empty()
                                && ids.iter().all(|id| self.recipients.contains(*id));
                            let text = if ids.is_empty() {
                                format!("{} · nobody connected", g.name)
                            } else {
                                format!("{} · {}", g.name, ids.len())
                            };
                            if chip(ui, &text, on).clicked() {
                                for id in ids {
                                    if on {
                                        self.recipients.remove(id);
                                    } else {
                                        self.recipients.insert(id.clone());
                                    }
                                }
                            }
                        }
                    });
                    ui.add_space(4.0);
                    ui.label(RichText::new("Contacts").small().color(pal::faint()));
                }
                ui.horizontal_wrapped(|ui| {
                    for c in &mutual {
                        let on = self.recipients.contains(&c.device_id);
                        if chip(ui, snap.book.label(c), on).clicked() {
                            if !on {
                                self.recipients.insert(c.device_id.clone());
                            } else {
                                self.recipients.remove(&c.device_id);
                            }
                        }
                    }
                });
            });
        }
        // Forget recipients who are no longer contacts.
        self.recipients
            .retain(|id| mutual.iter().any(|c| &c.device_id == id));

        ui.add_space(8.0);
        let ready = !self.files.is_empty() && !self.recipients.is_empty();
        ui.horizontal(|ui| {
            if primary(ui, "Send", ready) {
                self.engine.send(Command::Share {
                    paths: std::mem::take(&mut self.files),
                    to: self.recipients.iter().cloned().collect(),
                });
                self.recipients.clear();
                self.page = Page::Send;
            }
            if !ready {
                let hint = if self.files.is_empty() {
                    "Add a file or folder to send."
                } else {
                    "Pick at least one contact or group."
                };
                ui.label(RichText::new(hint).color(pal::faint()));
            }
        });

        if !snap.shares.is_empty() {
            section(ui, "Sharing now");
            ui.label(
                RichText::new("Keep SwarmShare open until your contacts have downloaded.")
                    .small()
                    .color(pal::faint()),
            );
            for s in &snap.shares {
                card(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&s.name).strong())
                                    .on_hover_text(s.path.display().to_string());
                                if s.size > 0 || s.files.is_some() {
                                    ui.label(
                                        RichText::new(size_text(s.size, s.files))
                                            .color(pal::faint()),
                                    );
                                }
                            });
                            let to: Vec<String> = s
                                .recipients
                                .iter()
                                .map(|id| snap.contact_name(id))
                                .collect();
                            let status = if let Some(e) = &s.error {
                                RichText::new(e).color(pal::err())
                            } else if s.hashing {
                                RichText::new("Preparing…").color(pal::warn())
                            } else if s.peers > 0 {
                                RichText::new(format!(
                                    "Sent {} · {} device{}",
                                    human(s.served),
                                    s.peers,
                                    if s.peers == 1 { "" } else { "s" }
                                ))
                                .color(pal::ok())
                            } else {
                                RichText::new("Waiting for downloads").color(pal::muted())
                            };
                            ui.horizontal(|ui| {
                                if !to.is_empty() {
                                    ui.label(
                                        RichText::new(format!("To {}", name_list(&to)))
                                            .color(pal::muted()),
                                    )
                                    .on_hover_text(to.join("\n"));
                                    ui.label(RichText::new("·").color(pal::faint()));
                                }
                                ui.label(status);
                            });
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if secondary(ui, "Stop sharing") {
                                self.engine.send(Command::StopShare(s.key));
                            }
                        });
                    });
                });
            }
        }
    }

    fn inbox_page(&mut self, ui: &mut Ui, snap: &Snapshot) {
        page_title(
            ui,
            "Inbox",
            "Files your contacts want to send you. Nothing downloads until you accept.",
        );
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("Saving to {}", snap.download_dir.display()))
                    .small()
                    .color(pal::faint()),
            );
            if ui.small_button("Change…").clicked()
                && let Some(dir) = rfd::FileDialog::new()
                    .set_directory(&snap.download_dir)
                    .pick_folder()
            {
                self.engine.send(Command::SetDownloadDir(dir));
            }
            if ui.small_button("Refresh").clicked() {
                self.engine.send(Command::Refresh);
            }
        });
        ui.add_space(6.0);
        if snap.offers.is_empty() {
            empty_state(
                ui,
                "Nothing waiting",
                "When a contact sends you a file, it shows up here.",
            );
            return;
        }
        for o in &snap.offers {
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(snap.offer_sender(o))
                                    .strong()
                                    .color(pal::cyan()),
                            );
                            ui.label(RichText::new("wants to send you").color(pal::muted()));
                        });
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&o.name).size(17.0).strong());
                            ui.label(RichText::new(size_text(o.size, o.files)).color(pal::faint()));
                        });
                        ui.label(RichText::new(ago(o.created_at)).small().color(pal::faint()));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if primary(ui, "Accept", true) {
                            self.engine.send(Command::Accept(o.id.clone()));
                            self.page = Page::Transfers;
                        }
                        if secondary(ui, "Decline") {
                            self.engine.send(Command::Decline(o.id.clone()));
                        }
                    });
                });
            });
        }
    }

    fn transfers_page(&mut self, ui: &mut Ui, snap: &Snapshot) {
        page_title(
            ui,
            "Transfers",
            "Downloads resume by themselves after a dropped connection or a restart.",
        );
        if snap.transfers.is_empty() {
            empty_state(
                ui,
                "No transfers yet",
                "Accept a file in your Inbox and it downloads here.",
            );
            return;
        }
        for t in &snap.transfers {
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&t.name).size(16.0).strong());
                    ui.label(RichText::new(format!("from {}", t.from)).color(pal::muted()));
                });
                let p = &t.progress;
                let total = p.total.max(t.size).max(1);
                let done = if t.state == TransferState::Done {
                    total
                } else {
                    p.done
                };
                let fraction = done as f32 / total as f32;
                let color = match t.state {
                    TransferState::Done => pal::ok(),
                    TransferState::Failed(_) => pal::err(),
                    TransferState::Paused => pal::faint(),
                    TransferState::Running => pal::cyan(),
                };
                ui.add(
                    egui::ProgressBar::new(fraction)
                        .desired_height(8.0)
                        .corner_radius(4)
                        .fill(color),
                );
                let status = match (&t.state, &p.phase) {
                    (TransferState::Done, _) => RichText::new(match &t.saved_as {
                        Some(path) => format!("Saved to {}", path.display()),
                        None => "Done".into(),
                    })
                    .color(pal::ok()),
                    (TransferState::Failed(e), _) => RichText::new(e).color(pal::err()),
                    (TransferState::Paused, _) => {
                        RichText::new(format!("Paused · {} of {}", human(done), human(total)))
                            .color(pal::muted())
                    }
                    (TransferState::Running, Phase::Connecting) => {
                        RichText::new(format!("Connecting to {}…", t.from)).color(pal::muted())
                    }
                    (TransferState::Running, Phase::Checking) => {
                        RichText::new("Checking what's already downloaded…").color(pal::muted())
                    }
                    (TransferState::Running, Phase::Retrying { error, wait_secs }) => {
                        RichText::new(format!(
                            "Waiting for {} · retrying in {:.0}s ({error})",
                            t.from, wait_secs
                        ))
                        .color(pal::warn())
                    }
                    (TransferState::Running, Phase::Transferring) => RichText::new(format!(
                        "{} of {} · {}/s{}{}",
                        human(done),
                        human(total),
                        get::human(p.rate),
                        match p.sources {
                            0 | 1 => String::new(),
                            n => format!(" · from {n} devices"),
                        },
                        eta(total.saturating_sub(done), p.rate)
                    ))
                    .color(pal::muted()),
                };
                ui.horizontal(|ui| {
                    if t.state == TransferState::Running && p.sources > 0 {
                        chats::route_badge(
                            ui,
                            if p.relayed > 0 {
                                crate::net::Route::Relay
                            } else {
                                crate::net::Route::Direct
                            },
                        );
                    }
                    ui.add(egui::Label::new(status.small()).truncate());
                });
                ui.horizontal(|ui| match &t.state {
                    TransferState::Running => {
                        if secondary(ui, "Pause") {
                            self.engine.send(Command::Pause(t.id));
                        }
                        if danger(ui, "Cancel") {
                            self.engine.send(Command::Remove(t.id));
                        }
                    }
                    TransferState::Paused | TransferState::Failed(_) => {
                        if primary(ui, "Resume", true) {
                            self.engine.send(Command::Resume(t.id));
                        }
                        if danger(ui, "Cancel") {
                            self.engine.send(Command::Remove(t.id));
                        }
                    }
                    TransferState::Done => {
                        if let Some(path) = &t.saved_as {
                            if primary(ui, "Open", true) {
                                let _ = opener::open(path);
                            }
                            if secondary(ui, "Show in folder") {
                                let _ = opener::reveal(path);
                            }
                        } else if secondary(ui, "Open folder") {
                            let _ = opener::open(&t.out_dir);
                        }
                        if secondary(ui, "Clear") {
                            self.engine.send(Command::Remove(t.id));
                        }
                    }
                });
            });
        }
    }

    fn contacts_page(&mut self, ui: &mut Ui, snap: &Snapshot) {
        page_title(
            ui,
            "Contacts",
            "You can exchange files once you've both added each other's Device ID.",
        );
        card(ui, |ui| {
            ui.label(RichText::new("Add a contact").strong());
            ui.horizontal(|ui| {
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.add_contact)
                        .hint_text("Their Device ID, e.g. K7Q2-9XMA-3FDP")
                        .font(FontId::monospace(15.0))
                        .desired_width(300.0)
                        .margin(Margin::symmetric(10, 8)),
                );
                let name = ui.add(
                    egui::TextEdit::singleline(&mut self.add_contact_name)
                        .hint_text("Name (optional)")
                        .char_limit(MAX_DEVICE_NAME)
                        .desired_width(180.0)
                        .margin(Margin::symmetric(10, 8)),
                );
                let submit = (edit.lost_focus() || name.lost_focus())
                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let has = !self.add_contact.trim().is_empty();
                if (primary(ui, "Add", has) || submit) && has {
                    self.engine.send(Command::AddContact {
                        device_id: std::mem::take(&mut self.add_contact).trim().to_owned(),
                        name: std::mem::take(&mut self.add_contact_name),
                    });
                }
            });
            if let Some(d) = &snap.device {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("You are").small().color(pal::faint()));
                    ui.label(RichText::new(&d.name).strong());
                    ui.label(
                        RichText::new(&d.device_id)
                            .font(FontId::monospace(13.0))
                            .color(pal::cyan()),
                    );
                    if ui.small_button("Copy").clicked() {
                        ui.ctx().copy_text(d.device_id.clone());
                    }
                });
            }
        });

        let group = |state: ContactState| -> Vec<&Contact> {
            snap.contacts.iter().filter(|c| c.state == state).collect()
        };
        let incoming = group(ContactState::Incoming);
        let mutual = group(ContactState::Mutual);
        let outgoing = group(ContactState::Outgoing);

        if !incoming.is_empty() {
            section(ui, "Wants to connect with you");
            for c in incoming {
                self.contact_row(ui, snap, c, |this, ui| {
                    if primary(ui, "Accept", true) {
                        this.engine.send(Command::AddContact {
                            device_id: c.device_id.clone(),
                            name: String::new(),
                        });
                    }
                    if secondary(ui, "Decline") {
                        this.engine
                            .send(Command::RemoveContact(c.device_id.clone()));
                    }
                });
            }
        }
        if !snap.book.groups().is_empty() || snap.mutual_contacts().next().is_some() {
            self.groups_section(ui, snap);
        }
        section(ui, "Your contacts");
        if mutual.is_empty() {
            card(ui, |ui| {
                ui.label(
                    RichText::new("No contacts yet. Add someone's Device ID above.")
                        .color(pal::muted()),
                );
            });
        }
        for c in mutual {
            self.contact_row(ui, snap, c, |this, ui| {
                if this.confirm_remove.as_deref() == Some(&c.device_id) {
                    if danger(ui, "Remove for good") {
                        this.engine
                            .send(Command::RemoveContact(c.device_id.clone()));
                        this.confirm_remove = None;
                    }
                    if secondary(ui, "Keep") {
                        this.confirm_remove = None;
                    }
                } else {
                    if secondary(ui, "Remove") {
                        this.confirm_remove = Some(c.device_id.clone());
                    }
                    this.rename_button(ui, snap, c);
                    this.share_screen_button(ui, c);
                    if let Some(peer) = c.endpoint_id
                        && secondary(ui, "Message")
                    {
                        this.open_chat(peer);
                    }
                }
            });
        }
        if !outgoing.is_empty() {
            section(ui, "Waiting for them to add you");
            for c in outgoing {
                self.contact_row(ui, snap, c, |this, ui| {
                    if secondary(ui, "Cancel request") {
                        this.engine
                            .send(Command::RemoveContact(c.device_id.clone()));
                    }
                    this.rename_button(ui, snap, c);
                });
            }
        }
    }

    fn rename_button(&mut self, ui: &mut Ui, snap: &Snapshot, c: &Contact) {
        if secondary(ui, "Edit name") {
            let current = snap.book.name(&c.device_id).unwrap_or_default();
            self.edit_contact = Some((c.device_id.clone(), current.to_owned()));
        }
    }

    fn contact_row(
        &mut self,
        ui: &mut Ui,
        snap: &Snapshot,
        c: &Contact,
        actions: impl FnOnce(&mut Self, &mut Ui),
    ) {
        let label = snap.book.label(c);
        card(ui, |ui| {
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(36.0, 36.0), Sense::hover());
                let initial = label
                    .chars()
                    .next()
                    .unwrap_or('?')
                    .to_uppercase()
                    .to_string();
                ui.painter()
                    .circle_filled(r.center(), 18.0, pal::surface_hi());
                ui.painter().text(
                    r.center(),
                    Align2::CENTER_CENTER,
                    initial,
                    FontId::proportional(16.0),
                    pal::violet(),
                );
                let presence = presence(c);
                if presence.as_deref() == Some("Online") {
                    let dot = r.right_bottom() - vec2(5.0, 5.0);
                    ui.painter().circle_filled(dot, 6.0, pal::surface());
                    ui.painter().circle_filled(dot, 4.5, pal::ok());
                }
                if self
                    .edit_contact
                    .as_ref()
                    .is_some_and(|(id, _)| id == &c.device_id)
                {
                    self.contact_name_editor(ui, c);
                    return;
                }
                ui.vertical(|ui| {
                    let named = snap.book.name(&c.device_id).is_some();
                    ui.horizontal(|ui| {
                        if named || c.name.is_some() {
                            ui.label(RichText::new(label).strong());
                        } else {
                            ui.label(RichText::new("Pending").strong());
                        }
                        // Their device's own name stays visible next to yours for them.
                        if named && let Some(own) = &c.name {
                            ui.label(RichText::new(own).color(pal::muted()));
                        }
                        if let Some(p) = &presence {
                            let color = if p == "Online" {
                                pal::ok()
                            } else {
                                pal::faint()
                            };
                            ui.label(RichText::new(format!("· {p}")).small().color(color));
                        }
                    });
                    ui.label(
                        RichText::new(&c.device_id)
                            .font(FontId::monospace(13.0))
                            .color(pal::faint()),
                    );
                    if let Some(since) = book::since(c) {
                        ui.label(RichText::new(since).small().color(pal::faint()))
                            .on_hover_text(book::since_exact(c).unwrap_or_default());
                    }
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| actions(self, ui));
            });
        });
    }

    fn contact_name_editor(&mut self, ui: &mut Ui, c: &Contact) {
        let Some((_, text)) = &mut self.edit_contact else {
            return;
        };
        let edit = ui.add(
            egui::TextEdit::singleline(text)
                .hint_text(c.name.as_deref().unwrap_or("Friendly name"))
                .char_limit(MAX_DEVICE_NAME)
                .desired_width(260.0)
                .margin(Margin::symmetric(10, 8)),
        );
        let name = text.clone();
        let (enter, escape) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::Enter),
                i.key_pressed(egui::Key::Escape),
            )
        });
        if primary(ui, "Save", true) || (edit.lost_focus() && enter) {
            self.engine.send(Command::SetContactName {
                device_id: c.device_id.clone(),
                name,
            });
            self.edit_contact = None;
        } else if secondary(ui, "Cancel") || escape {
            self.edit_contact = None;
        }
        edit.on_hover_text("Only you see this name. Leave it empty to use their device's name.");
    }

    fn groups_section(&mut self, ui: &mut Ui, snap: &Snapshot) {
        section(ui, "Groups");
        if self.edit_group.is_some() {
            self.group_editor(ui, snap);
        } else {
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(
                            "Send to several contacts at once. Only you see your groups.",
                        )
                        .color(pal::muted()),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if secondary(ui, "New group") {
                            self.edit_group = Some(GroupEdit {
                                original: None,
                                name: String::new(),
                                members: BTreeSet::new(),
                            });
                        }
                    });
                });
            });
        }
        let editing = self.edit_group.as_ref().and_then(|e| e.original.clone());
        for g in snap.book.groups() {
            if editing.as_ref() == Some(&g.name) {
                continue;
            }
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    let names: Vec<String> =
                        g.members.iter().map(|id| snap.contact_name(id)).collect();
                    let connected = snap
                        .mutual_contacts()
                        .filter(|c| g.members.contains(&c.device_id))
                        .count();
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&g.name).strong());
                            ui.label(RichText::new(people(g.members.len())).color(pal::faint()));
                            if connected < g.members.len() {
                                let n = g.members.len() - connected;
                                ui.label(
                                    RichText::new(format!("{n} not connected")).color(pal::warn()),
                                );
                            }
                        });
                        let list = if names.is_empty() {
                            "Nobody yet".to_owned()
                        } else {
                            name_list(&names)
                        };
                        ui.label(RichText::new(list).color(pal::muted()))
                            .on_hover_text(names.join("\n"));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.confirm_delete_group.as_ref() == Some(&g.name) {
                            if danger(ui, "Delete group") {
                                self.engine.send(Command::DeleteGroup(g.name.clone()));
                                self.confirm_delete_group = None;
                            }
                            if secondary(ui, "Keep") {
                                self.confirm_delete_group = None;
                            }
                            return;
                        }
                        if secondary(ui, "Delete") {
                            self.confirm_delete_group = Some(g.name.clone());
                        }
                        if secondary(ui, "Edit") {
                            self.edit_group = Some(GroupEdit {
                                original: Some(g.name.clone()),
                                name: g.name.clone(),
                                members: g.members.clone(),
                            });
                        }
                        if connected > 0 && secondary(ui, "Send files") {
                            self.recipients = snap
                                .mutual_contacts()
                                .map(|c| c.device_id.clone())
                                .filter(|id| g.members.contains(id))
                                .collect();
                            self.page = Page::Send;
                        }
                    });
                });
            });
        }
    }

    fn group_editor(&mut self, ui: &mut Ui, snap: &Snapshot) {
        let Some(mut e) = self.edit_group.take() else {
            return;
        };
        let mut open = true;
        card(ui, |ui| {
            let title = if e.original.is_some() {
                "Edit group"
            } else {
                "New group"
            };
            ui.label(RichText::new(title).strong());
            ui.add(
                egui::TextEdit::singleline(&mut e.name)
                    .hint_text("Group name, e.g. Family")
                    .char_limit(MAX_DEVICE_NAME)
                    .desired_width(300.0)
                    .margin(Margin::symmetric(10, 8)),
            );
            ui.label(RichText::new("Who's in it?").small().color(pal::faint()));
            ui.horizontal_wrapped(|ui| {
                // Members you're no longer connected with are listed too, so they can be
                // taken out.
                let mut ids: Vec<String> = snap
                    .mutual_contacts()
                    .map(|c| c.device_id.clone())
                    .collect();
                for id in &e.members {
                    if !ids.contains(id) {
                        ids.push(id.clone());
                    }
                }
                for id in ids {
                    let on = e.members.contains(&id);
                    if chip(ui, &snap.contact_name(&id), on).clicked() && !e.members.remove(&id) {
                        e.members.insert(id);
                    }
                }
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let name = e.name.trim();
                let taken = snap.book.group(name).is_some_and(|g| {
                    e.original
                        .as_ref()
                        .is_none_or(|o| o.to_lowercase() != g.name.to_lowercase())
                });
                let ready = !name.is_empty() && !taken && !e.members.is_empty();
                if primary(ui, "Save", ready) {
                    self.engine.send(Command::SaveGroup {
                        original: e.original.clone(),
                        name: name.to_owned(),
                        members: e.members.clone(),
                    });
                    open = false;
                }
                if secondary(ui, "Cancel") {
                    open = false;
                }
                if taken {
                    ui.label(
                        RichText::new("You already have a group with this name.")
                            .color(pal::warn()),
                    );
                }
            });
        });
        if open {
            self.edit_group = Some(e);
        }
    }

    /// New files in the Inbox, while nobody is looking at the window: a system notification.
    fn notify_new_offers(&mut self, ctx: &egui::Context, snap: &Snapshot) {
        let new: Vec<&Offer> = snap
            .offers
            .iter()
            .filter(|o| !self.known_offers.contains(&o.id))
            .collect();
        if new.is_empty() {
            return;
        }
        // Kept across restarts (an update restarts the app), so each file is announced once.
        self.known_offers
            .retain(|id| snap.offers.iter().any(|o| &o.id == id));
        self.known_offers.extend(new.iter().map(|o| o.id.clone()));
        if let Some(dir) = &self.data_dir {
            notify::save_announced(dir, &self.known_offers);
        }
        let away = self.hidden
            || ctx.input(|i| {
                let v = i.viewport();
                v.focused == Some(false) || v.minimized == Some(true)
            });
        if let (true, true, Some(n)) = (away, snap.notify, &self.notifier) {
            let (title, body) = offers_notification(snap, &new);
            n.show(title, body, Wake::Inbox);
        }
    }

    /// SWARMSHARE_DEV_CHAT, parts separated by `;`, each `<where>=<item>|<item>`:
    /// where is a Device ID (direct chat), `group:<name>@<ID>,<ID>` (creates it) or
    /// `in:<group name>` (once it has arrived); an item is text, `file:<path>`, or
    /// `react:<emoji>` (on the newest message from someone else).
    #[cfg(feature = "dev-screenshot")]
    fn dev_chat(&mut self, snap: &Snapshot) {
        let Some(spec) = self.shot.chats_due() else {
            return;
        };
        let peer = |id: &str| {
            snap.contacts
                .iter()
                .find(|c| c.device_id == id && c.state == ContactState::Mutual)
                .and_then(|c| c.endpoint_id)
        };
        let mut plan = Vec::new();
        for part in spec.split(';') {
            let Some((to, items)) = part.split_once('=') else {
                continue;
            };
            let target = if let Some(rest) = to.strip_prefix("group:") {
                let Some((name, ids)) = rest.split_once('@') else {
                    continue;
                };
                let Some(keys) = ids.split(',').map(peer).collect::<Option<Vec<_>>>() else {
                    return; // Not known yet: try again next frame.
                };
                let picked = keys.into_iter().collect();
                DevTarget::NewGroup(name.to_owned(), picked)
            } else if let Some(name) = to.strip_prefix("in:") {
                let found = self
                    .engine
                    .chats
                    .conversations()
                    .into_iter()
                    .find(|c| c.group.as_ref().is_some_and(|g| g.name == name));
                let Some(c) = found else { return };
                DevTarget::Existing(c.id)
            } else {
                let Some(k) = peer(to) else { return };
                DevTarget::Direct(k)
            };
            plan.push((target, items.to_owned()));
        }
        self.shot.chatted = true;
        for (target, items) in plan {
            let id = match target {
                DevTarget::Direct(k) => {
                    self.open_chat(k);
                    self.chats.open
                }
                DevTarget::NewGroup(name, picked) => {
                    let members = chats::dev_members(snap, &picked);
                    self.engine.chats.create_group(&name, members).ok()
                }
                DevTarget::Existing(id) => Some(id),
            };
            let Some(id) = id else { continue };
            self.chats.open = Some(id);
            for item in items.split('|').filter(|i| !i.is_empty()) {
                if let Some(path) = item.strip_prefix("file:") {
                    self.attach(id, vec![PathBuf::from(path)]);
                } else if let Some(emoji) = item.strip_prefix("react:") {
                    let newest = self
                        .engine
                        .chats
                        .messages(id)
                        .into_iter()
                        .rev()
                        .find(|m| !m.mine && matches!(m.content, chat::Content::Text(_)));
                    if let Some(m) = newest {
                        let _ = self.engine.chats.react(id, m.id, emoji);
                    }
                } else {
                    let _ = self.engine.chats.send_text(id, item, None);
                }
            }
        }
    }

    /// Messages from contacts, while the window is away or showing something else.
    fn notify_messages(&mut self, ctx: &egui::Context, snap: &Snapshot) {
        let incoming = self.engine.chats.take_incoming();
        if incoming.is_empty() {
            return;
        }
        let away = self.hidden
            || ctx.input(|i| {
                let v = i.viewport();
                v.focused == Some(false) || v.minimized == Some(true)
            });
        let (Some(n), true) = (&self.notifier, snap.notify) else {
            return;
        };
        // One notification per chat, with the newest message.
        let mut per_chat: Vec<(ConversationId, chat::Incoming, usize)> = Vec::new();
        for m in incoming {
            let watching =
                !away && self.page == Page::Chats && self.chats.open == Some(m.conversation);
            if watching {
                continue;
            }
            match per_chat.iter_mut().find(|c| c.0 == m.conversation) {
                Some(c) => {
                    c.2 += 1;
                    c.1 = m;
                }
                None => per_chat.push((m.conversation, m, 1)),
            }
        }
        for (id, m, count) in per_chat {
            let from = if snap.contacts.iter().any(|c| c.endpoint_id == Some(m.from)) {
                chats::peer_name(snap, &m.from)
            } else {
                m.from_name.clone().unwrap_or_else(|| "Someone".into())
            };
            let (title, mut body) = match &m.group {
                Some(g) => (g.clone(), format!("{from}: {}", m.text)),
                None => (from, m.text.clone()),
            };
            if count > 1 {
                body.push_str(&format!("\n({count} new messages)"));
            }
            n.show(title, body, Wake::Chat(id));
        }
    }

    fn restart_into_update(&mut self, ctx: &egui::Context) {
        self.restart_hidden.store(self.hidden, Ordering::SeqCst);
        self.restart.store(true, Ordering::SeqCst);
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn update_banner(&mut self, ui: &mut Ui, snap: &Snapshot) {
        let Some(version) = &snap.update.ready else {
            return;
        };
        if self.update_later.as_ref() == Some(version) {
            return;
        }
        Frame::new()
            .fill(pal::cyan().gamma_multiply(0.10))
            .stroke(Stroke::new(1.0, pal::cyan().gamma_multiply(0.5)))
            .corner_radius(14)
            .inner_margin(Margin::symmetric(18, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().min(820.0 - 36.0));
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new(format!("Version {version} is ready")).strong());
                        let busy = snap
                            .transfers
                            .iter()
                            .any(|t| t.state == TransferState::Running);
                        let text = if busy {
                            "Your downloads continue after SwarmShare reopens."
                        } else {
                            "It also installs by itself next time you open SwarmShare."
                        };
                        ui.label(RichText::new(text).small().color(pal::muted()));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if primary(ui, "Quit & Reopen", true) {
                            self.restart_into_update(ui.ctx());
                        }
                        if secondary(ui, "Later") {
                            self.update_later = Some(version.clone());
                        }
                    });
                });
            });
        ui.add_space(14.0);
    }

    fn updates_card(&mut self, ui: &mut Ui, snap: &Snapshot) {
        let u = &snap.update;
        card(ui, |ui| {
            ui.label(RichText::new("Updates").strong());
            let (text, color) = match (&u.ready, &u.outcome) {
                _ if u.checking => ("Checking for updates…".to_owned(), pal::muted()),
                (Some(v), _) => (format!("Version {v} is ready to install."), pal::ok()),
                (None, Some(Ok(()))) => ("You have the latest version.".to_owned(), pal::muted()),
                (None, Some(Err(e))) => (format!("Couldn't update: {e}"), pal::err()),
                (None, None) => (
                    format!("You have version {}.", update::VERSION),
                    pal::muted(),
                ),
            };
            ui.label(RichText::new(text).color(color));
            let mut auto = u.auto;
            if ui
                .checkbox(&mut auto, "Download updates automatically")
                .changed()
            {
                self.engine.send(Command::SetAutoUpdate(auto));
            }
            ui.horizontal(|ui| {
                if u.ready.is_some() {
                    if primary(ui, "Quit & Reopen", true) {
                        self.restart_into_update(ui.ctx());
                    }
                } else if !u.checking && secondary(ui, "Check now") {
                    self.engine.send(Command::CheckForUpdate);
                }
            });
        });
    }

    fn settings_page(&mut self, ui: &mut Ui, snap: &Snapshot) {
        page_title(
            ui,
            "Settings",
            "How this device appears to your contacts, and where files go.",
        );

        card(ui, |ui| {
            ui.label(RichText::new("Appearance").strong());
            ui.horizontal(|ui| {
                for (t, label) in [
                    (engine::Theme::System, "Same as system"),
                    (engine::Theme::Light, "Light"),
                    (engine::Theme::Dark, "Dark"),
                ] {
                    if ui.selectable_label(snap.theme == t, label).clicked() && snap.theme != t {
                        self.engine.send(Command::SetTheme(t));
                    }
                }
            });
        });

        card(ui, |ui| {
            ui.label(RichText::new("Device name").strong());
            ui.label(
                RichText::new("Shown to your contacts next to your Device ID.")
                    .small()
                    .color(pal::faint()),
            );
            // The name isn't known until the device has connected for the first time.
            let Some(current) = snap.device.as_ref().map(|d| d.name.clone()) else {
                ui.label(RichText::new("Connecting…").color(pal::muted()));
                return;
            };
            let name = self.rename.get_or_insert_with(|| current.clone());
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(name)
                        .desired_width(300.0)
                        .margin(Margin::symmetric(10, 8)),
                );
                let changed = name.trim() != current && !name.trim().is_empty();
                if primary(ui, "Save", changed) {
                    self.engine.send(Command::Rename(name.trim().to_owned()));
                }
            });
        });
        // Pick up the new name once the coordinator has confirmed it.
        if let (Some(d), Some(name)) = (&snap.device, &self.rename)
            && !ui.memory(|m| m.focused().is_some())
            && name.trim() == d.name
        {
            self.rename = None;
        }

        card(ui, |ui| {
            ui.label(RichText::new("Download folder").strong());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(snap.download_dir.display().to_string())
                        .font(FontId::monospace(13.0))
                        .color(pal::muted()),
                );
            });
            ui.horizontal(|ui| {
                if secondary(ui, "Change…")
                    && let Some(dir) = rfd::FileDialog::new()
                        .set_directory(&snap.download_dir)
                        .pick_folder()
                {
                    self.engine.send(Command::SetDownloadDir(dir));
                }
                if secondary(ui, "Open") {
                    let _ = opener::open(&snap.download_dir);
                }
            });
            ui.add_space(6.0);
            let mut help = snap.help_others;
            if ui
                .checkbox(&mut help, "Help contacts download files you've received")
                .changed()
            {
                self.engine.send(Command::SetHelpOthers(help));
            }
            ui.label(
                RichText::new(
                    "Contacts who download the same file can get parts of it from you too, while SwarmShare is running. Only your mutual contacts can ask, and only for files they were sent themselves.",
                )
                .small()
                .color(pal::muted()),
            );
        });

        card(ui, |ui| {
            ui.label(RichText::new("Chats").strong());
            ui.horizontal(|ui| {
                ui.label("Download files posted in chats by themselves up to");
                let options: [(u64, &str); 6] = [
                    (0, "never"),
                    (5, "5 MB"),
                    (25, "25 MB"),
                    (100, "100 MB"),
                    (500, "500 MB"),
                    (4096, "4 GB"),
                ];
                let current = options
                    .iter()
                    .find(|o| o.0 == snap.chat_auto_mb)
                    .map_or_else(|| format!("{} MB", snap.chat_auto_mb), |o| o.1.to_owned());
                egui::ComboBox::from_id_salt("chat-auto")
                    .selected_text(current)
                    .show_ui(ui, |ui| {
                        for (mb, label) in options {
                            if ui
                                .selectable_label(snap.chat_auto_mb == mb, label)
                                .clicked()
                            {
                                self.engine.send(Command::SetChatAutoDownload(mb));
                            }
                        }
                    });
            });
            ui.add_space(4.0);
            let mut receipts = snap.read_receipts;
            if ui.checkbox(&mut receipts, "Read receipts").changed() {
                self.engine.send(Command::SetReadReceipts(receipts));
            }
            ui.label(
                RichText::new(
                    "When off, contacts don't see when you've read their messages, and you don't see when they've read yours.",
                )
                .small()
                .color(pal::muted()),
            );
            ui.add_space(4.0);
            let mut show = snap.show_online;
            if ui
                .checkbox(&mut show, "Show contacts when I'm online")
                .changed()
            {
                self.engine.send(Command::SetShowOnline(show));
            }
            ui.label(
                RichText::new(
                    "When off, contacts don't see whether you're online or when you were last seen, and you don't see theirs.",
                )
                .small()
                .color(pal::muted()),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "Messages and files go straight between devices; no server keeps them. When two networks don't allow a direct connection, the encrypted data passes through the relay, which can't read it and keeps nothing. A green P2P or red Relay badge shows which is in use.",
                )
                .small()
                .color(pal::muted()),
            );
        });

        card(ui, |ui| {
            ui.label(RichText::new("Running in the background").strong());
            let place = if cfg!(target_os = "macos") {
                "menu bar"
            } else if cfg!(windows) {
                "notification area, next to the clock"
            } else {
                "panel"
            };
            let mut background = snap.background;
            if ui
                .checkbox(&mut background, "Keep running when the window is closed")
                .changed()
            {
                self.engine.send(Command::SetBackground(background));
            }
            let text = if self.tray.is_some() {
                format!(
                    "Contacts can still send to you and shared folders stay in step. SwarmShare's icon in the {place} opens the window again, or quits."
                )
            } else {
                format!(
                    "This desktop has no {place} icons, so closing the window quits SwarmShare."
                )
            };
            ui.label(RichText::new(text).small().color(pal::muted()));
            ui.add_space(6.0);
            let mut notify = snap.notify;
            if ui
                .checkbox(&mut notify, "Notify me of new files in the Inbox")
                .changed()
            {
                self.engine.send(Command::SetNotify(notify));
            }
            ui.label(
                RichText::new(
                    "While the window is closed or not in front. Clicking the notification opens the Inbox.",
                )
                .small()
                .color(pal::muted()),
            );
            ui.add_space(6.0);
            let mut login = snap.start_at_login;
            if ui
                .checkbox(&mut login, "Start SwarmShare when you log in")
                .changed()
            {
                self.engine.send(Command::SetStartAtLogin(login));
            }
            ui.label(
                RichText::new("It starts in the background, without opening the window.")
                    .small()
                    .color(pal::muted()),
            );
        });

        if update::supported() {
            self.updates_card(ui, snap);
        }

        card(ui, |ui| {
            ui.label(RichText::new("About").strong());
            egui::Grid::new("about")
                .num_columns(2)
                .spacing([24.0, 6.0])
                .show(ui, |ui| {
                    ui.label(RichText::new("Version").color(pal::faint()));
                    ui.label(env!("CARGO_PKG_VERSION"));
                    ui.end_row();
                    ui.label(RichText::new("Server").color(pal::faint()));
                    ui.label(&snap.coordinator);
                    ui.end_row();
                    if let Some(d) = &snap.device {
                        ui.label(RichText::new("Device ID").color(pal::faint()));
                        ui.label(RichText::new(&d.device_id).font(FontId::monospace(14.0)));
                        ui.end_row();
                    }
                });
        });
    }
}

// ---------- overlays ----------

fn toasts(ctx: &egui::Context, snap: &Snapshot) {
    if snap.notices.is_empty() {
        return;
    }
    egui::Area::new(egui::Id::unique("swarmshare-toasts"))
        .anchor(Align2::RIGHT_BOTTOM, vec2(-20.0, -20.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            ui.set_max_width(380.0);
            for n in snap.notices.iter().rev().take(4) {
                Frame::new()
                    .fill(pal::surface_hi())
                    .stroke(Stroke::new(
                        1.0,
                        if n.error {
                            pal::err()
                        } else {
                            pal::cyan().gamma_multiply(0.5)
                        },
                    ))
                    .corner_radius(12)
                    .inner_margin(Margin::symmetric(16, 12))
                    .show(ui, |ui| {
                        ui.label(RichText::new(&n.text).color(if n.error {
                            pal::err()
                        } else {
                            pal::text()
                        }));
                    });
            }
        });
}

fn drop_overlay(ctx: &egui::Context) {
    let rect = ctx.content_rect();
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("swarmshare-drop"),
    ));
    painter.rect_filled(rect, 0, pal::bg().gamma_multiply(0.85));
    painter.rect_stroke(
        rect.shrink(16.0),
        18,
        Stroke::new(2.0, pal::cyan()),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        "Drop to send",
        FontId::proportional(28.0),
        pal::text(),
    );
}

// ---------- icons ----------
//
// Drawn with shapes rather than font glyphs: the bundled fonts don't cover these symbols
// on every platform, and shapes stay crisp at any scale.

#[derive(Clone, Copy)]
enum Icon {
    Logo,
    Send,
    Inbox,
    Transfers,
    Contacts,
    Settings,
    File,
    Folder,
    Chat,
}

fn icon(ui: &mut Ui, kind: Icon, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    paint_icon(ui.painter(), rect, kind, color);
}

fn paint_icon(p: &egui::Painter, rect: egui::Rect, kind: Icon, color: Color32) {
    use egui::{Shape, pos2};
    let c = rect.center();
    let r = rect.width().min(rect.height()) / 2.0;
    let w = (r / 6.0).max(1.4);
    let stroke = Stroke::new(w, color);
    let at = |x: f32, y: f32| pos2(c.x + x * r, c.y + y * r);
    let arrow = |p: &egui::Painter, up: bool, x: f32, top: f32, bottom: f32| {
        let (tip, tail) = if up { (top, bottom) } else { (bottom, top) };
        let d = if up { 0.38 } else { -0.38 };
        p.line_segment([at(x, tip), at(x, tail)], stroke);
        p.line_segment([at(x, tip), at(x - 0.38, tip + d)], stroke);
        p.line_segment([at(x, tip), at(x + 0.38, tip + d)], stroke);
    };
    match kind {
        Icon::Logo => paint_mark(p, c, r),
        Icon::Send => {
            arrow(p, true, 0.0, -0.75, 0.35);
            p.line_segment([at(-0.8, 0.8), at(0.8, 0.8)], stroke);
        }
        Icon::Inbox => {
            arrow(p, false, 0.0, -0.85, 0.1);
            p.add(Shape::line(
                vec![
                    at(-0.85, 0.2),
                    at(-0.85, 0.85),
                    at(0.85, 0.85),
                    at(0.85, 0.2),
                ],
                stroke,
            ));
        }
        Icon::Transfers => {
            arrow(p, true, -0.4, -0.8, 0.8);
            arrow(p, false, 0.4, -0.8, 0.8);
        }
        Icon::Contacts => {
            p.circle_stroke(at(0.0, -0.4), 0.38 * r, stroke);
            p.add(Shape::line(
                (0..=16)
                    .map(|i| {
                        let a = std::f32::consts::PI * (1.0 + i as f32 / 16.0);
                        pos2(c.x + 0.75 * r * a.cos(), c.y + 0.9 * r + 0.6 * r * a.sin())
                    })
                    .collect(),
                stroke,
            ));
        }
        Icon::Settings => {
            p.circle_stroke(c, 0.5 * r, stroke);
            p.circle_filled(c, 0.16 * r, color);
            for i in 0..8 {
                let a = std::f32::consts::FRAC_PI_4 * i as f32;
                let (s, co) = a.sin_cos();
                p.line_segment(
                    [
                        pos2(c.x + 0.6 * r * co, c.y + 0.6 * r * s),
                        pos2(c.x + 0.92 * r * co, c.y + 0.92 * r * s),
                    ],
                    Stroke::new(w * 1.3, color),
                );
            }
        }
        Icon::Chat => {
            // A speech bubble with a tail at the bottom left.
            p.add(Shape::closed_line(
                vec![
                    at(-0.85, -0.7),
                    at(0.85, -0.7),
                    at(0.85, 0.45),
                    at(-0.25, 0.45),
                    at(-0.65, 0.85),
                    at(-0.6, 0.45),
                    at(-0.85, 0.45),
                ],
                stroke,
            ));
            for x in [-0.4, 0.0, 0.4] {
                p.circle_filled(at(x, -0.12), w * 0.75, color);
            }
        }
        Icon::Folder => {
            p.add(Shape::closed_line(
                vec![
                    at(-0.85, -0.65),
                    at(-0.2, -0.65),
                    at(0.0, -0.4),
                    at(0.85, -0.4),
                    at(0.85, 0.65),
                    at(-0.85, 0.65),
                ],
                stroke,
            ));
        }
        Icon::File => {
            p.add(Shape::closed_line(
                vec![
                    at(-0.6, -0.85),
                    at(0.25, -0.85),
                    at(0.6, -0.5),
                    at(0.6, 0.85),
                    at(-0.6, 0.85),
                ],
                stroke,
            ));
            p.line_segment([at(-0.3, 0.05), at(0.3, 0.05)], stroke);
            p.line_segment([at(-0.3, 0.4), at(0.3, 0.4)], stroke);
        }
    }
}

/// The SwarmShare mark (docs/brand/swarmshare-mark.svg): OneBusiness-style ring of
/// outlined arcs around an amber hub, with three peers on the ring linked to the hub.
/// `radius` is the outer extent in points.
fn paint_mark(p: &egui::Painter, c: egui::Pos2, radius: f32) {
    use egui::pos2;
    const INK: Color32 = Color32::from_rgb(0x11, 0x11, 0x11);
    const NAVY: Color32 = Color32::from_rgb(0x0e, 0x1a, 0x30);
    const ARCS: [(f32, f32, Color32); 4] = [
        (297.0, 328.0, Color32::from_rgb(0x7f, 0xb6, 0x03)),
        (342.0, 373.0, Color32::from_rgb(0xf6, 0xb4, 0x08)),
        (57.0, 133.0, Color32::from_rgb(0x04, 0xa1, 0xe8)),
        (177.0, 253.0, Color32::from_rgb(0xed, 0x50, 0x23)),
    ];
    const PEERS: [f32; 3] = [155.0, 275.0, 35.0];
    // Geometry in the SVG's units (ring radius 127, extent ~156).
    let k = radius / 156.0;
    let at = |deg: f32, r: f32| {
        let (s, co) = deg.to_radians().sin_cos();
        pos2(c.x + r * k * co, c.y + r * k * s)
    };
    let arc = |a0: f32, a1: f32, width: f32, color: Color32| {
        let steps = ((a1 - a0) / 3.0).ceil().max(2.0) as usize;
        let pts: Vec<_> = (0..=steps)
            .map(|i| at(a0 + (a1 - a0) * i as f32 / steps as f32, 127.0))
            .collect();
        p.circle_filled(pts[0], width * k / 2.0, color);
        p.circle_filled(pts[steps], width * k / 2.0, color);
        p.add(egui::Shape::line(pts, Stroke::new(width * k, color)));
    };
    for (a0, a1, _) in ARCS {
        arc(a0, a1, 54.0, INK);
    }
    for (a0, a1, color) in ARCS {
        arc(a0, a1, 40.0, color);
    }
    for a in PEERS {
        p.line_segment([c, at(a, 127.0)], Stroke::new(26.0 * k, INK));
        p.circle_filled(at(a, 127.0), 29.0 * k, INK);
    }
    for a in PEERS {
        p.line_segment([c, at(a, 127.0)], Stroke::new(14.0 * k, Color32::WHITE));
        p.circle_filled(at(a, 127.0), 22.0 * k, Color32::WHITE);
    }
    p.circle_filled(c, 50.0 * k, INK);
    p.circle_filled(c, 44.0 * k, NAVY);
    p.circle_filled(c, 38.0 * k, Color32::from_rgb(0xf8, 0xbb, 0x48));
    p.circle_filled(c, 14.0 * k, NAVY);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(id: &str, from: &str, name: &str, size: u64, files: Option<u32>) -> Offer {
        Offer {
            id: id.into(),
            from_device_id: format!("{from}-ID"),
            from_name: from.into(),
            ticket: String::new(),
            name: name.into(),
            size,
            files,
            created_at: 0,
        }
    }

    #[test]
    fn notifications_say_what_arrived_and_from_whom() {
        let snap = Snapshot::default();
        let file = offer("1", "Ann", "report.pdf", 2_500_000, None);
        let (title, body) = offers_notification(&snap, &[&file]);
        assert_eq!(title, "New file from Ann");
        assert!(body.starts_with("report.pdf · 2.4 MiB"), "{body}");

        let folder = offer("2", "Bo", "Photos", 3_000_000_000, Some(120));
        let (title, body) = offers_notification(&snap, &[&folder]);
        assert_eq!(title, "New folder from Bo");
        assert!(body.starts_with("Photos · 120 files, "), "{body}");

        let more = [
            &file,
            &folder,
            &offer("3", "Ann", "b.txt", 1, None),
            &offer("4", "Cy", "c", 1, None),
            &offer("5", "Dee", "d", 1, None),
        ];
        let (title, body) = offers_notification(&snap, &more);
        assert_eq!(title, "5 new files in your Inbox");
        assert!(body.starts_with("From Ann, Bo and 2 more."), "{body}");
    }
}
