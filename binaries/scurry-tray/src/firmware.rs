//! The firmware section of the settings pane.
//!
//! Updates arrive from the project's own releases by default, because the
//! alternative is asking somebody to find a `.bin` on the internet and trust
//! it, which is a worse habit than any convenience is worth. A local file is
//! still accepted, for the case this is really for: you built the firmware and
//! want it on the dongle.
//!
//! Everything slow happens on a worker thread. Downloading an image takes
//! seconds and pushing it takes tens of them, and eframe redraws on the thread
//! that would otherwise be doing it -- the window would be frozen for the whole
//! update, which is exactly the period somebody most wants to see progress.

use std::sync::{mpsc, Arc, Mutex, MutexGuard};

use eframe::egui;
use scurry_ctl::ipc::{ack_message, Client};
use scurry_ctl::provision;
use scurry_ctl::update::{self, Release};
use scurry_proto::FirmwareInfo;

/// A link to the dongle through the running app, which owns the serial port.
struct SocketLink(Client);

impl update::Link for SocketLink {
    fn request(&mut self, kind: u8, payload: &[u8], want: u8) -> anyhow::Result<Vec<u8>> {
        let (k, p) = self.0.request(kind, payload)?;
        if k == want {
            return Ok(p);
        }
        if k == scurry_proto::kind::ACK {
            anyhow::bail!("{}", ack_message(&p));
        }
        anyhow::bail!("the app answered with a {k:#04x} message")
    }
}

fn lock_unpoisoned<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct RefreshResult {
    blank_ports: Vec<provision::Candidate>,
    info: Option<FirmwareInfo>,
    latest: Option<Release>,
    check_error: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Progress {
    Idle,
    Working(String),
    Sending { sent: u32, total: u32 },
    Done(String),
    Failed(String),
}

pub struct FirmwarePane {
    info: Option<FirmwareInfo>,
    /// Ports with a board on them that is not the dongle this app is using.
    /// Refreshed on demand, since plugging one in is a deliberate act.
    blank_ports: Vec<provision::Candidate>,
    latest: Option<Release>,
    /// Set when the release check failed, so the pane can say why rather than
    /// silently offering nothing.
    check_error: Option<String>,
    local_path: String,
    /// Port awaiting explicit confirmation before destructive factory flashing.
    confirm_provision: Option<String>,
    /// Guards the automatic post-flash refresh so it fires once per completed
    /// operation instead of every frame.
    refreshed_after_done: bool,
    progress: Arc<Mutex<Progress>>,
    refresh_rx: Option<mpsc::Receiver<RefreshResult>>,
    rescan_rx: Option<mpsc::Receiver<Vec<provision::Candidate>>>,
}

impl Default for FirmwarePane {
    fn default() -> Self {
        Self {
            info: None,
            blank_ports: Vec::new(),
            latest: None,
            check_error: None,
            local_path: String::new(),
            confirm_provision: None,
            refreshed_after_done: false,
            progress: Arc::new(Mutex::new(Progress::Idle)),
            refresh_rx: None,
            rescan_rx: None,
        }
    }
}

impl FirmwarePane {
    fn busy(&self) -> bool {
        matches!(
            *lock_unpoisoned(&self.progress),
            Progress::Working(_) | Progress::Sending { .. }
        )
    }

    fn refreshing(&self) -> bool {
        self.refresh_rx.is_some()
    }

    /// Ask the dongle what it runs, and GitHub what it could run, on a
    /// background thread so the UI never freezes.
    pub fn refresh(&mut self, ctx: &egui::Context) {
        if self.refresh_rx.is_some() {
            return;
        }
        self.check_error = None;
        let (tx, rx) = mpsc::channel();
        self.refresh_rx = Some(rx);
        let ctx = ctx.clone();

        std::thread::spawn(move || {
            let blank_ports = provision::candidates().unwrap_or_default();
            let mut info = None;
            let mut latest = None;
            let mut check_error = None;

            match Client::connect().and_then(|c| {
                let mut link = SocketLink(c);
                update::firmware_info(&mut link)
            }) {
                Ok(i) => {
                    info = Some(i);
                    match update::latest_release() {
                        Ok(r) => latest = Some(r),
                        Err(e) => check_error = Some(format!("Could not check for releases: {e}")),
                    }
                }
                Err(e) => {
                    check_error = Some(format!("Could not ask the dongle: {e}"));
                }
            }

            let _ = tx.send(RefreshResult {
                blank_ports,
                info,
                latest,
                check_error,
            });
            ctx.request_repaint();
        });
    }

    /// Look for boards that are not already running scurry, off the UI thread.
    fn rescan_ports(&mut self, ctx: &egui::Context) {
        if self.rescan_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.rescan_rx = Some(rx);
        let ctx = ctx.clone();

        std::thread::spawn(move || {
            let ports = provision::candidates().unwrap_or_default();
            let _ = tx.send(ports);
            ctx.request_repaint();
        });
    }

    fn poll_background(&mut self) {
        if let Some(rx) = &self.refresh_rx {
            match rx.try_recv() {
                Ok(res) => {
                    self.blank_ports = res.blank_ports;
                    if let Some(port) = &self.confirm_provision {
                        if !self.blank_ports.iter().any(|b| &b.port == port) {
                            self.confirm_provision = None;
                        }
                    }
                    self.info = res.info;
                    if res.latest.is_some() {
                        self.latest = res.latest;
                    }
                    self.check_error = res.check_error;
                    self.refresh_rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.refresh_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.rescan_rx {
            match rx.try_recv() {
                Ok(ports) => {
                    self.blank_ports = ports;
                    if let Some(port) = &self.confirm_provision {
                        if !self.blank_ports.iter().any(|b| &b.port == port) {
                            self.confirm_provision = None;
                        }
                    }
                    self.rescan_rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.rescan_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    fn start(&mut self, source: Source, ctx: &egui::Context) {
        self.confirm_provision = None;
        self.refreshed_after_done = false;
        let progress = Arc::clone(&self.progress);
        let ctx = ctx.clone();
        *lock_unpoisoned(&progress) = Progress::Working("Preparing…".into());
        ctx.request_repaint();

        std::thread::spawn(move || {
            let set = |p: Progress| {
                *lock_unpoisoned(&progress) = p;
                ctx.request_repaint();
            };

            let provisioning = matches!(source, Source::Provision { .. });
            let result = (|| -> anyhow::Result<()> {
                if let Source::Provision { port, file } = source {
                    let image = match file {
                        Some(path) => {
                            set(Progress::Working("Reading the image…".into()));
                            std::fs::read(&path)
                                .map_err(|e| anyhow::anyhow!("reading {path}: {e}"))?
                        }
                        None => {
                            set(Progress::Working("Finding the latest release…".into()));
                            let rel = update::latest_release()?;
                            set(Progress::Working(format!("Downloading {}…", rel.tag)));
                            update::download_factory(&rel)?
                        }
                    };
                    provision::provision(&port, &image, &mut |sent, total| {
                        set(Progress::Sending { sent, total });
                    })?;
                    return Ok(());
                }

                let image = match source {
                    Source::Release(rel) => {
                        set(Progress::Working(format!("Downloading {}…", rel.tag)));
                        update::download_firmware(&rel)?
                    }
                    Source::File(path) => {
                        set(Progress::Working("Reading the image…".into()));
                        std::fs::read(&path).map_err(|e| anyhow::anyhow!("reading {path}: {e}"))?
                    }
                    Source::Provision { .. } => unreachable!("handled above"),
                };

                let mut c = Client::connect()?;
                // Erasing a slot and validating the image both take seconds.
                c.set_timeout(std::time::Duration::from_secs(45))?;
                let mut link = SocketLink(c);
                update::flash(&mut link, &image, &mut |sent, total| {
                    set(Progress::Sending { sent, total });
                })?;
                Ok(())
            })();

            set(match result {
                Ok(()) if provisioning => Progress::Done(
                    "Flashed. The board is rebooting into scurry for the first time.".into(),
                ),
                Ok(()) => Progress::Done(
                    "Installed. The dongle is rebooting into the new firmware.".into(),
                ),
                Err(e) => Progress::Failed(format!("{e}")),
            });
        });
    }

    /// The section for a board that is not a dongle yet.
    ///
    /// Hidden when there is nothing to flash, since most of the time there is
    /// not. A blank board cannot be updated over the protocol — it has no
    /// partition table and nothing that answers — so this writes the whole
    /// layout over the ROM bootloader instead.
    fn provision_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.separator();

        if self.blank_ports.is_empty() {
            ui.horizontal(|ui| {
                ui.label("No new board plugged in.");
                let scanning = self.rescan_rx.is_some();
                if ui
                    .add_enabled(!scanning, egui::Button::new("Look again"))
                    .clicked()
                {
                    self.rescan_ports(ctx);
                }
                if scanning {
                    ui.spinner();
                }
            });
            return;
        }

        ui.label("New board — not running scurry yet:");
        let busy = self.busy();
        let local = self.local_path.trim().to_string();

        for board in &self.blank_ports {
            ui.horizontal(|ui| {
                ui.monospace(&board.port);
                if let Some(product) = &board.product {
                    ui.weak(product);
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("Flash blank board"))
                    .clicked()
                {
                    self.confirm_provision = Some(board.port.clone());
                }
            });
        }

        if let Some(port) = self.confirm_provision.clone() {
            ui.add_space(4.0);
            egui::Frame::group(ui.style())
                .stroke(egui::Stroke::new(
                    1.5_f32,
                    egui::Color32::from_rgb(0xe5, 0x99, 0x33),
                ))
                .show(ui, |ui| {
                    ui.colored_label(
                        egui::Color32::from_rgb(0xe5, 0x99, 0x33),
                        format!(
                            "Warning: flashing {port} will erase NVS, Bluetooth bonds, and any stored layout on this board."
                        ),
                    );
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!busy, egui::Button::new("Confirm erase & flash"))
                            .clicked()
                        {
                            let file = (!local.is_empty()).then_some(local.clone());
                            self.start(Source::Provision { port, file }, ctx);
                        }
                        if ui.button("Cancel").clicked() {
                            self.confirm_provision = None;
                        }
                    });
                });
        }

        ui.weak(
            "This erases the board: a dongle already in service loses its bonds and layout. Uses the local image above when one is given, otherwise the latest release.",
        );
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.poll_background();

        ui.heading("Firmware");

        // A dropped file is the quickest way to install something you just
        // built, and costs no dependency: egui reports drops already.
        if let Some(path) = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .find_map(|f| f.path.as_ref().map(|p| p.display().to_string()))
        }) {
            self.local_path = path;
        }

        let refreshing = self.refreshing();
        if refreshing {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Checking dongle and releases…");
            });
        }

        let ota_capable = match &self.info {
            None => {
                if !refreshing {
                    ui.label(
                        self.check_error
                            .clone()
                            .unwrap_or_else(|| "Not connected to a dongle.".into()),
                    );
                    if ui.button("Check again").clicked() {
                        self.refresh(ctx);
                    }
                }
                self.provision_ui(ui, ctx);
                self.progress_ui(ui, ctx);
                return;
            }
            Some(info) => {
                let running = info.version_str();
                ui.label(format!(
                    "Dongle is running {}",
                    if running.is_empty() {
                        "an unversioned build"
                    } else {
                        running
                    }
                ));
                if info.pending_verify {
                    ui.label(
                        "This image has not confirmed itself yet. It will be kept once it \
                         has been running a little longer.",
                    );
                }
                if !info.ota_capable {
                    ui.label(
                        "This build has a single app slot, so it has nowhere to put a second \
                         image. Flash it once over the cable; after that it can update itself.",
                    );
                }
                info.ota_capable
            }
        };

        if ota_capable {
            let running = self
                .info
                .as_ref()
                .map(|i| i.version_str().to_string())
                .unwrap_or_default();
            let busy = self.busy();

            ui.separator();

            match self.latest.clone() {
                Some(rel) if update::is_newer(&rel.tag, &running) => {
                    ui.label(format!("{} is available.", rel.tag));
                    if ui
                        .add_enabled(!busy, egui::Button::new("Install update"))
                        .clicked()
                    {
                        self.start(Source::Release(rel), ctx);
                    }
                }
                Some(rel) => {
                    ui.label(format!("Up to date. Latest release is {}.", rel.tag));
                    // Reinstalling the same version is how somebody recovers from a
                    // half-finished update, so it stays available rather than being
                    // hidden behind "you don't need this".
                    if ui
                        .add_enabled(!busy, egui::Button::new("Reinstall"))
                        .clicked()
                    {
                        self.start(Source::Release(rel), ctx);
                    }
                }
                None => {
                    ui.label(
                        self.check_error
                            .clone()
                            .unwrap_or_else(|| "Release not checked yet.".into()),
                    );
                    if ui
                        .add_enabled(!busy && !refreshing, egui::Button::new("Check for updates"))
                        .clicked()
                    {
                        self.refresh(ctx);
                    }
                }
            }

            ui.separator();
            ui.label("Or install a local image — drag a .bin onto this window, or type its path:");
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.local_path)
                        .hint_text("scurry-dongle-esp32c3.bin")
                        .desired_width(320.0),
                );
                let ready = !busy && !self.local_path.trim().is_empty();
                if ui
                    .add_enabled(ready, egui::Button::new("Install file"))
                    .clicked()
                {
                    self.start(Source::File(self.local_path.trim().to_string()), ctx);
                }
            });
        }

        self.provision_ui(ui, ctx);

        self.progress_ui(ui, ctx);
    }

    fn progress_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let progress = lock_unpoisoned(&self.progress).clone();
        match progress {
            Progress::Idle => {}
            Progress::Working(msg) => {
                ui.separator();
                ui.label(msg);
                ui.spinner();
                ctx.request_repaint();
            }
            Progress::Sending { sent, total } => {
                ui.separator();
                let f = sent as f32 / total.max(1) as f32;
                ui.add(egui::ProgressBar::new(f).show_percentage());
                ui.label("Do not unplug the dongle.");
                // Nothing else drives a redraw while a worker thread makes the
                // progress, so without this the bar would sit still.
                ctx.request_repaint();
            }
            Progress::Done(msg) => {
                if !self.refreshed_after_done {
                    self.refreshed_after_done = true;
                    self.refresh(ctx);
                }
                ui.separator();
                ui.colored_label(egui::Color32::from_rgb(60, 160, 60), msg);
            }
            Progress::Failed(msg) => {
                ui.separator();
                ui.colored_label(egui::Color32::from_rgb(200, 80, 80), msg);
            }
        }
    }
}

enum Source {
    Release(Release),
    File(String),
    /// First flash of a blank board on this port, from the latest release or
    /// a local image.
    Provision {
        port: String,
        file: Option<String>,
    },
}
