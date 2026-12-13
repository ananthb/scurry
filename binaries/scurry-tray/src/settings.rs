//! The settings pane.
//!
//! Edits the virtual desktop and writes it back to the dongle. Nothing is
//! stored locally: the layout is read from the dongle on open and pushed back
//! on save, so two controller machines cannot disagree about it.
//!
//! Runs as its own process, launched by the tray. See `tray.rs` for why.

use eframe::egui;
use scurry_ctl::config::{Config, ScreenConfig};

use crate::firmware::FirmwarePane;
use crate::status;

pub fn run() -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([620.0, 460.0])
            .with_min_inner_size([480.0, 320.0])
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
            message: None,
        };
        app.load();
        app
    }

    fn load(&mut self) {
        match status::load_config() {
            Ok(cfg) if cfg.screens.is_empty() => {
                // Distinct from a successful load that happened to be empty:
                // the dongle stores nothing, or what it stored no longer
                // parses -- which is what a protocol change does to a layout
                // written by an older firmware. Either way, saving from here
                // fixes it, and saying so beats reporting "loaded 0".
                self.screens = Vec::new();
                self.message = Some(Err(
                    "The dongle has no layout stored. Add your screens and save.".to_string(),
                ));
            }
            Ok(cfg) => {
                let n = cfg.screens.len();
                self.screens = cfg.screens;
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

        egui::TopBottomPanel::top("head").show(ctx, |ui| {
            ui.add_space(8.0);
            ui.heading("Virtual desktop");
            ui.label(
                "Screens are rectangles in one shared coordinate space. Pushing the pointer \
                 off an edge moves it to whichever screen is there.",
            );
            ui.add_space(8.0);
        });

        egui::TopBottomPanel::bottom("foot").show(ctx, |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Save to dongle").clicked() {
                    self.save();
                }
                if ui.button("Reload").clicked() {
                    self.load();
                }
                let can_add = self.screens.len() < scurry_proto::MAX_SCREENS;
                if ui
                    .add_enabled(can_add, egui::Button::new("Add screen"))
                    .clicked()
                {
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
            });
            if let Some(msg) = &self.message {
                ui.add_space(4.0);
                match msg {
                    Ok(text) => ui.colored_label(egui::Color32::from_rgb(0x4c, 0xaf, 0x50), text),
                    Err(text) => ui.colored_label(egui::Color32::from_rgb(0xe5, 0x53, 0x53), text),
                };
            }
            ui.add_space(8.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                let mut remove = None;
                let used_nodes: Vec<u8> = self.screens.iter().map(|s| s.node).collect();
                for (i, screen) in self.screens.iter_mut().enumerate() {
                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.label("Name");
                            ui.add(
                                egui::TextEdit::singleline(&mut screen.name).desired_width(140.0),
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
                                let mut text = screen.address.clone().unwrap_or_default();
                                let changed = ui
                                    .add(
                                        egui::TextEdit::singleline(&mut text)
                                            .desired_width(180.0)
                                            .hint_text("aa:bb:cc:dd:ee:ff"),
                                    )
                                    .changed();
                                if changed {
                                    // Empty means unpinned: whichever machine
                                    // connects into this slot first.
                                    screen.address =
                                        (!text.trim().is_empty()).then(|| text.trim().to_string());
                                }
                                if screen.address.is_none() {
                                    ui.label("unpinned — first to connect");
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
                        });
                    });
                    ui.add_space(4.0);
                }
                if let Some(i) = remove {
                    self.screens.remove(i);
                }
            });
        });
    }
}
