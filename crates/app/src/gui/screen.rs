//! The screen sharing parts of the window: invitations, the bar shown while sharing, and
//! the window that shows someone else's screen.

use iroh::EndpointId;
use swarmshare_proto::screen::{Input, Key, MAX_TEXT, Modifiers, MouseButton};

use super::*;
use crate::screen::{Action, ControlState, View};

/// The picture being shown, and wheel movement too small to send yet.
#[derive(Default)]
pub struct ScreenUi {
    texture: Option<(u64, egui::TextureHandle)>,
    wheel: egui::Vec2,
    invited: bool,
}

fn who(snap: &Snapshot, peer: &EndpointId) -> String {
    snap.contacts
        .iter()
        .find(|c| c.endpoint_id.as_ref() == Some(peer))
        .map_or_else(|| "A contact".to_owned(), |c| snap.book.label(c).to_owned())
}

/// Buttons on the right of a colored box.
fn banner(ui: &mut Ui, color: Color32, title: &str, text: &str, buttons: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(color.gamma_multiply(0.10))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.5)))
        .corner_radius(14)
        .inner_margin(Margin::symmetric(18, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().min(820.0 - 36.0));
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new(title).strong());
                    ui.label(RichText::new(text).small().color(pal::muted()));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), buttons);
            });
        });
    ui.add_space(14.0);
}

impl App {
    pub(super) fn share_screen_button(&mut self, ui: &mut Ui, c: &Contact) {
        if crate::screen::can_share()
            && matches!(self.engine.screen.view(), View::Idle)
            && secondary(ui, "Share screen")
        {
            self.engine.send(Command::ShareScreen(c.device_id.clone()));
        }
    }

    pub(super) fn screen_banner(&mut self, ui: &mut Ui, snap: &Snapshot) {
        let screen = self.engine.screen.clone();
        let view = screen.view();
        let invited = matches!(view, View::Invited(_));
        if invited && !self.screen.invited {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                    egui::UserAttentionType::Informational,
                ));
        }
        self.screen.invited = invited;
        match view {
            View::Idle | View::Watching { .. } => {}
            View::Inviting(peer) => {
                let title = format!("Waiting for {} to accept", who(snap, &peer));
                let text = "They'll see your whole screen once they do.";
                banner(ui, pal::cyan(), &title, text, |ui| {
                    if secondary(ui, "Cancel") {
                        screen.act(Action::Stop);
                    }
                });
            }
            View::Invited(peer) => {
                let title = format!("{} wants to show you their screen", who(snap, &peer));
                banner(
                    ui,
                    pal::cyan(),
                    &title,
                    "It opens in its own window.",
                    |ui| {
                        if primary(ui, "Watch", true) {
                            screen.act(Action::Answer(true));
                        }
                        if secondary(ui, "Decline") {
                            screen.act(Action::Answer(false));
                        }
                    },
                );
            }
            View::Sharing { peer, .. } => {
                let title = format!("{} can see your screen", who(snap, &peer));
                banner(ui, pal::warn(), &title, "Until you stop sharing.", |ui| {
                    if danger(ui, "Stop sharing") {
                        screen.act(Action::Stop);
                    }
                });
            }
        }
    }

    /// The windows that belong to a running session.
    pub(super) fn screen_windows(&mut self, ctx: &egui::Context, snap: &Snapshot) {
        match self.engine.screen.view() {
            View::Sharing {
                peer,
                paused,
                control,
            } => self.sharing_bar(ctx, &who(snap, &peer), paused, control),
            View::Watching {
                peer,
                paused,
                control,
                picture,
            } => {
                if let Some((number, p)) = picture
                    && self.screen.texture.as_ref().is_none_or(|t| t.0 != number)
                {
                    let image =
                        egui::ColorImage::from_rgba_unmultiplied([p.width, p.height], &p.rgba);
                    let options = egui::TextureOptions::LINEAR;
                    if let Some((shown, texture)) = &mut self.screen.texture {
                        texture.set(image, options);
                        *shown = number;
                    } else {
                        let texture = ctx.load_texture("shared-screen", image, options);
                        self.screen.texture = Some((number, texture));
                    }
                }
                self.viewer(ctx, &who(snap, &peer), paused, control);
            }
            _ => self.screen.texture = None,
        }
    }

    /// A small window that stays on top for as long as the screen is shared.
    fn sharing_bar(
        &mut self,
        ctx: &egui::Context,
        name: &str,
        paused: bool,
        control: ControlState,
    ) {
        let screen = self.engine.screen.clone();
        let builder = egui::ViewportBuilder::default()
            .with_title("SwarmShare is sharing your screen")
            .with_inner_size([660.0, 76.0])
            .with_resizable(false)
            .with_always_on_top();
        let id = egui::ViewportId::from_hash_of("sharing-bar");
        ctx.show_viewport_immediate(id, builder, |ui, _| {
            let (title, color) = match control {
                ControlState::Requested => (
                    format!("{name} wants to control this computer"),
                    pal::warn(),
                ),
                ControlState::Granted => (format!("{name} controls this computer"), pal::err()),
                ControlState::None => (format!("{name} can see your screen"), pal::ok()),
            };
            let detail = match control {
                _ if paused => "Paused: no direct connection right now",
                ControlState::Requested => "They could use your mouse and keyboard",
                ControlState::Granted => "They can click and type anything",
                ControlState::None => "They can't click or type",
            };
            egui::CentralPanel::default()
                .frame(
                    Frame::new()
                        .fill(pal::bg2())
                        .inner_margin(Margin::symmetric(16, 12)),
                )
                .show(ui, |ui| {
                    // Buttons first: a long name is cut short rather than covering them.
                    let row = Layout::right_to_left(Align::Center);
                    ui.with_layout(row, |ui| {
                        if control == ControlState::Requested {
                            if secondary(ui, "Allow") {
                                screen.act(Action::AllowControl(true));
                            }
                            if primary(ui, "Don't allow", true) {
                                screen.act(Action::AllowControl(false));
                            }
                        } else {
                            if danger(ui, "Stop sharing") {
                                screen.act(Action::Stop);
                            }
                            if control == ControlState::Granted && secondary(ui, "Stop control") {
                                screen.act(Action::AllowControl(false));
                            }
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            let (r, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                            ui.painter().circle_filled(r.center(), 5.0, color);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                let title = RichText::new(title).strong();
                                ui.add(egui::Label::new(title).truncate());
                                ui.label(RichText::new(detail).small().color(pal::muted()));
                            });
                        });
                    });
                });
            if ui.ctx().input(|i| i.viewport().close_requested()) {
                screen.act(Action::Stop);
            }
        });
    }

    fn viewer(&mut self, ctx: &egui::Context, name: &str, paused: bool, control: ControlState) {
        let screen = self.engine.screen.clone();
        let state = &mut self.screen;
        let builder = egui::ViewportBuilder::default()
            .with_title(format!("{name}'s screen"))
            .with_inner_size([1120.0, 760.0])
            .with_min_inner_size([480.0, 320.0]);
        let id = egui::ViewportId::from_hash_of("shared-screen");
        ctx.show_viewport_immediate(id, builder, |ui, _| {
            egui::Panel::top("screen-tools")
                .frame(
                    Frame::new()
                        .fill(pal::bg2())
                        .inner_margin(Margin::symmetric(14, 8)),
                )
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("{name}'s screen")).strong());
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if danger(ui, "Stop watching") {
                                screen.act(Action::Stop);
                            }
                            match control {
                                ControlState::None => {
                                    if secondary(ui, "Ask for control") {
                                        screen.act(Action::WantControl(true));
                                    }
                                }
                                ControlState::Requested => {
                                    if secondary(ui, "Cancel") {
                                        screen.act(Action::WantControl(false));
                                    }
                                    ui.label(
                                        RichText::new("Waiting for their OK…").color(pal::muted()),
                                    );
                                }
                                ControlState::Granted => {
                                    if secondary(ui, "Give control back") {
                                        screen.act(Action::WantControl(false));
                                    }
                                    ui.label(RichText::new("You have control").color(pal::ok()));
                                }
                            }
                        });
                    });
                });
            egui::CentralPanel::default()
                .frame(Frame::new().fill(Color32::BLACK))
                .show(ui, |ui| {
                    let area = ui.max_rect();
                    if let Some((_, texture)) = &state.texture {
                        let rect = fit(area, texture.resolution_vec2());
                        let uv = egui::Rect::from_min_max(egui::pos2(0., 0.), egui::pos2(1., 1.));
                        let tint = if paused {
                            Color32::GRAY
                        } else {
                            Color32::WHITE
                        };
                        ui.painter().image(texture.id(), rect, uv, tint);
                        if control == ControlState::Granted && !paused {
                            let events = ui.ctx().input(|i| i.events.clone());
                            for input in inputs(&events, rect, &mut state.wheel) {
                                screen.act(Action::Input(input));
                            }
                        }
                    }
                    let text = match (paused, &state.texture) {
                        (true, None) => "Connecting directly…",
                        (true, Some(_)) => "Paused until there's a direct connection again",
                        (false, None) => "Waiting for the picture…",
                        (false, Some(_)) => return,
                    };
                    let font = FontId::proportional(20.0);
                    let galley = ui.painter().layout_no_wrap(text.into(), font, pal::text());
                    let at = Align2::CENTER_CENTER.anchor_size(area.center(), galley.size());
                    ui.painter().rect_filled(at.expand(14.0), 10.0, pal::bg2());
                    ui.painter().galley(at.min, galley, pal::text());
                });
            if ui.ctx().input(|i| i.viewport().close_requested()) {
                screen.act(Action::Stop);
            }
        });
    }
}

/// Developer tool: SWARMSHARE_DEV_SHARE=<ID> shares the screen once online,
/// SWARMSHARE_DEV_WATCH=1 accepts, and =control also asks for control and types; the sharer
/// allows that with SWARMSHARE_DEV_ALLOW=1. With SWARMSHARE_DEV_TEST_SCREEN=1 the picture is
/// a test pattern and nothing is really clicked or typed.
#[cfg(feature = "dev-screenshot")]
impl App {
    pub(super) fn dev_screen(&mut self, ctx: &egui::Context) {
        let set = |name| std::env::var(name).ok();
        ctx.set_embed_viewports(set("SWARMSHARE_DEV_EMBED").is_some());
        let screen = self.engine.screen.clone();
        match screen.view() {
            View::Idle => {
                let snap = self.engine.snapshot();
                if let Some(id) = set("SWARMSHARE_DEV_SHARE")
                    && !self.shot.shared
                {
                    self.shot.shared = snap.status == Status::Online
                        && snap.mutual_contacts().any(|c| c.device_id == id);
                    if self.shot.shared {
                        self.engine.send(Command::ShareScreen(id));
                    }
                }
            }
            View::Invited(_) if set("SWARMSHARE_DEV_WATCH").is_some() => {
                screen.act(Action::Answer(true));
            }
            View::Watching {
                control,
                picture: Some((n, _)),
                ..
            } if set("SWARMSHARE_DEV_WATCH").as_deref() == Some("control") => {
                if n > 20 && control == ControlState::None && !self.shot.asked {
                    self.shot.asked = true;
                    screen.act(Action::WantControl(true));
                }
                if control == ControlState::Granted && !self.shot.typed {
                    self.shot.typed = true;
                    screen.act(Action::Input(Input::Move { x: 0.25, y: 0.75 }));
                    screen.act(Action::Input(Input::Text("hello from the viewer".into())));
                }
            }
            View::Sharing {
                control: ControlState::Requested,
                ..
            } if set("SWARMSHARE_DEV_ALLOW").is_some() => {
                screen.act(Action::AllowControl(true));
            }
            _ => {}
        }
    }
}

/// The largest centered rectangle in `area` with the picture's shape.
fn fit(area: egui::Rect, picture: egui::Vec2) -> egui::Rect {
    let scale = (area.width() / picture.x).min(area.height() / picture.y);
    egui::Rect::from_center_size(area.center(), picture * scale)
}

/// Turns what happened in the viewer's window into input for the shared computer.
fn inputs(events: &[egui::Event], rect: egui::Rect, wheel: &mut egui::Vec2) -> Vec<Input> {
    let spot = |p: egui::Pos2| {
        rect.contains(p).then(|| {
            (
                ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0),
                ((p.y - rect.top()) / rect.height()).clamp(0.0, 1.0),
            )
        })
    };
    let mut out: Vec<Input> = Vec::new();
    let shortcut = |c| Input::Key {
        key: Key::Char(c),
        modifiers: Modifiers {
            command: true,
            ..Modifiers::default()
        },
    };
    for event in events {
        match event {
            egui::Event::PointerMoved(p) => {
                if let Some((x, y)) = spot(*p) {
                    if matches!(out.last(), Some(Input::Move { .. })) {
                        out.pop();
                    }
                    out.push(Input::Move { x, y });
                }
            }
            egui::Event::PointerButton {
                pos,
                button,
                pressed,
                ..
            } => {
                let button = match button {
                    egui::PointerButton::Primary => MouseButton::Left,
                    egui::PointerButton::Secondary => MouseButton::Right,
                    egui::PointerButton::Middle => MouseButton::Middle,
                    _ => continue,
                };
                // Let go even outside the picture, or a drag would never end.
                let at = if *pressed {
                    spot(*pos)
                } else {
                    spot(rect.clamp(*pos))
                };
                if let Some((x, y)) = at {
                    out.push(Input::Button {
                        button,
                        pressed: *pressed,
                        x,
                        y,
                    });
                }
            }
            egui::Event::MouseWheel { unit, delta, .. } => {
                *wheel += match unit {
                    egui::MouseWheelUnit::Point => *delta / 20.0,
                    egui::MouseWheelUnit::Line => *delta,
                    egui::MouseWheelUnit::Page => *delta * 10.0,
                };
                let whole = vec2(wheel.x.trunc(), wheel.y.trunc());
                *wheel -= whole;
                if whole != egui::Vec2::ZERO {
                    out.push(Input::Scroll {
                        dx: -whole.x.clamp(-100., 100.) as i16,
                        dy: -whole.y.clamp(-100., 100.) as i16,
                    });
                }
            }
            egui::Event::Text(t) => {
                let clean: String = t.chars().filter(|c| !c.is_control()).collect();
                let mut part = String::new();
                for c in clean.chars() {
                    if part.len() + c.len_utf8() > MAX_TEXT {
                        out.push(Input::Text(std::mem::take(&mut part)));
                    }
                    part.push(c);
                }
                if !part.is_empty() {
                    out.push(Input::Text(part));
                }
            }
            // egui reports these shortcuts as actions. What's on this computer's clipboard
            // stays here: the keys act on the shared computer's own clipboard.
            egui::Event::Copy => out.push(shortcut('c')),
            egui::Event::Cut => out.push(shortcut('x')),
            egui::Event::Paste(_) => out.push(shortcut('v')),
            egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => {
                if let Some(key) = shared_key(*key, *modifiers) {
                    out.push(Input::Key {
                        key,
                        modifiers: Modifiers {
                            command: modifiers.command,
                            ctrl: cfg!(target_os = "macos") && modifiers.ctrl,
                            alt: modifiers.alt,
                            shift: modifiers.shift,
                        },
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// The key to press, unless it types something: that arrives as text.
fn shared_key(key: egui::Key, modifiers: egui::Modifiers) -> Option<Key> {
    use egui::Key as K;
    // On a Mac, Option types special characters.
    let combined =
        modifiers.command || modifiers.ctrl || (modifiers.alt && !cfg!(target_os = "macos"));
    Some(match key {
        K::Enter => Key::Enter,
        K::Tab => Key::Tab,
        K::Backspace => Key::Backspace,
        K::Delete => Key::Delete,
        K::Escape => Key::Escape,
        K::ArrowUp => Key::Up,
        K::ArrowDown => Key::Down,
        K::ArrowLeft => Key::Left,
        K::ArrowRight => Key::Right,
        K::Home => Key::Home,
        K::End => Key::End,
        K::PageUp => Key::PageUp,
        K::PageDown => Key::PageDown,
        K::Space if combined => Key::Space,
        _ => {
            let name = key.symbol_or_name();
            if let Some(n) = name.strip_prefix('F').and_then(|n| n.parse().ok()) {
                return (1..=12).contains(&n).then_some(Key::Function(n));
            }
            let mut chars = name.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if combined => Key::Char(c.to_ascii_lowercase()),
                _ => return None,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECT: egui::Rect = egui::Rect {
        min: egui::pos2(100.0, 50.0),
        max: egui::pos2(300.0, 150.0),
    };

    fn run(events: &[egui::Event]) -> Vec<Input> {
        let out = inputs(events, RECT, &mut egui::Vec2::ZERO.clone());
        for i in &out {
            i.validate().unwrap();
        }
        out
    }

    fn key(key: egui::Key, modifiers: egui::Modifiers, pressed: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn mouse_positions_are_relative_and_stay_inside() {
        let moved = |x, y| egui::Event::PointerMoved(egui::pos2(x, y));
        // Only the last of several moves counts; outside the picture is ignored.
        assert_eq!(
            run(&[moved(110.0, 60.0), moved(200.0, 100.0), moved(5.0, 5.0)]),
            [Input::Move { x: 0.5, y: 0.5 }]
        );
        let button = |x, pressed| egui::Event::PointerButton {
            pos: egui::pos2(x, 100.0),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        assert!(run(&[button(20.0, true)]).is_empty());
        assert!(matches!(
            run(&[button(900.0, false)])[..],
            [Input::Button {
                pressed: false,
                x: 1.0,
                ..
            }]
        ));
    }

    #[test]
    fn typing_is_sent_once() {
        // A letter arrives as a key press and as text.
        assert_eq!(
            run(&[
                key(egui::Key::A, egui::Modifiers::NONE, true),
                egui::Event::Text("a".into()),
                key(egui::Key::A, egui::Modifiers::NONE, false),
            ]),
            [Input::Text("a".into())]
        );
        assert_eq!(
            run(&[key(egui::Key::Enter, egui::Modifiers::NONE, true)]),
            [Input::Key {
                key: Key::Enter,
                modifiers: Modifiers::default()
            }]
        );
        let long = run(&[egui::Event::Text("é".repeat(300))]);
        assert_eq!(long.len(), 3);
    }

    #[test]
    fn shortcuts_are_keys_and_the_clipboard_stays_private() {
        assert!(matches!(
            run(&[key(egui::Key::S, egui::Modifiers::COMMAND, true)])[..],
            [Input::Key {
                key: Key::Char('s'),
                modifiers: Modifiers { command: true, .. }
            }]
        ));
        let pasted = run(&[egui::Event::Paste("my secret".into())]);
        assert!(matches!(
            pasted[..],
            [Input::Key {
                key: Key::Char('v'),
                ..
            }]
        ));
        assert!(!format!("{pasted:?}").contains("secret"));
        assert!(matches!(
            run(&[key(egui::Key::F5, egui::Modifiers::NONE, true)])[..],
            [Input::Key {
                key: Key::Function(5),
                ..
            }]
        ));
    }
}
