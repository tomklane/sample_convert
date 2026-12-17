//! The desktop UI (egui).

use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui::{self, Color32, RichText};
use egui_extras::{Column, TableBuilder};
use sample_convert::convert::{self, already_matches, output_format, Outcome};
use sample_convert::metadata::format_time_of_day;
use sample_convert::reader::{self, is_audio_file, SourceInfo};
use sample_convert::settings::*;
use sample_convert::update::{self, Prefs, Release};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone, Debug)]
enum Status {
    Probing,
    Ready,
    Queued,
    Working,
    Done(PathBuf, Vec<String>),
    Skipped(String),
    Failed(String),
}

struct Row {
    id: usize,
    path: PathBuf,
    base: Option<PathBuf>,
    info: Option<SourceInfo>,
    status: Status,
    progress: f32,
    selected: bool,
}

enum Msg {
    Probed(usize, Result<SourceInfo, String>),
    Started(usize),
    Progress(usize, f32),
    Finished(usize, Result<Outcome, String>),
    BatchDone,
    UpdateChecked(Result<Option<Release>, String>),
    UpdateProgress(f32),
    UpdateInstalled(Result<PathBuf, String>),
}

enum UpdState {
    Idle,
    Checking { manual: bool },
    UpToDate,
    Available(Release),
    Downloading(Release, f32),
    Installing,
    Failed(String),
}

enum UpdAction {
    None,
    Check,
    Install(Release),
    Skip(String),
    Cancel,
    Close,
}

#[derive(Clone, Copy, PartialEq)]
enum RateChoice {
    Keep,
    Fixed(u32),
    Custom,
}

#[derive(Clone, Copy, PartialEq)]
enum OutMode {
    Subfolder,
    Folder,
}

pub struct App {
    rows: Vec<Row>,
    next_id: usize,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,

    rate: RateChoice,
    custom_rate: u32,
    settings: Settings,
    out_mode: OutMode,
    template: String,
    out_folder: Option<PathBuf>,
    recursive: bool,
    jobs: usize,

    running: bool,
    cancel: Arc<AtomicBool>,
    started_at: Option<Instant>,
    log: Vec<(Color32, String)>,

    prefs: Prefs,
    upd: UpdState,
    show_update: bool,
    upd_cancel: Arc<AtomicBool>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, initial: Vec<PathBuf>) -> Self {
        let mut style = (*cc.egui_ctx.style()).clone();
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(8.0, 4.0);
        cc.egui_ctx.set_style(style);

        let (tx, rx) = unbounded();
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        let mut app = App {
            rows: Vec::new(),
            next_id: 0,
            tx,
            rx,
            rate: RateChoice::Fixed(48_000),
            custom_rate: 48_000,
            settings: Settings::default(),
            out_mode: OutMode::Subfolder,
            template: "{rate}".into(),
            out_folder: None,
            recursive: true,
            jobs: cores.clamp(1, 4),
            running: false,
            cancel: Arc::new(AtomicBool::new(false)),
            started_at: None,
            log: Vec::new(),
            prefs: Prefs::load(),
            upd: UpdState::Idle,
            show_update: false,
            upd_cancel: Arc::new(AtomicBool::new(false)),
        };
        update::cleanup_old();
        if !initial.is_empty() {
            app.add_paths(initial, &cc.egui_ctx);
        }
        if app.prefs.auto_check {
            app.start_check(false, &cc.egui_ctx);
        }
        app
    }

    fn updating(&self) -> bool {
        matches!(self.upd, UpdState::Downloading(..) | UpdState::Installing)
    }

    fn start_check(&mut self, manual: bool, ctx: &egui::Context) {
        if matches!(self.upd, UpdState::Checking { .. }) || self.updating() {
            return;
        }
        self.upd = UpdState::Checking { manual };
        if manual {
            self.show_update = true;
        }
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let r = update::check().map_err(|e| e.to_string());
            tx.send(Msg::UpdateChecked(r)).ok();
            ctx.request_repaint();
        });
    }

    fn start_install(&mut self, release: Release, ctx: &egui::Context) {
        let Some(asset) = release.asset.clone() else {
            self.upd = UpdState::Failed(format!(
                "Version {} doesn't have a download for this computer yet.",
                release.version
            ));
            return;
        };
        self.upd = UpdState::Downloading(release, 0.0);
        self.upd_cancel = Arc::new(AtomicBool::new(false));
        let (tx, ctx, cancel) = (self.tx.clone(), ctx.clone(), self.upd_cancel.clone());
        std::thread::spawn(move || {
            let mut last = Instant::now();
            let mut prog = |p: f32| {
                if last.elapsed().as_millis() > 80 {
                    last = Instant::now();
                    tx.send(Msg::UpdateProgress(p)).ok();
                    ctx.request_repaint();
                }
            };
            let r = update::download(&asset, &mut prog, &cancel).and_then(|zip| {
                tx.send(Msg::UpdateProgress(1.0)).ok();
                update::install(&zip)
            });
            tx.send(Msg::UpdateInstalled(r.map_err(|e| e.to_string())))
                .ok();
            ctx.request_repaint();
        });
    }

    fn update_window(&mut self, ctx: &egui::Context) {
        if !self.show_update {
            return;
        }
        let mut open = true;
        let mut action = UpdAction::None;
        let running = self.running;
        let busy = self.updating();
        egui::Window::new("Software Update")
            .collapsible(false)
            .resizable(false)
            .default_width(440.0)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_min_width(420.0);
                match &self.upd {
                    UpdState::Idle | UpdState::Checking { .. } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Checking for updates…");
                        });
                    }
                    UpdState::UpToDate => {
                        ui.label(RichText::new("You're up to date").strong().size(16.0));
                        ui.label(format!(
                            "Sample Convert {} is the latest version.",
                            update::CURRENT_VERSION
                        ));
                        ui.add_space(6.0);
                        if ui.button("OK").clicked() {
                            action = UpdAction::Close;
                        }
                    }
                    UpdState::Available(r) => {
                        ui.label(
                            RichText::new(format!("Sample Convert {} is available", r.version))
                                .strong()
                                .size(16.0),
                        );
                        ui.label(
                            RichText::new(format!("You have version {}.", update::CURRENT_VERSION))
                                .weak(),
                        );
                        ui.add_space(6.0);
                        ui.label(RichText::new("What's new").strong());
                        egui::Frame::group(ui.style()).show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .max_height(220.0)
                                .show(ui, |ui| {
                                    ui.set_min_width(400.0);
                                    if r.notes.trim().is_empty() {
                                        ui.label(RichText::new("No release notes.").weak());
                                    }
                                    for line in r.notes.trim().lines() {
                                        render_note_line(ui, line);
                                    }
                                });
                        });
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            let can = !running && r.asset.is_some();
                            let btn =
                                egui::Button::new(RichText::new("Install and restart").strong())
                                    .fill(Color32::from_rgb(40, 110, 200));
                            let resp = ui.add_enabled(can, btn);
                            let resp = if running {
                                resp.on_disabled_hover_text(
                                    "Finish or cancel the current conversion first.",
                                )
                            } else if r.asset.is_none() {
                                resp.on_disabled_hover_text(
                                    "This release has no download for this computer.",
                                )
                            } else {
                                resp
                            };
                            if resp.clicked() {
                                action = UpdAction::Install(r.clone());
                            }
                            if ui.button("Skip this version").clicked() {
                                action = UpdAction::Skip(r.version.clone());
                            }
                            if ui.button("Later").clicked() {
                                action = UpdAction::Close;
                            }
                        });
                        ui.hyperlink_to("View release on GitHub", &r.page);
                    }
                    UpdState::Downloading(r, p) => {
                        ui.label(format!("Downloading Sample Convert {}…", r.version));
                        ui.add(egui::ProgressBar::new(*p).show_percentage());
                        if ui.button("Cancel").clicked() {
                            action = UpdAction::Cancel;
                        }
                    }
                    UpdState::Installing => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Installing…");
                        });
                    }
                    UpdState::Failed(e) => {
                        ui.label(RichText::new("The update didn't work").strong().size(16.0));
                        ui.label(RichText::new(e).color(Color32::from_rgb(230, 110, 110)));
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("Try again").clicked() {
                                action = UpdAction::Check;
                            }
                            ui.hyperlink_to("Download from GitHub", update::releases_page());
                        });
                    }
                }
                ui.add_space(6.0);
                ui.separator();
                if ui
                    .checkbox(
                        &mut self.prefs.auto_check,
                        "Check for updates when Sample Convert opens",
                    )
                    .changed()
                {
                    self.prefs.save();
                }
            });
        match action {
            UpdAction::None => {}
            UpdAction::Check => {
                self.upd = UpdState::Idle;
                self.start_check(true, ctx);
            }
            UpdAction::Install(r) => self.start_install(r, ctx),
            UpdAction::Skip(v) => {
                self.prefs.skipped_version = Some(v);
                self.prefs.save();
                self.upd = UpdState::Idle;
                self.show_update = false;
            }
            UpdAction::Cancel => self.upd_cancel.store(true, Ordering::Relaxed),
            UpdAction::Close => {
                if matches!(self.upd, UpdState::UpToDate | UpdState::Failed(_)) {
                    self.upd = UpdState::Idle;
                }
                self.show_update = false;
            }
        }
        // The window stays open while an update is downloading or installing.
        if !open && !busy {
            self.show_update = false;
            if matches!(self.upd, UpdState::UpToDate | UpdState::Failed(_)) {
                self.upd = UpdState::Idle;
            }
        }
    }

    fn sync_settings(&mut self) {
        self.settings.target_rate = match self.rate {
            RateChoice::Keep => None,
            RateChoice::Fixed(r) => Some(r),
            RateChoice::Custom => Some(self.custom_rate.clamp(1_000, 1_536_000)),
        };
        self.settings.location = match (self.out_mode, &self.out_folder) {
            (OutMode::Folder, Some(f)) => OutputLocation::Folder(f.clone()),
            _ => OutputLocation::Subfolder(self.template.clone()),
        };
    }

    fn add_paths(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        let known: HashSet<PathBuf> = self.rows.iter().map(|r| r.path.clone()).collect();
        let mut found: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
        for p in paths {
            if p.is_dir() {
                let depth = if self.recursive { usize::MAX } else { 1 };
                let mut files: Vec<PathBuf> = walkdir::WalkDir::new(&p)
                    .max_depth(depth)
                    .into_iter()
                    .filter_map(|e| e.ok())
                    .filter(|e| e.file_type().is_file() && is_audio_file(e.path()))
                    .map(|e| e.into_path())
                    .collect();
                files.sort();
                found.extend(files.into_iter().map(|f| (f, Some(p.clone()))));
            } else if p.is_file() {
                found.push((p, None));
            }
        }
        let mut to_probe = Vec::new();
        for (path, base) in found {
            if known.contains(&path) || self.rows.iter().any(|r| r.path == path) {
                continue;
            }
            let id = self.next_id;
            self.next_id += 1;
            to_probe.push((id, path.clone()));
            self.rows.push(Row {
                id,
                path,
                base,
                info: None,
                status: Status::Probing,
                progress: 0.0,
                selected: false,
            });
        }
        if to_probe.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            for (id, path) in to_probe {
                let r = reader::probe(&path).map_err(|e| e.to_string());
                let _ = tx.send(Msg::Probed(id, r));
                ctx.request_repaint();
            }
        });
    }

    fn row_mut(&mut self, id: usize) -> Option<&mut Row> {
        self.rows.iter_mut().find(|r| r.id == id)
    }

    fn handle_messages(&mut self, ctx: &egui::Context) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::UpdateChecked(r) => {
                    let manual = matches!(self.upd, UpdState::Checking { manual: true });
                    self.upd = match r {
                        Ok(Some(rel)) => {
                            let skipped =
                                self.prefs.skipped_version.as_deref() == Some(rel.version.as_str());
                            if skipped && !manual {
                                UpdState::Idle
                            } else {
                                UpdState::Available(rel)
                            }
                        }
                        Ok(None) if manual => UpdState::UpToDate,
                        Err(e) if manual => UpdState::Failed(e),
                        // Automatic checks fail quietly (offline, rate limited…).
                        _ => UpdState::Idle,
                    };
                }
                Msg::UpdateProgress(p) => {
                    if p >= 1.0 {
                        if matches!(self.upd, UpdState::Downloading(..)) {
                            self.upd = UpdState::Installing;
                        }
                    } else if let UpdState::Downloading(_, prog) = &mut self.upd {
                        *prog = p;
                    }
                }
                Msg::UpdateInstalled(r) => {
                    match r.and_then(|p| update::relaunch(&p).map_err(|e| e.to_string())) {
                        Ok(()) => {
                            // The new version is starting; close this one.
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        Err(e) => {
                            self.upd = if e == "cancelled" {
                                UpdState::Idle
                            } else {
                                UpdState::Failed(e)
                            };
                            if matches!(self.upd, UpdState::Idle) {
                                self.show_update = false;
                            }
                        }
                    }
                }
                Msg::Probed(id, r) => {
                    if let Some(row) = self.row_mut(id) {
                        match r {
                            Ok(info) => {
                                row.info = Some(info);
                                row.status = Status::Ready;
                            }
                            Err(e) => row.status = Status::Failed(e),
                        }
                    }
                }
                Msg::Started(id) => {
                    if let Some(row) = self.row_mut(id) {
                        row.status = Status::Working;
                        row.progress = 0.0;
                    }
                }
                Msg::Progress(id, p) => {
                    if let Some(row) = self.row_mut(id) {
                        row.progress = p;
                    }
                }
                Msg::Finished(id, r) => {
                    let name = self
                        .row_mut(id)
                        .map(|r| {
                            r.path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_string()
                        })
                        .unwrap_or_default();
                    let mut log = Vec::new();
                    if let Some(row) = self.row_mut(id) {
                        row.progress = 1.0;
                        row.status = match r {
                            Ok(Outcome::Converted { output, warnings }) => {
                                for w in &warnings {
                                    log.push((
                                        Color32::from_rgb(230, 170, 40),
                                        format!("{name}: {w}"),
                                    ));
                                }
                                log.push((
                                    Color32::GRAY,
                                    format!("{name} -> {}", output.display()),
                                ));
                                Status::Done(output, warnings)
                            }
                            Ok(Outcome::Skipped(why)) => {
                                log.push((Color32::GRAY, format!("{name}: skipped, {why}")));
                                Status::Skipped(why)
                            }
                            Err(e) => {
                                log.push((Color32::from_rgb(230, 80, 80), format!("{name}: {e}")));
                                Status::Failed(e)
                            }
                        };
                    }
                    self.log.extend(log);
                }
                Msg::BatchDone => {
                    self.running = false;
                    let (mut done, mut skipped, mut failed) = (0, 0, 0);
                    for r in &self.rows {
                        match r.status {
                            Status::Done(..) => done += 1,
                            Status::Skipped(_) => skipped += 1,
                            Status::Failed(_) => failed += 1,
                            _ => {}
                        }
                    }
                    let secs = self
                        .started_at
                        .map(|t| t.elapsed().as_secs_f32())
                        .unwrap_or(0.0);
                    let cancelled = self.cancel.load(Ordering::Relaxed);
                    for r in &mut self.rows {
                        if matches!(r.status, Status::Queued | Status::Working) {
                            r.status = Status::Ready;
                            r.progress = 0.0;
                        }
                    }
                    self.log.push((
                        Color32::LIGHT_GREEN,
                        format!(
                            "{}Converted {done}, skipped {skipped}, failed {failed} in {secs:.1} s",
                            if cancelled { "Cancelled. " } else { "" }
                        ),
                    ));
                }
            }
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        self.sync_settings();
        if self.out_mode == OutMode::Folder && self.out_folder.is_none() {
            self.log.push((
                Color32::from_rgb(230, 80, 80),
                "Choose an output folder first.".into(),
            ));
            return;
        }
        let mut jobs = Vec::new();
        for r in &mut self.rows {
            if r.info.is_some() {
                r.status = Status::Queued;
                r.progress = 0.0;
                jobs.push((r.id, r.path.clone(), r.base.clone()));
            }
        }
        if jobs.is_empty() {
            return;
        }
        self.running = true;
        self.started_at = Some(Instant::now());
        self.cancel = Arc::new(AtomicBool::new(false));
        let (qtx, qrx) = unbounded();
        for j in jobs {
            qtx.send(j).ok();
        }
        drop(qtx);
        let workers = self.jobs.max(1);
        let tx = self.tx.clone();
        let settings = self.settings.clone();
        let cancel = self.cancel.clone();
        let ctx = ctx.clone();
        let reserved = Arc::new(convert::Reserved::default());
        std::thread::spawn(move || {
            let mut handles = Vec::new();
            for _ in 0..workers {
                let (qrx, tx, settings, cancel, ctx, reserved) = (
                    qrx.clone(),
                    tx.clone(),
                    settings.clone(),
                    cancel.clone(),
                    ctx.clone(),
                    reserved.clone(),
                );
                handles.push(std::thread::spawn(move || {
                    while let Ok((id, path, base)) = qrx.recv() {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        tx.send(Msg::Started(id)).ok();
                        ctx.request_repaint();
                        let mut last = 0.0f32;
                        let mut last_t = Instant::now();
                        let mut prog = |p: f32| {
                            if p - last >= 0.005 && last_t.elapsed().as_millis() > 50 {
                                last = p;
                                last_t = Instant::now();
                                tx.send(Msg::Progress(id, p)).ok();
                                ctx.request_repaint();
                            }
                        };
                        let r = convert::convert_file(
                            &path,
                            base.as_deref(),
                            &settings,
                            &mut prog,
                            &cancel,
                            &reserved,
                        )
                        .map_err(|e| e.to_string());
                        tx.send(Msg::Finished(id, r)).ok();
                        ctx.request_repaint();
                    }
                }));
            }
            for h in handles {
                let _ = h.join();
            }
            tx.send(Msg::BatchDone).ok();
            ctx.request_repaint();
        });
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui) {
        let enabled = !self.running;
        ui.add_enabled_ui(enabled, |ui| {
            ui.heading("Output");
            ui.add_space(4.0);

            egui::Grid::new("settings").num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
                ui.label("Sample rate");
                let rate_text = match self.rate {
                    RateChoice::Keep => "Keep original".to_string(),
                    RateChoice::Fixed(r) => rate_display(r),
                    RateChoice::Custom => "Custom…".to_string(),
                };
                egui::ComboBox::from_id_salt("rate")
                    .selected_text(rate_text)
                    .width(170.0)
                    .height(460.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.rate, RateChoice::Keep, "Keep original");
                        ui.separator();
                        for r in COMMON_RATES {
                            ui.selectable_value(&mut self.rate, RateChoice::Fixed(r), rate_display(r));
                        }
                        ui.separator();
                        ui.selectable_value(&mut self.rate, RateChoice::Custom, "Custom…");
                    });
                ui.end_row();

                if self.rate == RateChoice::Custom {
                    ui.label("");
                    ui.add(
                        egui::DragValue::new(&mut self.custom_rate)
                            .range(1_000..=1_536_000)
                            .speed(10.0)
                            .suffix(" Hz"),
                    );
                    ui.end_row();
                }

                ui.label("File type");
                egui::ComboBox::from_id_salt("container")
                    .selected_text(self.settings.container.label())
                    .width(170.0)
                    .show_ui(ui, |ui| {
                        for c in Container::ALL {
                            ui.selectable_value(&mut self.settings.container, c, c.label());
                        }
                    });
                ui.end_row();
                if let Some(f) = self.settings.format {
                    if !self.settings.container.supports(f) {
                        self.settings.format = Some(self.settings.container.coerce(f));
                    }
                }

                ui.label("Bit depth");
                let fmt_text = self.settings.format.map(|f| f.label()).unwrap_or("Keep original");
                egui::ComboBox::from_id_salt("format")
                    .selected_text(fmt_text)
                    .width(170.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.settings.format, None, "Keep original");
                        ui.separator();
                        for f in SampleFormat::ALL {
                            if self.settings.container.supports(f) {
                                ui.selectable_value(&mut self.settings.format, Some(f), f.label());
                            }
                        }
                    });
                ui.end_row();

            });

            ui.add_space(6.0);
            ui.checkbox(&mut self.settings.dither, "Dither when reducing bit depth")
                .on_hover_text("Adds TPDF dither when writing integer files from higher precision. Leave on unless you know you don't want it.");
            ui.add_enabled_ui(self.settings.container == Container::Wav, |ui| {
                ui.checkbox(&mut self.settings.keep_metadata, "Keep BWF timecode and iXML")
                    .on_hover_text("Copies bext, iXML and INFO chunks and rescales the start timecode to the new rate. WAV only.");
            });
            ui.checkbox(&mut self.settings.skip_matching, "Skip files already in this format");

            ui.add_space(10.0);
            ui.separator();
            ui.heading("Save to");
            ui.add_space(4.0);
            ui.radio_value(&mut self.out_mode, OutMode::Subfolder, "Subfolder next to each file");
            if self.out_mode == OutMode::Subfolder {
                ui.horizontal(|ui| {
                    ui.add_space(22.0);
                    ui.add(egui::TextEdit::singleline(&mut self.template).desired_width(150.0))
                        .on_hover_text("{rate} becomes e.g. 48k, {format} e.g. 24-bit, {type} e.g. wav");
                });
                self.sync_settings();
                let rate = self.settings.target_rate.unwrap_or(48_000);
                let fmt = self.settings.format.unwrap_or(SampleFormat::I24);
                if let Some(name) = convert::subfolder_name(&self.settings, rate, fmt) {
                    ui.horizontal(|ui| {
                        ui.add_space(22.0);
                        ui.label(RichText::new(format!("e.g. …/{name}/")).weak().small());
                    });
                }
            }
            ui.radio_value(&mut self.out_mode, OutMode::Folder, "One folder");
            if self.out_mode == OutMode::Folder {
                ui.horizontal(|ui| {
                    ui.add_space(22.0);
                    if ui.button("Choose…").clicked() {
                        if let Some(f) = rfd::FileDialog::new().pick_folder() {
                            self.out_folder = Some(f);
                        }
                    }
                    let t = self
                        .out_folder
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "No folder chosen".into());
                    ui.add(egui::Label::new(RichText::new(t).small()).truncate());
                });
            }

            ui.add_space(6.0);
            egui::Grid::new("misc").num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
                ui.label("If file exists");
                egui::ComboBox::from_id_salt("existing")
                    .selected_text(self.settings.existing.label())
                    .show_ui(ui, |ui| {
                        for e in Existing::ALL {
                            ui.selectable_value(&mut self.settings.existing, e, e.label());
                        }
                    });
                ui.end_row();
                ui.label("Files at once");
                let max = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).max(2);
                ui.add(egui::Slider::new(&mut self.jobs, 1..=max));
                ui.end_row();
            });
        });
        self.sync_settings();
    }

    fn table(&mut self, ui: &mut egui::Ui) {
        let settings = self.settings.clone();
        let mut clicked: Option<(usize, bool)> = None;
        let mut open: Option<PathBuf> = None;
        let mut remove: Option<usize> = None;
        let running = self.running;

        TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::remainder().at_least(180.0).clip(true))
            .column(Column::initial(80.0))
            .column(Column::initial(36.0))
            .column(Column::initial(100.0))
            .column(Column::initial(70.0))
            .column(Column::initial(95.0))
            .column(Column::initial(220.0).at_least(140.0).clip(true))
            .header(22.0, |mut h| {
                for t in [
                    "File", "Rate", "Ch", "Format", "Length", "Start TC", "Status",
                ] {
                    h.col(|ui| {
                        ui.strong(t);
                    });
                }
            })
            .body(|body| {
                body.rows(24.0, self.rows.len(), |mut row| {
                    let r = &self.rows[row.index()];
                    row.set_selected(r.selected);
                    row.col(|ui| {
                        ui.add(
                            egui::Label::new(
                                r.path.file_name().unwrap_or_default().to_string_lossy(),
                            )
                            .truncate(),
                        )
                        .on_hover_text(r.path.display().to_string());
                    });
                    let i = r.info.as_ref();
                    row.col(|ui| {
                        ui.label(i.map(|i| rate_display(i.sample_rate)).unwrap_or_default());
                    });
                    row.col(|ui| {
                        ui.label(i.map(|i| i.channels.to_string()).unwrap_or_default());
                    });
                    row.col(|ui| {
                        ui.label(i.map(|i| i.format_label()).unwrap_or_default());
                    });
                    row.col(|ui| {
                        ui.label(
                            i.and_then(|i| i.duration_secs())
                                .map(fmt_duration)
                                .unwrap_or_default(),
                        );
                    });
                    row.col(|ui| {
                        let tc = i.and_then(|i| {
                            i.meta
                                .time_reference()
                                .map(|t| format_time_of_day(t, i.sample_rate))
                        });
                        ui.label(tc.unwrap_or_default());
                    });
                    row.col(|ui| match &r.status {
                        Status::Probing => {
                            ui.spinner();
                        }
                        Status::Ready => {
                            if let Some(info) = i {
                                if settings.skip_matching && already_matches(info, &settings) {
                                    ui.label(RichText::new("already matches").weak());
                                } else {
                                    let (rate, fmt) = output_format(info, &settings);
                                    ui.label(
                                        RichText::new(format!(
                                            "to {} {} {}",
                                            rate_label(rate),
                                            fmt.short_label(),
                                            settings.container.ext().to_uppercase()
                                        ))
                                        .weak(),
                                    );
                                }
                            }
                        }
                        Status::Queued => {
                            ui.label(RichText::new("waiting").weak());
                        }
                        Status::Working => {
                            ui.add(
                                egui::ProgressBar::new(r.progress)
                                    .show_percentage()
                                    .desired_height(14.0),
                            );
                        }
                        Status::Done(_, w) if !w.is_empty() => {
                            ui.label(
                                RichText::new("✔ done (see log)")
                                    .color(Color32::from_rgb(230, 170, 40)),
                            )
                            .on_hover_text(w.join("\n"));
                        }
                        Status::Done(out, _) => {
                            ui.label(RichText::new("✔ done").color(Color32::LIGHT_GREEN))
                                .on_hover_text(out.display().to_string());
                        }
                        Status::Skipped(why) => {
                            ui.label(RichText::new(format!("skipped: {why}")).weak());
                        }
                        Status::Failed(e) => {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(e).color(Color32::from_rgb(230, 80, 80)),
                                )
                                .truncate(),
                            )
                            .on_hover_text(e);
                        }
                    });
                    let resp = row.response();
                    let id = r.id;
                    if resp.clicked() {
                        let multi = ui_modifiers(&resp);
                        clicked = Some((id, multi));
                    }
                    if resp.double_clicked() {
                        if let Status::Done(out, _) = &r.status {
                            open = out.parent().map(Path::to_path_buf);
                        }
                    }
                    let done_out = if let Status::Done(out, _) = &r.status {
                        Some(out.clone())
                    } else {
                        None
                    };
                    let src = r.path.clone();
                    resp.context_menu(|ui| {
                        if let Some(out) = &done_out {
                            if ui.button("Show converted file").clicked() {
                                open = out.parent().map(Path::to_path_buf);
                                ui.close_menu();
                            }
                        }
                        if ui.button("Show original").clicked() {
                            open = src.parent().map(Path::to_path_buf);
                            ui.close_menu();
                        }
                        if !running && ui.button("Remove from list").clicked() {
                            remove = Some(id);
                            ui.close_menu();
                        }
                    });
                });
            });

        if let Some((id, multi)) = clicked {
            for r in &mut self.rows {
                if r.id == id {
                    r.selected = !r.selected || !multi;
                } else if !multi {
                    r.selected = false;
                }
            }
        }
        if let Some(id) = remove {
            self.rows.retain(|r| r.id != id);
        }
        if let Some(dir) = open {
            open_folder(&dir);
        }
    }
}

/// Just enough Markdown for GitHub release notes: headings, bullets, bold markers and links.
fn render_note_line(ui: &mut egui::Ui, line: &str) {
    let t = line.trim_end();
    let clean = |s: &str| s.replace("**", "").replace('`', "");
    if t.trim().is_empty() {
        ui.add_space(4.0);
    } else if let Some(h) = t.trim_start().strip_prefix('#') {
        ui.label(RichText::new(clean(h.trim_start_matches('#').trim())).strong());
    } else if let Some(b) = t
        .trim_start()
        .strip_prefix("- ")
        .or_else(|| t.trim_start().strip_prefix("* "))
    {
        let text = clean(b);
        // GitHub's generated notes end bullets with a PR link; show it as a link.
        if let Some(i) = text.find("https://") {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("•  {}", text[..i].trim_end()));
                let url = text[i..].split_whitespace().next().unwrap_or("");
                ui.hyperlink_to(url.rsplit('/').next().unwrap_or(url), url);
            });
        } else {
            ui.label(format!("•  {text}"));
        }
    } else if t.trim_start().starts_with("https://") {
        let url = t.trim();
        ui.hyperlink(url);
    } else {
        ui.label(clean(t));
    }
}

fn ui_modifiers(resp: &egui::Response) -> bool {
    resp.ctx.input(|i| i.modifiers.command || i.modifiers.shift)
}

fn fmt_duration(s: f64) -> String {
    let s = s.round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn open_folder(dir: &Path) {
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(target_os = "windows")]
    let cmd = "explorer";
    #[cfg(all(unix, not(target_os = "macos")))]
    let cmd = "xdg-open";
    let _ = std::process::Command::new(cmd).arg(dir).spawn();
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_messages(ctx);

        // Drag and drop.
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if !dropped.is_empty() && !self.running {
            self.add_paths(dropped, ctx);
        }
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading("Sample Convert");
                ui.add_space(16.0);
                ui.add_enabled_ui(!self.running, |ui| {
                    if ui.button("Add files…").clicked() {
                        let exts: Vec<&str> = reader::AUDIO_EXTENSIONS.to_vec();
                        if let Some(files) = rfd::FileDialog::new()
                            .add_filter("Audio", &exts)
                            .pick_files()
                        {
                            self.add_paths(files, ctx);
                        }
                    }
                    if ui.button("Add folder…").clicked() {
                        if let Some(dirs) = rfd::FileDialog::new().pick_folders() {
                            self.add_paths(dirs, ctx);
                        }
                    }
                    ui.checkbox(&mut self.recursive, "Include subfolders");
                    ui.separator();
                    let any_sel = self.rows.iter().any(|r| r.selected);
                    if ui
                        .add_enabled(any_sel, egui::Button::new("Remove selected"))
                        .clicked()
                    {
                        self.rows.retain(|r| !r.selected);
                    }
                    let any_done = self
                        .rows
                        .iter()
                        .any(|r| matches!(r.status, Status::Done(..) | Status::Skipped(_)));
                    if ui
                        .add_enabled(any_done, egui::Button::new("Clear finished"))
                        .clicked()
                    {
                        self.rows
                            .retain(|r| !matches!(r.status, Status::Done(..) | Status::Skipped(_)));
                    }
                    if ui
                        .add_enabled(!self.rows.is_empty(), egui::Button::new("Clear all"))
                        .clicked()
                    {
                        self.rows.clear();
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    match &self.upd {
                        UpdState::Available(r) => {
                            let b = egui::Button::new(
                                RichText::new(format!("Update to {}", r.version))
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(40, 140, 80));
                            if ui.add(b).clicked() {
                                self.show_update = true;
                            }
                        }
                        UpdState::Downloading(_, p) => {
                            if ui.button(format!("Updating… {:.0}%", p * 100.0)).clicked() {
                                self.show_update = true;
                            }
                        }
                        UpdState::Checking { .. } | UpdState::Installing => {
                            ui.spinner();
                        }
                        _ => {
                            if ui.small_button("Check for updates").clicked() {
                                self.start_check(true, ctx);
                            }
                        }
                    }
                    ui.label(
                        RichText::new(format!("v{}", update::CURRENT_VERSION))
                            .weak()
                            .small(),
                    );
                });
            });
            ui.add_space(4.0);
        });

        egui::SidePanel::right("settings")
            .resizable(false)
            .exact_width(310.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_space(8.0);
                    self.settings_panel(ui);
                });
            });

        egui::TopBottomPanel::bottom("bottom").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let ready = self.rows.iter().filter(|r| r.info.is_some()).count();
                if self.running {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Cancel").size(16.0))
                                .min_size(egui::vec2(120.0, 32.0)),
                        )
                        .clicked()
                    {
                        self.cancel.store(true, Ordering::Relaxed);
                    }
                } else {
                    let label = if ready == 1 {
                        "Convert 1 file".to_string()
                    } else {
                        format!("Convert {ready} files")
                    };
                    let btn = egui::Button::new(RichText::new(label).size(16.0).strong())
                        .min_size(egui::vec2(160.0, 32.0))
                        .fill(Color32::from_rgb(40, 110, 200));
                    if ui.add_enabled(ready > 0 && !self.updating(), btn).clicked() {
                        self.start(ctx);
                    }
                }
                let total = self
                    .rows
                    .iter()
                    .filter(|r| {
                        !matches!(r.status, Status::Ready | Status::Probing) || self.running
                    })
                    .count();
                if self.running && total > 0 {
                    let sum: f32 = self
                        .rows
                        .iter()
                        .map(|r| match r.status {
                            Status::Done(..) | Status::Skipped(_) | Status::Failed(_) => 1.0,
                            Status::Working => r.progress,
                            _ => 0.0,
                        })
                        .sum();
                    let n = self
                        .rows
                        .iter()
                        .filter(|r| r.info.is_some() || matches!(r.status, Status::Failed(_)))
                        .count()
                        .max(1);
                    ui.add(
                        egui::ProgressBar::new(sum / n as f32)
                            .show_percentage()
                            .desired_height(20.0),
                    );
                }
            });
            ui.add_space(4.0);
            egui::CollapsingHeader::new(format!("Log ({})", self.log.len()))
                .default_open(false)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(140.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for (c, line) in &self.log {
                                ui.label(RichText::new(line).color(*c).monospace().small());
                            }
                        });
                    if ui.small_button("Clear log").clicked() {
                        self.log.clear();
                    }
                });
            ui.add_space(4.0);
        });

        self.update_window(ctx);

        egui::CentralPanel::default().show(ctx, |ui| {
            if self.rows.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("Drop audio files or folders here\n\nWAV / BWF / RF64 · AIFF · FLAC · MP3 · M4A · Ogg · CAF")
                            .size(18.0)
                            .weak(),
                    );
                });
            } else {
                self.table(ui);
            }
            if hovering {
                let rect = ui.max_rect();
                ui.painter().rect_filled(rect, 8.0, Color32::from_rgba_unmultiplied(40, 110, 200, 60));
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "Drop to add",
                    egui::FontId::proportional(24.0),
                    Color32::WHITE,
                );
            }
        });
    }
}
