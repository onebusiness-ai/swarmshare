//! Acting on keyboard and mouse input from a contact who was given control.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

use anyhow::Result;
use swarmshare_proto::screen::Input;

/// Performs input until dropped. Nothing queued is performed after that.
pub struct Control {
    inputs: mpsc::SyncSender<Input>,
    stop: Arc<AtomicBool>,
}

impl Drop for Control {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Control {
    pub fn perform(&self, input: Input) {
        // A full queue means the computer can't keep up; losing input beats lagging.
        let _ = self.inputs.try_send(input);
    }

    /// For tests: prints input instead of performing it.
    #[cfg(feature = "dev-screenshot")]
    fn pretend() -> Self {
        let (inputs, rx) = mpsc::sync_channel(256);
        std::thread::spawn(move || {
            while let Ok(input) = rx.recv() {
                println!("input: {input:?}");
            }
        });
        Self {
            inputs,
            stop: Arc::default(),
        }
    }

    /// Blocks while the system is asked; call off the async threads.
    #[cfg(all(feature = "screen", any(target_os = "macos", target_os = "windows")))]
    pub fn start() -> Result<Self> {
        #[cfg(feature = "dev-screenshot")]
        if std::env::var_os("SWARMSHARE_DEV_TEST_SCREEN").is_some() {
            return Ok(Self::pretend());
        }
        let area = super::video::area()?;
        let (inputs, rx) = mpsc::sync_channel(256);
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready) = mpsc::channel();
        let stopped = stop.clone();
        std::thread::spawn(move || {
            let mut hands = match real::Hands::new(area) {
                Ok(h) => {
                    let _ = ready_tx.send(Ok(()));
                    h
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            while let Ok(input) = rx.recv() {
                if stopped.load(Ordering::SeqCst) {
                    break;
                }
                if let Err(e) = hands.perform(&input) {
                    tracing::debug!("input failed: {e}");
                }
            }
            hands.let_go();
        });
        ready.recv()??;
        Ok(Self { inputs, stop })
    }

    #[cfg(not(all(feature = "screen", any(target_os = "macos", target_os = "windows"))))]
    pub fn start() -> Result<Self> {
        #[cfg(feature = "dev-screenshot")]
        if std::env::var_os("SWARMSHARE_DEV_TEST_SCREEN").is_some() {
            return Ok(Self::pretend());
        }
        anyhow::bail!("controlling this computer isn't possible yet on Linux")
    }
}

#[cfg(all(feature = "screen", any(target_os = "macos", target_os = "windows")))]
mod real {
    use anyhow::{Result, anyhow};
    use enigo::{
        Axis, Button, Coordinate,
        Direction::{Click, Press, Release},
        Enigo, InputResult, Key as Sys, Keyboard, Mouse, Settings,
    };
    use swarmshare_proto::screen::{Input, Key, Modifiers, MouseButton};

    use crate::screen::video::Area;

    pub struct Hands {
        enigo: Enigo,
        area: Area,
        held: Vec<Button>,
    }

    impl Hands {
        pub fn new(area: Area) -> Result<Self> {
            let enigo = Enigo::new(&Settings::default()).map_err(|e| {
                if cfg!(target_os = "macos") {
                    anyhow!(
                        "allow SwarmShare in System Settings > Privacy & Security > \
                         Accessibility, then try again ({e})"
                    )
                } else {
                    anyhow!("{e}")
                }
            })?;
            Ok(Self {
                enigo,
                area,
                held: Vec::new(),
            })
        }

        pub fn perform(&mut self, input: &Input) -> InputResult<()> {
            match input {
                Input::Move { x, y } => self.move_to(*x, *y),
                Input::Button {
                    button,
                    pressed,
                    x,
                    y,
                } => {
                    self.move_to(*x, *y)?;
                    let button = match button {
                        MouseButton::Left => Button::Left,
                        MouseButton::Right => Button::Right,
                        MouseButton::Middle => Button::Middle,
                    };
                    self.held.retain(|b| *b != button);
                    if *pressed {
                        self.held.push(button);
                    }
                    self.enigo
                        .button(button, if *pressed { Press } else { Release })
                }
                Input::Scroll { dx, dy } => {
                    if *dx != 0 {
                        self.enigo.scroll(i32::from(*dx), Axis::Horizontal)?;
                    }
                    if *dy != 0 {
                        self.enigo.scroll(i32::from(*dy), Axis::Vertical)?;
                    }
                    Ok(())
                }
                Input::Text(text) => self.enigo.text(text),
                Input::Key { key, modifiers } => self.press(*key, *modifiers),
            }
        }

        fn move_to(&mut self, x: f32, y: f32) -> InputResult<()> {
            let at = |start: i32, len: u32, f: f32| {
                start + (f64::from(f) * f64::from(len.saturating_sub(1))).round() as i32
            };
            self.enigo.move_mouse(
                at(self.area.x, self.area.width, x),
                at(self.area.y, self.area.height, y),
                Coordinate::Abs,
            )
        }

        fn press(&mut self, key: Key, modifiers: Modifiers) -> InputResult<()> {
            let mac = cfg!(target_os = "macos");
            let mut down = Vec::new();
            if modifiers.command {
                down.push(if mac { Sys::Meta } else { Sys::Control });
            }
            if modifiers.ctrl && !down.contains(&Sys::Control) {
                down.push(Sys::Control);
            }
            if modifiers.alt {
                down.push(Sys::Alt);
            }
            if modifiers.shift {
                down.push(Sys::Shift);
            }
            let mut result = Ok(());
            let mut pressed = Vec::new();
            for m in down {
                result = self.enigo.key(m, Press);
                if result.is_err() {
                    break;
                }
                pressed.push(m);
            }
            if result.is_ok() {
                result = self.enigo.key(system_key(key), Click);
            }
            // Always let go again, whatever went wrong.
            for m in pressed.into_iter().rev() {
                let _ = self.enigo.key(m, Release);
            }
            result
        }

        pub fn let_go(&mut self) {
            for b in std::mem::take(&mut self.held) {
                let _ = self.enigo.button(b, Release);
            }
        }
    }

    fn system_key(key: Key) -> Sys {
        match key {
            Key::Char(c) => Sys::Unicode(c),
            Key::Enter => Sys::Return,
            Key::Tab => Sys::Tab,
            Key::Backspace => Sys::Backspace,
            Key::Delete => Sys::Delete,
            Key::Escape => Sys::Escape,
            Key::Space => Sys::Space,
            Key::Up => Sys::UpArrow,
            Key::Down => Sys::DownArrow,
            Key::Left => Sys::LeftArrow,
            Key::Right => Sys::RightArrow,
            Key::Home => Sys::Home,
            Key::End => Sys::End,
            Key::PageUp => Sys::PageUp,
            Key::PageDown => Sys::PageDown,
            Key::Function(n) => match n {
                1 => Sys::F1,
                2 => Sys::F2,
                3 => Sys::F3,
                4 => Sys::F4,
                5 => Sys::F5,
                6 => Sys::F6,
                7 => Sys::F7,
                8 => Sys::F8,
                9 => Sys::F9,
                10 => Sys::F10,
                11 => Sys::F11,
                _ => Sys::F12,
            },
        }
    }
}
