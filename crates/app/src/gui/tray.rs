//! The menu-bar (macOS) / notification-area (Windows) / panel (Linux) icon that keeps
//! SwarmShare reachable while its window is closed.

use std::sync::{Arc, Mutex, mpsc};

use tracing::warn;
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};

/// What the window is asked to do, by the icon or by another launch of the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    Show,
    /// A notification was clicked: show the window on the Inbox.
    Inbox,
    /// A message notification was clicked: show that chat.
    Chat(swarmshare_proto::chat::ConversationId),
    Quit,
}

pub struct Tray {
    _icon: TrayIcon,
    status: MenuItem,
    shown: String,
}

impl Tray {
    /// Shows the icon. `wake` is called (on any thread) after an action was sent.
    ///
    /// Must run on the main thread, inside the window's event loop. `None` where the system
    /// has nowhere to show it.
    pub fn new(tx: mpsc::Sender<Wake>, wake: impl Fn() + Send + Sync + 'static) -> Option<Self> {
        let status = MenuItem::new("Starting…", false, None);
        let open = MenuItem::new("Open SwarmShare", true, None);
        let quit = MenuItem::new("Quit SwarmShare", true, None);
        let menu = Menu::new();
        let built = menu
            .append(&status)
            .and_then(|()| menu.append(&PredefinedMenuItem::separator()))
            .and_then(|()| menu.append(&open))
            .and_then(|()| menu.append(&PredefinedMenuItem::separator()))
            .and_then(|()| menu.append(&quit));
        if let Err(e) = built {
            warn!("tray menu: {e}");
            return None;
        }

        let tx = Arc::new(Mutex::new(tx));
        let wake = Arc::new(wake);
        let (open_id, quit_id) = (open.id().clone(), quit.id().clone());
        {
            let (tx, wake) = (tx.clone(), wake.clone());
            MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
                let action = if e.id == open_id {
                    Wake::Show
                } else if e.id == quit_id {
                    Wake::Quit
                } else {
                    return;
                };
                let _ = tx.lock().expect("poisoned").send(action);
                wake();
            })));
        }
        // A plain click opens the window where the menu isn't on that click (Windows; Linux
        // panels call it "activate").
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } = e
            {
                let _ = tx.lock().expect("poisoned").send(Wake::Show);
                wake();
            }
        }));

        let builder = TrayIconBuilder::new()
            .with_tooltip("SwarmShare")
            .with_menu(Box::new(menu));
        #[cfg(target_os = "macos")]
        let builder = {
            // Drawn in the menu bar's own colour, light or dark.
            let rgba = include_bytes!("../../assets/tray-template-64.rgba").to_vec();
            builder.with_icon_templated(Icon::from_rgba(rgba, 64, 64).ok()?)
        };
        #[cfg(not(target_os = "macos"))]
        let builder = {
            let rgba = include_bytes!("../../assets/tray-64.rgba").to_vec();
            // Windows opens the window on a left click, and the menu on a right click.
            builder
                .with_icon(Icon::from_rgba(rgba, 64, 64).ok()?)
                .with_menu_on_left_click(false)
        };
        match builder.build() {
            Ok(icon) => Some(Self {
                _icon: icon,
                status,
                shown: String::new(),
            }),
            Err(e) => {
                warn!("no tray icon: {e}");
                None
            }
        }
    }

    /// The first, greyed-out line of the menu.
    pub fn set_status(&mut self, text: &str) {
        if self.shown != text {
            self.status.set_text(text);
            self.shown = text.to_owned();
        }
    }
}
