//! The Chats page: conversations on the left, the open one on the right.

use std::collections::HashMap;

use chrono::{DateTime, Local, TimeZone};

use super::*;
use crate::chat::{ConversationView, MessageView, Tick};

/// This device's bubbles.
const MINE: Color32 = Color32::from_rgb(0x12, 0x3a, 0x45);
const LIST_WIDTH: f32 = 300.0;

#[derive(Default)]
pub struct ChatsUi {
    pub open: Option<ConversationId>,
    drafts: HashMap<ConversationId, String>,
    /// Picking a contact for a new chat.
    picking: bool,
    /// Asking before deleting the open chat.
    confirm_delete: bool,
    error: Option<String>,
}

fn local(ms: u64) -> Option<DateTime<Local>> {
    Local.timestamp_millis_opt(i64::try_from(ms).ok()?).single()
}

/// "14:05".
fn clock(ms: u64) -> String {
    local(ms).map_or_else(String::new, |t| t.format("%H:%M").to_string())
}

/// For the list: the time today, "Yesterday", the weekday this week, else the date.
fn when(ms: u64) -> String {
    let (Some(t), now) = (local(ms), Local::now()) else {
        return String::new();
    };
    let days = (now.date_naive() - t.date_naive()).num_days();
    match days {
        ..=0 => t.format("%H:%M").to_string(),
        1 => "Yesterday".into(),
        2..=6 => t.format("%A").to_string(),
        _ => t.format("%-d %b %Y").to_string(),
    }
}

/// Between messages from different days.
fn day(ms: u64) -> String {
    let (Some(t), now) = (local(ms), Local::now()) else {
        return String::new();
    };
    match (now.date_naive() - t.date_naive()).num_days() {
        ..=0 => "Today".into(),
        1 => "Yesterday".into(),
        2..=6 => t.format("%A").to_string(),
        _ => t.format("%A, %-d %B %Y").to_string(),
    }
}

/// The contact's name as this device knows it.
pub fn peer_name(snap: &Snapshot, peer: &PublicKey) -> String {
    snap.contacts
        .iter()
        .find(|c| c.endpoint_id.as_ref() == Some(peer))
        .map_or_else(
            || peer.fmt_short().to_string(),
            |c| snap.book.label(c).to_owned(),
        )
}

fn peer_contact<'a>(snap: &'a Snapshot, peer: &PublicKey) -> Option<&'a Contact> {
    snap.contacts
        .iter()
        .find(|c| c.endpoint_id.as_ref() == Some(peer))
}

/// A round initial with an "online" dot.
fn avatar(ui: &mut Ui, name: &str, online: bool, size: f32) {
    let (r, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    let initial = name
        .chars()
        .next()
        .unwrap_or('?')
        .to_uppercase()
        .to_string();
    ui.painter()
        .circle_filled(r.center(), size / 2.0, SURFACE_HI);
    ui.painter().text(
        r.center(),
        Align2::CENTER_CENTER,
        initial,
        FontId::proportional(size * 0.45),
        VIOLET,
    );
    if online {
        let dot = r.right_bottom() - vec2(size * 0.14, size * 0.14);
        ui.painter().circle_filled(dot, size * 0.17, BG2);
        ui.painter().circle_filled(dot, size * 0.12, OK);
    }
}

/// Waiting: a small clock. Delivered: two ticks. Read: two cyan ticks.
fn tick(ui: &mut Ui, t: Tick) {
    let (r, _) = ui.allocate_exact_size(vec2(18.0, 12.0), Sense::hover());
    let p = ui.painter();
    match t {
        Tick::Waiting => {
            let c = r.center();
            let s = Stroke::new(1.2, FAINT);
            p.circle_stroke(c, 4.5, s);
            p.line_segment([c, c + vec2(0.0, -3.0)], s);
            p.line_segment([c, c + vec2(2.2, 0.0)], s);
        }
        Tick::Delivered | Tick::Read => {
            let color = if t == Tick::Read { CYAN } else { FAINT };
            let s = Stroke::new(1.5, color);
            for dx in [0.0, 5.0] {
                let o = r.left_center() + vec2(1.0 + dx, 0.0);
                p.line_segment([o + vec2(0.0, 0.5), o + vec2(3.0, 3.5)], s);
                p.line_segment([o + vec2(3.0, 3.5), o + vec2(9.0, -3.5)], s);
            }
        }
    }
}

impl App {
    pub(super) fn chats_page(&mut self, ui: &mut Ui, snap: &Snapshot) {
        let conversations = self.engine.chats.conversations();
        if let Some(open) = self.chats.open
            && !conversations.iter().any(|c| c.id == open)
        {
            self.chats.open = None;
        }
        egui::Panel::left("chat-list")
            .exact_size(LIST_WIDTH)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin {
                        left: 0,
                        right: 16,
                        top: 0,
                        bottom: 0,
                    })
                    .stroke(Stroke::NONE),
            )
            .show(ui, |ui| self.chat_list(ui, snap, &conversations));
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG))
            .show(ui, |ui| match self.chats.open {
                Some(id) => {
                    if let Some(c) = conversations.iter().find(|c| c.id == id) {
                        self.conversation(ui, snap, c);
                    }
                }
                None => {
                    ui.add_space(80.0);
                    empty_state(
                        ui,
                        "Chat with your contacts",
                        "Pick a chat, or start one with New chat. Messages go straight from \
                         device to device: no server keeps them.",
                    );
                }
            });
    }

    fn chat_list(&mut self, ui: &mut Ui, snap: &Snapshot, conversations: &[ConversationView]) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Chats").size(26.0).strong().color(TEXT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = if self.chats.picking {
                    "Cancel"
                } else {
                    "New chat"
                };
                if secondary(ui, label) {
                    self.chats.picking = !self.chats.picking;
                }
            });
        });
        ui.add_space(10.0);
        if let Some(e) = &self.chats.error {
            ui.label(RichText::new(e).small().color(ERR));
        }
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.chats.picking {
                    self.contact_picker(ui, snap);
                    return;
                }
                if conversations.is_empty() {
                    ui.label(RichText::new("No chats yet. Start one with New chat.").color(MUTED));
                }
                for c in conversations {
                    self.chat_row(ui, snap, c);
                }
            });
    }

    fn contact_picker(&mut self, ui: &mut Ui, snap: &Snapshot) {
        let mut mutual: Vec<&Contact> = snap.mutual_contacts().collect();
        mutual.sort_by_key(|c| snap.book.label(c).to_lowercase());
        if mutual.is_empty() {
            ui.label(
                RichText::new(
                    "Add a contact first: you can chat once you've both added each other.",
                )
                .color(MUTED),
            );
        }
        for c in mutual {
            let Some(peer) = c.endpoint_id else { continue };
            let name = snap.book.label(c).to_owned();
            let clicked = self.list_row(ui, false, |ui| {
                avatar(ui, &name, crate::engine::online(c), 36.0);
                ui.label(RichText::new(&name).strong().color(TEXT));
            });
            if clicked {
                self.open_chat(peer);
            }
        }
    }

    /// Opens (or starts) the chat with a contact.
    pub(super) fn open_chat(&mut self, peer: PublicKey) {
        match self.engine.chats.direct(peer) {
            Ok(id) => {
                self.chats.open = Some(id);
                self.chats.picking = false;
                self.chats.error = None;
                self.page = Page::Chats;
            }
            Err(e) => self.chats.error = Some(format!("{e:#}")),
        }
    }

    /// A clickable row; true when clicked.
    fn list_row(&mut self, ui: &mut Ui, selected: bool, add: impl FnOnce(&mut Ui)) -> bool {
        let r = Frame::new()
            .fill(if selected {
                SURFACE_HI
            } else {
                Color32::TRANSPARENT
            })
            .corner_radius(10)
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(add);
            })
            .response;
        let r = ui.interact(r.rect, r.id.with("row"), Sense::click());
        if r.hovered() && !selected {
            ui.painter()
                .rect_filled(r.rect, 10, Color32::from_white_alpha(6));
        }
        r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
    }

    fn chat_row(&mut self, ui: &mut Ui, snap: &Snapshot, c: &ConversationView) {
        let name = peer_name(snap, &c.peer);
        let online = peer_contact(snap, &c.peer).is_some_and(crate::engine::online);
        let selected = self.chats.open == Some(c.id);
        let clicked = self.list_row(ui, selected, |ui| {
            avatar(ui, &name, online, 40.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&name).strong().color(TEXT));
                    if let Some((_, at, _)) = &c.last {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let color = if c.unread > 0 { CYAN } else { FAINT };
                            ui.label(RichText::new(when(*at)).small().color(color));
                        });
                    }
                });
                ui.horizontal(|ui| {
                    let text = match &c.last {
                        Some((t, _, true)) => format!("You: {t}"),
                        Some((t, _, false)) => t.clone(),
                        None => "No messages yet".into(),
                    };
                    let width = ui.available_width() - if c.unread > 0 { 34.0 } else { 0.0 };
                    ui.allocate_ui_with_layout(
                        vec2(width.max(40.0), 18.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.add(egui::Label::new(RichText::new(text).color(MUTED)).truncate());
                        },
                    );
                    if c.unread > 0 {
                        let (r, _) = ui.allocate_exact_size(vec2(24.0, 18.0), Sense::hover());
                        ui.painter().rect_filled(r, 9, CYAN);
                        ui.painter().text(
                            r.center(),
                            Align2::CENTER_CENTER,
                            c.unread.min(99).to_string(),
                            FontId::proportional(11.5),
                            ON_ACCENT,
                        );
                    }
                });
            });
        });
        if clicked {
            self.chats.open = Some(c.id);
            self.chats.confirm_delete = false;
        }
    }

    fn conversation(&mut self, ui: &mut Ui, snap: &Snapshot, c: &ConversationView) {
        let name = peer_name(snap, &c.peer);
        let contact = peer_contact(snap, &c.peer);
        let online = contact.is_some_and(crate::engine::online);
        // Header.
        Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(14)
            .inner_margin(Margin::symmetric(16, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    avatar(ui, &name, online, 38.0);
                    ui.vertical(|ui| {
                        ui.label(RichText::new(&name).strong().color(TEXT));
                        let status = match contact {
                            None => "Not a contact any more: messages can't be delivered".into(),
                            Some(c) => super::presence(c).unwrap_or_default(),
                        };
                        let color = if online { OK } else { FAINT };
                        ui.label(RichText::new(status).small().color(color));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.chats.confirm_delete {
                            if danger(ui, "Delete for good") {
                                if let Err(e) = self.engine.chats.delete(c.id) {
                                    self.chats.error = Some(format!("{e:#}"));
                                }
                                self.chats.open = None;
                                self.chats.confirm_delete = false;
                            }
                            if secondary(ui, "Keep") {
                                self.chats.confirm_delete = false;
                            }
                            ui.label(
                                RichText::new("Deletes this chat from this device only.")
                                    .small()
                                    .color(MUTED),
                            );
                        } else if secondary(ui, "Delete chat") {
                            self.chats.confirm_delete = true;
                        }
                    });
                });
            });
        ui.add_space(8.0);
        // Composer at the bottom, messages above it.
        egui::Panel::bottom("composer")
            .show_separator_line(false)
            .frame(Frame::new().fill(BG).inner_margin(Margin::symmetric(0, 8)))
            .show(ui, |ui| self.composer(ui, c.id, contact.is_some()));
        let messages = self.engine.chats.messages(c.id);
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        if messages.is_empty() {
                            ui.add_space(30.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "Say hello to {name}. Messages go straight to their \
                                         device, and wait on yours while they're offline."
                                    ))
                                    .color(MUTED),
                                );
                            });
                        }
                        let mut last_day = String::new();
                        for m in &messages {
                            let d = day(m.sent_at);
                            if d != last_day {
                                day_label(ui, &d);
                                last_day = d;
                            }
                            bubble(ui, m);
                        }
                        ui.add_space(4.0);
                    });
            });
        // Seen: only while the window is in front.
        let in_front = !self.hidden && ui.ctx().input(|i| i.viewport().focused != Some(false));
        if in_front && c.unread > 0 {
            self.engine.chats.mark_read(c.id);
        }
    }

    fn composer(&mut self, ui: &mut Ui, id: ConversationId, can_send: bool) {
        let edit_id = egui::Id::unique(("composer", id));
        let focused = ui.memory(|m| m.has_focus(edit_id));
        // Enter sends; Shift+Enter starts a new line.
        let enter =
            focused && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
        let mut send = enter;
        ui.with_layout(Layout::right_to_left(Align::Max), |ui| {
            if primary(ui, "Send", can_send) {
                send = true;
            }
            let draft = self.chats.drafts.entry(id).or_default();
            ui.add(
                egui::TextEdit::multiline(draft)
                    .id(edit_id)
                    .hint_text("Message")
                    .desired_rows(1)
                    .desired_width(ui.available_width())
                    .char_limit(swarmshare_proto::chat::MAX_TEXT)
                    .margin(Margin::symmetric(12, 10)),
            );
        });
        let text = self.chats.drafts.get(&id).cloned().unwrap_or_default();
        if send && can_send && !text.trim().is_empty() {
            match self.engine.chats.send_text(id, &text) {
                Ok(()) => {
                    self.chats.drafts.remove(&id);
                    self.chats.error = None;
                }
                Err(e) => self.chats.error = Some(format!("{e:#}")),
            }
            ui.memory_mut(|m| m.request_focus(edit_id));
        }
    }
}

/// "Today", "Yesterday", ... in a small pill across the middle.
fn day_label(ui: &mut Ui, text: &str) {
    ui.add_space(6.0);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), FontId::proportional(12.0), MUTED);
    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
    let pill = egui::Rect::from_center_size(row.center(), galley.size() + vec2(20.0, 6.0));
    ui.painter().rect_filled(pill, 8, SURFACE);
    ui.painter()
        .galley(pill.center() - galley.size() / 2.0, galley, MUTED);
    ui.add_space(6.0);
}

fn bubble(ui: &mut Ui, m: &MessageView) {
    let max = (ui.available_width() * 0.72).min(560.0);
    let layout = if m.mine {
        Layout::right_to_left(Align::TOP)
    } else {
        Layout::left_to_right(Align::TOP)
    };
    ui.with_layout(layout, |ui| {
        Frame::new()
            .fill(if m.mine { MINE } else { SURFACE_HI })
            .corner_radius(12)
            .inner_margin(Margin::symmetric(12, 7))
            .show(ui, |ui| {
                ui.set_max_width(max);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    match &m.text {
                        Some(t) => ui.add(
                            egui::Label::new(RichText::new(t).color(TEXT).size(15.0))
                                .wrap()
                                .selectable(true),
                        ),
                        None => ui.label(
                            RichText::new("This message needs a newer SwarmShare.")
                                .italics()
                                .color(MUTED),
                        ),
                    };
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(clock(m.sent_at)).size(11.0).color(FAINT));
                        if m.mine {
                            tick(ui, m.tick);
                        }
                    });
                });
            });
    });
    ui.add_space(4.0);
}
