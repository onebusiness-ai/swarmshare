//! Snapshot in chats: the window steps aside, the screen is captured, and the user drags and
//! resizes a frame over the picture to pick the part to send.

use std::sync::{Arc, mpsc};

use egui::{Pos2, Rect, pos2};

use super::*;
use crate::snapshot::{self, Shot};

/// How long the window takes to get out of the way before the picture is taken.
const STEP_ASIDE: std::time::Duration = std::time::Duration::from_millis(600);
/// Grab distance for the frame's edges and corners, in points.
const GRAB: f32 = 10.0;
/// Smallest selection, in pixels of the picture.
const MIN: f32 = 16.0;

pub enum Snap {
    Waiting {
        conversation: ConversationId,
        result: mpsc::Receiver<anyhow::Result<Shot>>,
    },
    Cropping(Box<Crop>),
}

pub struct Crop {
    conversation: ConversationId,
    shot: Arc<Shot>,
    texture: egui::TextureHandle,
    /// In pixels of the picture.
    sel: Rect,
    drag: Option<Drag>,
    caption: String,
    error: Option<String>,
}

#[derive(Clone, Copy)]
enum Drag {
    /// Moving the whole frame; the press point and the frame then.
    Move(Pos2, Rect),
    /// Resizing: which sides move (left, top, right, bottom).
    Resize([bool; 4]),
    /// Drawing a new frame from this corner.
    New(Pos2),
}

impl App {
    /// Steps the window aside and captures the screen for a chat.
    pub(super) fn start_snapshot(&mut self, ctx: &egui::Context, conversation: ConversationId) {
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        let spawned = std::thread::Builder::new()
            .name("snapshot".into())
            .spawn(move || {
                std::thread::sleep(STEP_ASIDE);
                let _ = tx.send(snapshot::capture());
                wake.request_repaint();
            });
        match spawned {
            Ok(_) => {
                self.snap = Some(Snap::Waiting {
                    conversation,
                    result: rx,
                });
            }
            Err(e) => {
                show_window(ctx);
                self.chats_error(format!("Couldn't take a snapshot: {e}"));
            }
        }
    }

    /// Called every frame, also while the window is away: brings it back with the picture.
    pub(super) fn poll_snapshot(&mut self, ctx: &egui::Context) {
        let Some(Snap::Waiting {
            conversation,
            result,
        }) = &self.snap
        else {
            return;
        };
        let conversation = *conversation;
        let r = match result.try_recv() {
            Ok(r) => r,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!("the capture stopped")),
        };
        show_window(ctx);
        self.snap = match r {
            Ok(shot) => {
                let image =
                    egui::ColorImage::from_rgba_unmultiplied([shot.width, shot.height], &shot.rgba);
                let texture = ctx.load_texture("snapshot", image, egui::TextureOptions::LINEAR);
                // Start with the middle of the screen picked.
                let (w, h) = (shot.width as f32, shot.height as f32);
                let sel = Rect::from_min_max(pos2(w * 0.2, h * 0.2), pos2(w * 0.8, h * 0.8));
                Some(Snap::Cropping(Box::new(Crop {
                    conversation,
                    shot: Arc::new(shot),
                    texture,
                    sel,
                    drag: None,
                    caption: String::new(),
                    error: None,
                })))
            }
            Err(e) => {
                self.chats_error(format!("{e:#}"));
                None
            }
        };
    }

    /// The crop editor, over everything.
    pub(super) fn snapshot_window(&mut self, ctx: &egui::Context) {
        let Some(Snap::Cropping(crop)) = &mut self.snap else {
            return;
        };
        let mut done: Option<bool> = None;
        let screen = ctx.content_rect();
        egui::Modal::new(egui::Id::unique("snapshot-crop"))
            .backdrop_color(Color32::from_black_alpha(200))
            .frame(
                Frame::new()
                    .fill(pal::bg2())
                    .stroke(Stroke::new(1.0, pal::line()))
                    .corner_radius(14)
                    .inner_margin(Margin::same(18)),
            )
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("Snapshot")
                        .size(20.0)
                        .strong()
                        .color(pal::text()),
                );
                ui.label(
                    RichText::new(
                        "Drag the frame to move it, its edges or corners to resize it, or drag \
                         anywhere else to draw a new one. Only the part inside is sent.",
                    )
                    .small()
                    .color(pal::muted()),
                );
                ui.add_space(8.0);
                let max =
                    vec2(screen.width() - 120.0, screen.height() - 260.0).max(vec2(200.0, 120.0));
                let full = vec2(crop.shot.width as f32, crop.shot.height as f32);
                let scale = (max.x / full.x).min(max.y / full.y).min(1.0);
                let (area, resp) = ui.allocate_exact_size(full * scale, Sense::drag());
                crop.edit(ui, area, scale, &resp);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let (w, h) = (crop.sel.width().round(), crop.sel.height().round());
                    ui.label(
                        RichText::new(format!("{w} × {h}"))
                            .small()
                            .color(pal::muted()),
                    );
                    if secondary(ui, "Whole screen") {
                        crop.sel = Rect::from_min_size(Pos2::ZERO, full);
                    }
                });
                ui.add(
                    egui::TextEdit::singleline(&mut crop.caption)
                        .hint_text("Add a caption (optional)")
                        .desired_width(ui.available_width()),
                );
                if let Some(e) = &crop.error {
                    ui.label(RichText::new(e).small().color(pal::err()));
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if primary(ui, "Send", true) {
                        done = Some(true);
                    }
                    if secondary(ui, "Cancel") || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        done = Some(false);
                    }
                });
            });
        match done {
            Some(true) => self.send_snapshot(),
            Some(false) => self.snap = None,
            None => {}
        }
    }

    fn send_snapshot(&mut self) {
        let Some(Snap::Cropping(crop)) = &mut self.snap else {
            return;
        };
        let s = crop.sel;
        let rect = (
            s.min.x.round().max(0.0) as usize,
            s.min.y.round().max(0.0) as usize,
            s.width().round() as usize,
            s.height().round() as usize,
        );
        let rect = (
            rect.0,
            rect.1,
            rect.2.min(crop.shot.width - rect.0),
            rect.3.min(crop.shot.height - rect.1),
        );
        let dir = self
            .data_dir
            .clone()
            .unwrap_or_else(std::env::temp_dir)
            .join("snapshots");
        match snapshot::save_crop(&crop.shot, rect, &dir) {
            Ok(path) => {
                let (id, caption) = (crop.conversation, std::mem::take(&mut crop.caption));
                self.snap = None;
                if !caption.trim().is_empty() {
                    self.set_draft(id, caption);
                }
                self.attach(id, vec![path]);
            }
            Err(e) => crop.error = Some(format!("{e:#}")),
        }
    }
}

impl Crop {
    fn edit(&mut self, ui: &mut Ui, area: Rect, scale: f32, resp: &egui::Response) {
        let full = Rect::from_min_size(
            Pos2::ZERO,
            vec2(self.shot.width as f32, self.shot.height as f32),
        );
        let to_screen = |p: Pos2| area.min + p.to_vec2() * scale;
        let to_pixels = |p: Pos2| {
            let v = (p - area.min) / scale;
            pos2(v.x.clamp(0.0, full.max.x), v.y.clamp(0.0, full.max.y))
        };
        let on_screen = Rect::from_min_max(to_screen(self.sel.min), to_screen(self.sel.max));

        if resp.drag_started()
            && let Some(p) = resp.interact_pointer_pos()
        {
            let near = |a: f32, b: f32| (a - b).abs() <= GRAB;
            let inside_y = p.y >= on_screen.min.y - GRAB && p.y <= on_screen.max.y + GRAB;
            let inside_x = p.x >= on_screen.min.x - GRAB && p.x <= on_screen.max.x + GRAB;
            let sides = [
                near(p.x, on_screen.min.x) && inside_y,
                near(p.y, on_screen.min.y) && inside_x,
                near(p.x, on_screen.max.x) && inside_y,
                near(p.y, on_screen.max.y) && inside_x,
            ];
            self.drag = Some(if sides.iter().any(|s| *s) {
                Drag::Resize(sides)
            } else if on_screen.contains(p) {
                Drag::Move(to_pixels(p), self.sel)
            } else {
                Drag::New(to_pixels(p))
            });
        }
        if let (Some(drag), Some(p)) = (self.drag, resp.interact_pointer_pos())
            && resp.dragged()
        {
            let at = to_pixels(p);
            match drag {
                Drag::Move(from, start) => {
                    let mut d = at - from;
                    d.x = d.x.clamp(-start.min.x, full.max.x - start.max.x);
                    d.y = d.y.clamp(-start.min.y, full.max.y - start.max.y);
                    self.sel = start.translate(d);
                }
                Drag::Resize([l, t, r, b]) => {
                    let s = &mut self.sel;
                    if l {
                        s.min.x = at.x.min(s.max.x - MIN);
                    }
                    if t {
                        s.min.y = at.y.min(s.max.y - MIN);
                    }
                    if r {
                        s.max.x = at.x.max(s.min.x + MIN);
                    }
                    if b {
                        s.max.y = at.y.max(s.min.y + MIN);
                    }
                    *s = s.intersect(full);
                }
                Drag::New(from) => {
                    let r = Rect::from_two_pos(from, at);
                    if r.width() >= MIN && r.height() >= MIN {
                        self.sel = r;
                    }
                }
            }
        }
        if resp.drag_stopped() {
            self.drag = None;
        }

        // Cursor: arrows on the edges, a hand inside.
        if let Some(p) = resp.hover_pos() {
            let on_screen = Rect::from_min_max(to_screen(self.sel.min), to_screen(self.sel.max));
            let near = |a: f32, b: f32| (a - b).abs() <= GRAB;
            let (l, r) = (near(p.x, on_screen.min.x), near(p.x, on_screen.max.x));
            let (t, b) = (near(p.y, on_screen.min.y), near(p.y, on_screen.max.y));
            let icon = match (l || r, t || b) {
                (true, true) if (l && t) || (r && b) => egui::CursorIcon::ResizeNwSe,
                (true, true) => egui::CursorIcon::ResizeNeSw,
                (true, false) => egui::CursorIcon::ResizeHorizontal,
                (false, true) => egui::CursorIcon::ResizeVertical,
                _ if on_screen.contains(p) => egui::CursorIcon::Grab,
                _ => egui::CursorIcon::Crosshair,
            };
            ui.ctx().set_cursor_icon(icon);
        }

        // The picture, darkened outside the frame.
        let p = ui.painter_at(area);
        p.image(
            self.texture.id(),
            area,
            Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        let sel = Rect::from_min_max(to_screen(self.sel.min), to_screen(self.sel.max));
        let shade = Color32::from_black_alpha(150);
        for r in [
            Rect::from_min_max(area.min, pos2(area.max.x, sel.min.y)),
            Rect::from_min_max(pos2(area.min.x, sel.max.y), area.max),
            Rect::from_min_max(pos2(area.min.x, sel.min.y), pos2(sel.min.x, sel.max.y)),
            Rect::from_min_max(pos2(sel.max.x, sel.min.y), pos2(area.max.x, sel.max.y)),
        ] {
            p.rect_filled(r, 0, shade);
        }
        p.rect_stroke(
            sel,
            0,
            Stroke::new(2.0, pal::cyan()),
            egui::StrokeKind::Outside,
        );
        for c in [
            sel.left_top(),
            sel.center_top(),
            sel.right_top(),
            sel.left_center(),
            sel.right_center(),
            sel.left_bottom(),
            sel.center_bottom(),
            sel.right_bottom(),
        ] {
            p.rect_filled(Rect::from_center_size(c, vec2(9.0, 9.0)), 2, pal::cyan());
        }
    }
}
