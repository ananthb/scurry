//! The settings pane.
//!
//! Edits the virtual desktop and writes it back to the dongle. Nothing is
//! stored locally: the layout is read from the dongle on open and pushed back
//! on save, so two controller machines cannot disagree about it.
//!
//! Runs as its own process, launched by the tray. See `tray.rs` for why.

use eframe::egui;
use scurry_ctl::config::{Config, ScreenConfig};
use scurry_proto::SlotStatus;

use crate::firmware::FirmwarePane;
use crate::status;

/// Logical snap distance (in virtual desktop units) when dragging a screen
/// near another screen's edge or corner.
const SNAP_THRESHOLD: i32 = 40;

pub fn run() -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([680.0, 620.0])
            .with_min_inner_size([520.0, 420.0])
            .with_title("Scurry"),
        ..Default::default()
    };
    eframe::run_native(
        "Scurry",
        options,
        Box::new(|_cc| Ok(Box::new(SettingsApp::new()))),
    )
    .map_err(|e| anyhow::anyhow!("settings window: {e}"))
}

/// Axis-aligned rectangle in virtual desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScreenRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl ScreenRect {
    fn from_config(s: &ScreenConfig) -> Self {
        Self {
            x: s.x,
            y: s.y,
            w: s.width,
            h: s.height,
        }
    }
}

/// True when two screen rectangles have a positive-area intersection.
/// Screens that merely touch along an edge or corner do not overlap.
fn rects_overlap(a: ScreenRect, b: ScreenRect) -> bool {
    if a.w <= 0 || a.h <= 0 || b.w <= 0 || b.h <= 0 {
        return false;
    }
    let ax1 = a.x as i64;
    let ay1 = a.y as i64;
    let ax2 = ax1 + a.w as i64;
    let ay2 = ay1 + a.h as i64;
    let bx1 = b.x as i64;
    let by1 = b.y as i64;
    let bx2 = bx1 + b.w as i64;
    let by2 = by1 + b.h as i64;
    ax1 < bx2 && ax2 > bx1 && ay1 < by2 && ay2 > by1
}

/// Snap a dragged rectangle's `(x, y)` to the nearest edge or corner of any
/// rectangle in `others` within `threshold` logical pixels.
fn snap_rect(moving: ScreenRect, others: &[ScreenRect], threshold: i32) -> (i32, i32) {
    if threshold <= 0 || others.is_empty() {
        return (moving.x, moving.y);
    }
    let limit = threshold as i64;
    let mx = moving.x as i64;
    let my = moving.y as i64;
    let mw = moving.w as i64;
    let mh = moving.h as i64;

    let mut best_x: Option<(i64, i64)> = None;
    let mut best_y: Option<(i64, i64)> = None;

    for other in others {
        let ox = other.x as i64;
        let oy = other.y as i64;
        let ow = other.w as i64;
        let oh = other.h as i64;

        // Flush side-by-side (left-to-right, right-to-left) and edge-aligned
        // (left-to-left, right-to-right).
        let x_candidates = [ox + ow, ox - mw, ox, ox + ow - mw];
        for c in x_candidates {
            let dist = (c - mx).abs();
            if dist <= limit && best_x.is_none_or(|(d, _)| dist < d) {
                best_x = Some((dist, c));
            }
        }

        // Flush stacked (top-to-bottom, bottom-to-top) and edge-aligned
        // (top-to-top, bottom-to-bottom).
        let y_candidates = [oy + oh, oy - mh, oy, oy + oh - mh];
        for c in y_candidates {
            let dist = (c - my).abs();
            if dist <= limit && best_y.is_none_or(|(d, _)| dist < d) {
                best_y = Some((dist, c));
            }
        }
    }

    let x = best_x
        .map(|(_, c)| c.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
        .unwrap_or(moving.x);
    let y = best_y
        .map(|(_, c)| c.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
        .unwrap_or(moving.y);
    (x, y)
}

fn overlapping_screens(screens: &[ScreenConfig]) -> Vec<bool> {
    let mut flags = vec![false; screens.len()];
    for i in 0..screens.len() {
        let a = ScreenRect::from_config(&screens[i]);
        for j in (i + 1)..screens.len() {
            let b = ScreenRect::from_config(&screens[j]);
            if rects_overlap(a, b) {
                flags[i] = true;
                flags[j] = true;
            }
        }
    }
    flags
}

fn layout_validation_error(screens: &[ScreenConfig], overlaps: &[bool]) -> Option<String> {
    if screens.is_empty() {
        return Some("Add at least one screen before saving.".into());
    }
    if !screens.iter().any(|s| s.node == 0) {
        return Some("Layout must include node 0 (this machine).".into());
    }
    if let Some(s) = screens.iter().find(|s| s.width <= 0 || s.height <= 0) {
        return Some(format!(
            "Screen {:?} must have positive width and height.",
            s.name
        ));
    }
    if overlaps.iter().any(|&o| o) {
        return Some(
            "Overlapping screens — drag or adjust coordinates so they do not overlap.".into(),
        );
    }
    None
}

fn is_screen_connected(screen: &ScreenConfig, slots: &[SlotStatus]) -> bool {
    if screen.node == 0 {
        return true;
    }
    if let Some(addr) = &screen.address {
        if let Ok(bda) = scurry_ctl::config::parse_bda(addr) {
            return slots.iter().any(|s| s.bda == bda && s.connected);
        }
        return false;
    }
    slots
        .iter()
        .any(|s| s.slot + 1 == screen.node && s.connected)
}

fn default_local_screen() -> ScreenConfig {
    let (width, height) = scurry_ctl::capture::local_desktop_rect()
        .map(|(_x, _y, w, h)| (w.max(1), h.max(1)))
        .unwrap_or((1920, 1080));
    ScreenConfig {
        name: "this machine".into(),
        node: 0,
        x: 0,
        y: 0,
        width,
        height,
        address: None,
        input: None,
    }
}

/// Active drag state on the visual layout canvas.
struct DragState {
    index: usize,
    start_pos: (i32, i32),
    accum_px: egui::Vec2,
    /// View transform frozen at drag start so auto-scaling does not fight
    /// pointer motion mid-drag.
    scale: f32,
    world_center: egui::Pos2,
}

/// Which pane the window is showing. Firmware updates and the desktop layout
/// have nothing to do with each other and want the whole width, so they are
/// tabs rather than two halves of one scroll.
#[derive(PartialEq, Eq, Clone, Copy)]
enum Tab {
    Layout,
    Firmware,
}

struct SettingsApp {
    tab: Tab,
    /// Which dongle this window is editing, shown in the tab bar. Asked once
    /// at startup; `None` when nothing is plugged in.
    identity: Option<scurry_proto::Identity>,
    firmware: FirmwarePane,
    /// The firmware tab has not been opened yet, so nothing has been asked of
    /// the dongle or of GitHub.
    firmware_unchecked: bool,
    screens: Vec<ScreenConfig>,
    /// Latest bonded/connected target list from `GET_STATUS`.
    slots: Vec<SlotStatus>,
    /// Index into `screens` currently selected on the canvas.
    selected: Option<usize>,
    drag: Option<DragState>,
    /// Result of the last load or save, shown inline. `Ok` messages are
    /// transient reassurance; `Err` messages are the whole reason this pane can
    /// be trusted, since the dongle validates independently.
    message: Option<Result<String, String>>,
}

impl SettingsApp {
    fn new() -> Self {
        let mut app = Self {
            tab: Tab::Layout,
            identity: status::load_identity().ok(),
            firmware: FirmwarePane::default(),
            firmware_unchecked: true,
            screens: Vec::new(),
            slots: Vec::new(),
            selected: None,
            drag: None,
            message: None,
        };
        app.load();
        app
    }

    fn refresh_status(&mut self) {
        if let Ok(slots) = status::load_status() {
            self.slots = slots;
        }
    }

    fn load(&mut self) {
        self.drag = None;
        self.refresh_status();
        match status::load_config() {
            Ok(cfg) if cfg.screens.is_empty() => {
                // Distinct from a successful load that happened to be empty:
                // the dongle stores nothing, or what it stored no longer
                // parses -- which is what a protocol change does to a layout
                // written by an older firmware. Seed node 0 from the local
                // display so the user starts with a usable canvas.
                self.screens = vec![default_local_screen()];
                self.selected = Some(0);
                self.message = Some(Err(
                    "The dongle has no layout stored. Adjust your screens and save.".to_string(),
                ));
            }
            Ok(cfg) => {
                let n = cfg.screens.len();
                self.screens = cfg.screens;
                self.selected = (!self.screens.is_empty()).then_some(0);
                self.message = Some(Ok(format!(
                    "Loaded {n} screen{}",
                    if n == 1 { "" } else { "s" }
                )));
            }
            Err(e) => self.message = Some(Err(format!("{e}"))),
        }
    }

    fn save(&mut self) {
        let cfg = Config {
            screens: self.screens.clone(),
        };
        match status::save_config(&cfg) {
            Ok(()) => self.message = Some(Ok("Saved to the dongle".into())),
            Err(e) => self.message = Some(Err(format!("{e}"))),
        }
    }

    fn canvas_ui(&mut self, ui: &mut egui::Ui, overlaps: &[bool]) {
        egui::Frame::canvas(ui.style())
            .rounding(egui::Rounding::same(6.0))
            .show(ui, |ui| {
                let desired = egui::vec2(ui.available_width(), 200.0);
                let (canvas_rect, response) =
                    ui.allocate_exact_size(desired, egui::Sense::click_and_drag());
                let painter = ui.painter_at(canvas_rect);

                if self.screens.is_empty() {
                    painter.text(
                        canvas_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "No screens configured — click \"Add screen\" below.",
                        egui::FontId::proportional(13.0),
                        ui.visuals().weak_text_color(),
                    );
                    return;
                }

                // Compute auto-fit transform, or reuse the frozen transform
                // captured at drag start so dragging never causes feedback
                // jitter.
                let (scale, world_center) = if let Some(drag) = &self.drag {
                    (drag.scale, drag.world_center)
                } else {
                    let mut min_x = i64::MAX;
                    let mut min_y = i64::MAX;
                    let mut max_x = i64::MIN;
                    let mut max_y = i64::MIN;
                    for s in &self.screens {
                        let x1 = s.x as i64;
                        let y1 = s.y as i64;
                        let x2 = x1 + s.width.max(1) as i64;
                        let y2 = y1 + s.height.max(1) as i64;
                        min_x = min_x.min(x1);
                        min_y = min_y.min(y1);
                        max_x = max_x.max(x2);
                        max_y = max_y.max(y2);
                    }
                    let world_w = (max_x - min_x).max(1) as f32;
                    let world_h = (max_y - min_y).max(1) as f32;
                    let pad = 28.0;
                    let avail_w = (canvas_rect.width() - pad * 2.0).max(1.0);
                    let avail_h = (canvas_rect.height() - pad * 2.0).max(1.0);
                    let scale = (avail_w / world_w).min(avail_h / world_h);
                    let center =
                        egui::pos2((min_x + max_x) as f32 * 0.5, (min_y + max_y) as f32 * 0.5);
                    (scale, center)
                };

                let to_canvas = |wx: i32, wy: i32, ww: i32, wh: i32| -> egui::Rect {
                    let cx = canvas_rect.center().x + (wx as f32 - world_center.x) * scale;
                    let cy = canvas_rect.center().y + (wy as f32 - world_center.y) * scale;
                    let cw = (ww.max(1) as f32 * scale).max(24.0);
                    let ch = (wh.max(1) as f32 * scale).max(20.0);
                    egui::Rect::from_min_size(egui::pos2(cx, cy), egui::vec2(cw, ch))
                };

                let screen_rects: Vec<egui::Rect> = self
                    .screens
                    .iter()
                    .map(|s| to_canvas(s.x, s.y, s.width, s.height))
                    .collect();

                // Handle selection and drag-start hit testing (top-most first).
                if response.clicked() || response.drag_started() {
                    if let Some(pos) = response.interact_pointer_pos() {
                        if let Some(hit) = screen_rects
                            .iter()
                            .enumerate()
                            .rev()
                            .find_map(|(i, r)| r.contains(pos).then_some(i))
                        {
                            self.selected = Some(hit);
                            if response.drag_started() && self.screens[hit].node != 0 {
                                self.drag = Some(DragState {
                                    index: hit,
                                    start_pos: (self.screens[hit].x, self.screens[hit].y),
                                    accum_px: egui::Vec2::ZERO,
                                    scale,
                                    world_center,
                                });
                            }
                        }
                    }
                }

                if response.dragged() {
                    if let Some(drag) = &mut self.drag {
                        if drag.index < self.screens.len() && drag.scale > 0.0 {
                            drag.accum_px += response.drag_delta();
                            let raw_x = drag
                                .start_pos
                                .0
                                .saturating_add((drag.accum_px.x / drag.scale).round() as i32);
                            let raw_y = drag
                                .start_pos
                                .1
                                .saturating_add((drag.accum_px.y / drag.scale).round() as i32);
                            let others: Vec<ScreenRect> = self
                                .screens
                                .iter()
                                .enumerate()
                                .filter(|(i, _)| *i != drag.index)
                                .map(|(_, s)| ScreenRect::from_config(s))
                                .collect();
                            let moving = ScreenRect {
                                x: raw_x,
                                y: raw_y,
                                w: self.screens[drag.index].width,
                                h: self.screens[drag.index].height,
                            };
                            let (sx, sy) = snap_rect(moving, &others, SNAP_THRESHOLD);
                            self.screens[drag.index].x = sx;
                            self.screens[drag.index].y = sy;
                        }
                    }
                }

                if response.drag_stopped() {
                    self.drag = None;
                }

                // Draw each screen rectangle.
                let rounding = egui::Rounding::same(5.0);
                for (i, screen) in self.screens.iter().enumerate() {
                    let rect = to_canvas(screen.x, screen.y, screen.width, screen.height);
                    let is_local = screen.node == 0;
                    let is_selected = self.selected == Some(i);
                    let is_overlap = overlaps.get(i).copied().unwrap_or(false);
                    let connected = is_screen_connected(screen, &self.slots);

                    let fill = if is_overlap {
                        egui::Color32::from_rgba_unmultiplied(0xe5, 0x53, 0x53, 80)
                    } else if is_local {
                        egui::Color32::from_rgba_unmultiplied(0x3a, 0x6b, 0x9c, 90)
                    } else if is_selected {
                        egui::Color32::from_rgba_unmultiplied(0x55, 0x65, 0x78, 110)
                    } else {
                        egui::Color32::from_rgba_unmultiplied(0x45, 0x4f, 0x5c, 85)
                    };

                    let stroke_color = if is_overlap {
                        egui::Color32::from_rgb(0xe5, 0x53, 0x53)
                    } else if is_selected {
                        ui.visuals().selection.stroke.color
                    } else if is_local {
                        egui::Color32::from_rgb(0x64, 0xa0, 0xd8)
                    } else {
                        ui.visuals().widgets.noninteractive.fg_stroke.color
                    };
                    let stroke_width: f32 = if is_selected || is_overlap { 2.0 } else { 1.0 };

                    painter.rect_filled(rect, rounding, fill);
                    painter.rect_stroke(
                        rect,
                        rounding,
                        egui::Stroke::new(stroke_width, stroke_color),
                    );

                    // Status indicator dot in the top-right corner.
                    let dot_center = egui::pos2(rect.right() - 9.0, rect.top() + 9.0);
                    if rect.width() >= 28.0 && rect.height() >= 24.0 {
                        let dot_color = if is_local {
                            egui::Color32::from_rgb(0x64, 0xa0, 0xd8)
                        } else if connected {
                            egui::Color32::from_rgb(0x4c, 0xaf, 0x50)
                        } else {
                            egui::Color32::from_rgb(0x88, 0x88, 0x88)
                        };
                        painter.circle_filled(dot_center, 4.0, dot_color);
                    }

                    // Screen labels clipped to the rectangle.
                    let clipped = painter.with_clip_rect(rect.shrink(4.0));
                    let text_color = ui.visuals().strong_text_color();
                    let sub_color = ui.visuals().weak_text_color();
                    let center = rect.center();
                    let title = if screen.name.is_empty() {
                        format!("node {}", screen.node)
                    } else {
                        screen.name.clone()
                    };
                    let meta = if is_local {
                        format!("node 0 (local) · {}×{}", screen.width, screen.height)
                    } else {
                        format!("node {} · {}×{}", screen.node, screen.width, screen.height)
                    };
                    clipped.text(
                        egui::pos2(center.x, center.y - 8.0),
                        egui::Align2::CENTER_CENTER,
                        title,
                        egui::FontId::proportional(13.0),
                        text_color,
                    );
                    if rect.height() >= 40.0 {
                        clipped.text(
                            egui::pos2(center.x, center.y + 8.0),
                            egui::Align2::CENTER_CENTER,
                            meta,
                            egui::FontId::monospace(10.5),
                            sub_color,
                        );
                    }
                }
            });
        ui.weak(
            "Click a screen to select it. Drag remote screens to arrange; edges snap automatically.",
        );
    }
}

impl eframe::App for SettingsApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::TopBottomPanel::top("tabs").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .selectable_label(self.tab == Tab::Layout, "Virtual desktop")
                    .clicked()
                {
                    self.tab = Tab::Layout;
                }
                if ui
                    .selectable_label(self.tab == Tab::Firmware, "Firmware")
                    .clicked()
                {
                    // Checked on arrival rather than at startup: it makes two
                    // network-ish calls, and the layout tab is what most opens
                    // of this window are for.
                    if self.firmware_unchecked {
                        self.firmware_unchecked = false;
                        self.firmware.refresh(ctx);
                    }
                    self.tab = Tab::Firmware;
                }

                // Outside the tab match: both panes edit this one dongle.
                if let Some(id) = &self.identity {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new(id.name_str()).monospace())
                            .on_hover_text(id.mac_str());
                    });
                }
            });
            ui.add_space(6.0);
        });

        if self.tab == Tab::Firmware {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.add_space(4.0);
                self.firmware.ui(ui, ctx);
            });
            return;
        }

        let overlaps = overlapping_screens(&self.screens);
        let validation_err = layout_validation_error(&self.screens, &overlaps);

        egui::TopBottomPanel::top("head").show(ctx, |ui| {
            ui.add_space(8.0);
            ui.heading("Virtual desktop");
            ui.label(
                "Screens are rectangles in one shared coordinate space. Pushing the pointer \
                 off an edge moves it to whichever screen is there.",
            );
            ui.add_space(6.0);
        });

        egui::TopBottomPanel::bottom("foot").show(ctx, |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        validation_err.is_none(),
                        egui::Button::new("Save to dongle"),
                    )
                    .clicked()
                {
                    self.save();
                }
                if ui.button("Reload").clicked() {
                    self.load();
                }
                if ui.button("Refresh targets").clicked() {
                    self.refresh_status();
                }
                let can_add = self.screens.len() < scurry_proto::MAX_SCREENS;
                if ui
                    .add_enabled(can_add, egui::Button::new("Add screen"))
                    .clicked()
                {
                    if !self.screens.iter().any(|s| s.node == 0) {
                        self.screens.push(default_local_screen());
                    } else {
                        // Next free node id, so a new row is usable without the
                        // user working out which slots are taken.
                        let node = (1..=4u8)
                            .find(|n| !self.screens.iter().any(|s| s.node == *n))
                            .unwrap_or(1);
                        let x = self
                            .screens
                            .iter()
                            .map(|s| s.x.saturating_add(s.width))
                            .max()
                            .unwrap_or(0);
                        self.screens.push(ScreenConfig {
                            name: format!("machine {node}"),
                            node,
                            x,
                            y: 0,
                            width: 1920,
                            height: 1080,
                            address: None,
                            input: None,
                        });
                    }
                    self.selected = Some(self.screens.len() - 1);
                }
            });
            if let Some(err) = &validation_err {
                ui.add_space(4.0);
                ui.colored_label(egui::Color32::from_rgb(0xe5, 0x53, 0x53), err);
            } else if let Some(msg) = &self.message {
                ui.add_space(4.0);
                match msg {
                    Ok(text) => ui.colored_label(egui::Color32::from_rgb(0x4c, 0xaf, 0x50), text),
                    Err(text) => ui.colored_label(egui::Color32::from_rgb(0xe5, 0x53, 0x53), text),
                };
            }
            ui.add_space(8.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            self.canvas_ui(ui, &overlaps);
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);

            let local_rect = scurry_ctl::capture::local_desktop_rect();
            let slots = self.slots.clone();
            let selected = self.selected;

            egui::ScrollArea::vertical().show(ui, |ui| {
                let mut remove = None;
                let mut new_selected = selected;
                let used_nodes: Vec<u8> = self.screens.iter().map(|s| s.node).collect();
                for (i, screen) in self.screens.iter_mut().enumerate() {
                    let is_selected = selected == Some(i);
                    let is_overlap = overlaps.get(i).copied().unwrap_or(false);
                    let connected = is_screen_connected(screen, &slots);

                    let mut frame = egui::Frame::group(ui.style());
                    if is_overlap {
                        frame = frame.stroke(egui::Stroke::new(
                            1.5_f32,
                            egui::Color32::from_rgb(0xe5, 0x53, 0x53),
                        ));
                    } else if is_selected {
                        frame = frame.stroke(egui::Stroke::new(
                            1.5_f32,
                            ui.visuals().selection.stroke.color,
                        ));
                    }

                    frame.show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if ui.selectable_label(is_selected, "Name").clicked() {
                                new_selected = Some(i);
                            }
                            ui.add(
                                egui::TextEdit::singleline(&mut screen.name).desired_width(130.0),
                            );
                            ui.label("Node");
                            if screen.node == 0 {
                                ui.monospace("0");
                                ui.label("(this machine)");
                            } else {
                                let prev = screen.node;
                                ui.add(egui::DragValue::new(&mut screen.node).range(1..=4));
                                if screen.node != prev
                                    && used_nodes
                                        .iter()
                                        .enumerate()
                                        .any(|(j, &n)| j != i && n == screen.node)
                                {
                                    screen.node = prev;
                                }
                                if connected {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(0x4c, 0xaf, 0x50),
                                        "● connected",
                                    );
                                } else {
                                    ui.weak("○ offline");
                                }
                            }
                            // Node 0 is the controller's own screen; a layout
                            // without one is rejected, so do not offer to
                            // delete it by accident.
                            if screen.node != 0 && ui.button("Remove").clicked() {
                                remove = Some(i);
                            }
                        });
                        if screen.node != 0 {
                            ui.horizontal(|ui| {
                                ui.label("Address");
                                let current_label = match &screen.address {
                                    None => "Unpinned (any)".to_string(),
                                    Some(addr) => {
                                        let slot_note = scurry_ctl::config::parse_bda(addr)
                                            .ok()
                                            .and_then(|bda| slots.iter().find(|s| s.bda == bda))
                                            .map(|s| {
                                                format!(
                                                    " (slot {}, {})",
                                                    s.slot + 1,
                                                    if s.connected {
                                                        "connected"
                                                    } else {
                                                        "offline"
                                                    }
                                                )
                                            })
                                            .unwrap_or_default();
                                        format!("{addr}{slot_note}")
                                    }
                                };
                                egui::ComboBox::from_id_salt(("mac_picker", i))
                                    .selected_text(current_label)
                                    .width(210.0)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut screen.address,
                                            None,
                                            "Unpinned (any)",
                                        );
                                        for slot in &slots {
                                            if slot.bda == [0u8; 6] {
                                                continue;
                                            }
                                            let mac = scurry_proto::format_bda(slot.bda);
                                            let label = format!(
                                                "{mac} (slot {}, {})",
                                                slot.slot + 1,
                                                if slot.connected {
                                                    "connected"
                                                } else {
                                                    "offline"
                                                }
                                            );
                                            ui.selectable_value(
                                                &mut screen.address,
                                                Some(mac),
                                                label,
                                            );
                                        }
                                    });

                                let mut text = screen.address.clone().unwrap_or_default();
                                let changed = ui
                                    .add(
                                        egui::TextEdit::singleline(&mut text)
                                            .desired_width(150.0)
                                            .hint_text("aa:bb:cc:dd:ee:ff"),
                                    )
                                    .changed();
                                if changed {
                                    // Empty means unpinned: whichever machine
                                    // connects into this slot first.
                                    screen.address =
                                        (!text.trim().is_empty()).then(|| text.trim().to_string());
                                }
                            });
                        }
                        if screen.node != 0 {
                            ui.horizontal_wrapped(|ui| {
                                let mut input = screen.input.clone().unwrap_or_default();
                                let mut swap = input.modifiers.as_deref() == Some("swap-gui-ctrl");
                                let before = (
                                    swap,
                                    input.mouse_scale,
                                    input.natural_scroll,
                                    input.invert_x,
                                    input.invert_y,
                                    input.swap_buttons,
                                );

                                ui.label("Input");
                                ui.checkbox(&mut swap, "Cmd → Ctrl").on_hover_text(
                                    "Send Ctrl where this Mac sends Cmd, so shortcuts work \
                                         on a PC-style target.",
                                );
                                ui.checkbox(&mut input.natural_scroll, "Invert scroll");
                                ui.checkbox(&mut input.invert_x, "Invert X");
                                ui.checkbox(&mut input.invert_y, "Invert Y");
                                ui.checkbox(&mut input.swap_buttons, "Swap buttons");
                                let mut scale = input.mouse_scale.unwrap_or(100);
                                ui.label("Speed");
                                ui.add(
                                    egui::DragValue::new(&mut scale).suffix("%").range(10..=400),
                                );

                                input.mouse_scale = (scale != 100).then_some(scale);
                                input.modifiers = swap.then(|| "swap-gui-ctrl".to_string());
                                let after = (
                                    swap,
                                    input.mouse_scale,
                                    input.natural_scroll,
                                    input.invert_x,
                                    input.invert_y,
                                    input.swap_buttons,
                                );
                                if before != after {
                                    // Drop the whole table once it says nothing,
                                    // so the stored config stays minimal.
                                    let empty = !swap
                                        && input.mouse_scale.is_none()
                                        && !input.natural_scroll
                                        && !input.invert_x
                                        && !input.invert_y
                                        && !input.swap_buttons;
                                    screen.input = (!empty).then_some(input);
                                }
                            });
                        }
                        ui.horizontal(|ui| {
                            ui.label("Position");
                            ui.add(egui::DragValue::new(&mut screen.x).prefix("x "));
                            ui.add(egui::DragValue::new(&mut screen.y).prefix("y "));
                            ui.separator();
                            ui.label("Size");
                            ui.add(
                                egui::DragValue::new(&mut screen.width)
                                    .prefix("w ")
                                    .range(1..=32767),
                            );
                            ui.add(
                                egui::DragValue::new(&mut screen.height)
                                    .prefix("h ")
                                    .range(1..=32767),
                            );
                            if screen.node == 0 {
                                if let Some((_x, _y, w, h)) = local_rect {
                                    if ui.button("Detect display").clicked() {
                                        screen.width = w.max(1);
                                        screen.height = h.max(1);
                                    }
                                }
                            }
                        });
                    });
                    ui.add_space(4.0);
                }
                self.selected = new_selected;
                if let Some(i) = remove {
                    self.screens.remove(i);
                    self.drag = None;
                    self.selected = match self.selected {
                        Some(sel) if sel == i => (!self.screens.is_empty()).then_some(0),
                        Some(sel) if sel > i => Some(sel - 1),
                        other => other,
                    };
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> ScreenRect {
        ScreenRect { x, y, w, h }
    }

    #[test]
    fn touching_edges_do_not_overlap() {
        let left = rect(0, 0, 1920, 1080);
        let right = rect(1920, 0, 1920, 1080);
        let below = rect(0, 1080, 1920, 1080);
        assert!(!rects_overlap(left, right));
        assert!(!rects_overlap(left, below));
    }

    #[test]
    fn intersecting_rects_overlap() {
        let a = rect(0, 0, 1920, 1080);
        let b = rect(1919, 0, 1920, 1080);
        assert!(rects_overlap(a, b));
        assert!(rects_overlap(b, a));
    }

    #[test]
    fn snap_flush_to_right_edge_and_top_corner() {
        let local = rect(0, 0, 1920, 1080);
        let moving = rect(1945, 18, 1920, 1080);
        assert_eq!(snap_rect(moving, &[local], 40), (1920, 0));
    }

    #[test]
    fn snap_flush_above_and_left_aligned() {
        let local = rect(0, 0, 1920, 1080);
        let moving = rect(-15, -1060, 1920, 1080);
        assert_eq!(snap_rect(moving, &[local], 40), (0, -1080));
    }

    #[test]
    fn snap_does_not_fire_beyond_threshold() {
        let local = rect(0, 0, 1920, 1080);
        let moving = rect(2000, 100, 1920, 1080);
        assert_eq!(snap_rect(moving, &[local], 40), (2000, 100));
    }

    #[test]
    fn snap_aligns_bottom_edges_of_different_heights() {
        let local = rect(0, 0, 1920, 1080);
        // A 1440x900 display placed to the right, nearly bottom-aligned (y=180).
        let moving = rect(1910, 165, 1440, 900);
        assert_eq!(snap_rect(moving, &[local], 40), (1920, 180));
    }
}
