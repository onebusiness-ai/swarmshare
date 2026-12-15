//! System notifications for files arriving in the Inbox while the window is closed or not in
//! front. Clicking one opens the window on the Inbox.
//!
//! Shown by the system itself: macOS Notification Center (as SwarmShare.app), Windows toasts
//! (under an app identity registered for this user), and the Linux desktop's notification
//! service over D-Bus.

use std::{
    collections::HashSet,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
};

use tracing::debug;

use super::tray::Wake;

/// The app's identity: the macOS bundle id (install.sh) and the Windows app id.
#[cfg(any(target_os = "macos", windows))]
const APP_ID: &str = "ai.onebusiness.swarmshare";

/// Each notification waits for its click on a thread of its own, until it's clicked or cleared.
/// Past this many, new ones are shown without waiting (a click then only brings the app forward).
const MAX_WAITING: usize = 4;
static WAITING: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone)]
pub struct Notifier {
    tx: mpsc::Sender<Wake>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Notifier {
    /// `wake` is called (on any thread) after a click was sent on `tx`.
    pub fn new(
        data_dir: &Path,
        tx: mpsc::Sender<Wake>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        platform::init(data_dir);
        Self {
            tx,
            wake: Arc::new(wake),
        }
    }

    /// Shows a notification; a click sends `on_click`. Waiting for the click happens on a
    /// thread of its own.
    pub fn show(&self, title: String, body: String, on_click: Wake) {
        let this = self.clone();
        let spawned = std::thread::Builder::new()
            .name("notification".into())
            .spawn(move || {
                let wait = WAITING.fetch_add(1, Ordering::SeqCst) < MAX_WAITING;
                let clicked = move || {
                    let _ = this.tx.send(on_click);
                    (this.wake)();
                };
                if let Err(e) = platform::show(&title, &body, wait, clicked) {
                    debug!("notification not shown: {e:#}");
                }
                WAITING.fetch_sub(1, Ordering::SeqCst);
            });
        if let Err(e) = spawned {
            debug!("notification not shown: {e}");
        }
    }
}

const ANNOUNCED: &str = "announced-offers.txt";

/// Inbox offers already announced, one id per line.
pub fn load_announced(data_dir: &Path) -> HashSet<String> {
    std::fs::read_to_string(data_dir.join(ANNOUNCED))
        .map(|s| s.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

pub fn save_announced(data_dir: &Path, ids: &HashSet<String>) {
    let mut text: String = ids.iter().map(|id| format!("{id}\n")).collect();
    if text.is_empty() {
        text.push('\n');
    }
    if let Err(e) = crate::coordinator::write_atomic(&data_dir.join(ANNOUNCED), text.as_bytes()) {
        debug!("remembering announced offers: {e:#}");
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use mac_notification_sys::{Notification, NotificationResponse, set_application};

    pub fn init(_data_dir: &Path) {
        // Shown as SwarmShare.app, which the installer puts in ~/Applications. Without it
        // (development builds on a Mac that never installed it) nothing is shown.
        if let Err(e) = set_application(APP_ID) {
            debug!("notifications: {e}");
        }
    }

    pub fn show(title: &str, body: &str, wait: bool, clicked: impl FnOnce()) -> anyhow::Result<()> {
        // When waiting, returns once it's clicked, closed or cleared from Notification Center.
        let r = Notification::new()
            .title(title)
            .message(body)
            .wait_for_click(wait)
            .send()?;
        if matches!(
            r,
            NotificationResponse::Click | NotificationResponse::ActionButton(_)
        ) {
            clicked();
        }
        Ok(())
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use tauri_winrt_notification::Toast;
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    /// An app that isn't installed from the Store needs its identity registered (for this
    /// user) before Windows shows its notifications, with the name and icon they show.
    pub fn init(data_dir: &Path) {
        let icon = data_dir.join("notification-icon.ico");
        if let Err(e) = std::fs::write(&icon, include_bytes!("../../assets/swarmshare.ico")) {
            debug!("notification icon: {e}");
        }
        let key = wide(&format!(r"Software\Classes\AppUserModelId\{APP_ID}"));
        for (name, value) in [
            ("DisplayName", "SwarmShare".to_owned()),
            ("IconUri", icon.display().to_string()),
        ] {
            let value = wide(&value);
            // SAFETY: valid NUL-terminated strings and a buffer of the length given.
            let r = unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    wide(name).as_ptr(),
                    REG_SZ,
                    value.as_ptr().cast(),
                    (value.len() * 2) as u32,
                )
            };
            if r != 0 {
                debug!("registering for notifications: {r}");
            }
        }
    }

    pub fn show(
        title: &str,
        body: &str,
        _wait: bool,
        clicked: impl FnOnce() + Send + 'static,
    ) -> anyhow::Result<()> {
        // Returns at once; a click is reported while the app runs (it does, in the background).
        let clicked = std::sync::Mutex::new(Some(clicked));
        Toast::new(APP_ID)
            .title(title)
            .text1(body)
            .on_activated(move |_| {
                if let Some(f) = clicked.lock().expect("poisoned").take() {
                    f();
                }
                Ok(())
            })
            .show()?;
        Ok(())
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod platform {
    use super::*;

    pub fn init(_data_dir: &Path) {}

    pub fn show(title: &str, body: &str, wait: bool, clicked: impl FnOnce()) -> anyhow::Result<()> {
        let handle = notify_rust::Notification::new()
            .appname("SwarmShare")
            .icon("swarmshare")
            .summary(title)
            .body(body)
            .action("default", "Open SwarmShare")
            // The app-menu entry install.sh adds, so the desktop shows its name and icon.
            .hint(notify_rust::Hint::DesktopEntry("swarmshare".into()))
            .show()?;
        if !wait {
            return Ok(());
        }
        // Returns once it's clicked or closed.
        handle.wait_for_action(|action| {
            if action == "default" {
                clicked();
            }
        });
        Ok(())
    }
}
