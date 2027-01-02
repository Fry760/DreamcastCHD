use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Frame, Layout, Margin, RichText, Stroke, Vec2,
};

use crate::converter::{
    self, ConversionJob, InputFormat, Stage, WorkerEvent,
};
use crate::tools::ToolPaths;

const BG_DARK: Color32 = Color32::from_rgb(20, 23, 30);
const CARD_BG: Color32 = Color32::from_rgb(29, 34, 45);
const CARD_BG_HOVER: Color32 = Color32::from_rgb(40, 34, 34);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(48, 56, 72);
const ACCENT_ORANGE: Color32 = Color32::from_rgb(255, 107, 43);
const ACCENT_ORANGE_DIM: Color32 = Color32::from_rgb(180, 82, 38);
const ACCENT_BLUE: Color32 = Color32::from_rgb(78, 168, 222);
const ACCENT_GREEN: Color32 = Color32::from_rgb(74, 200, 128);
const ACCENT_YELLOW: Color32 = Color32::from_rgb(245, 194, 66);
const ACCENT_RED: Color32 = Color32::from_rgb(235, 87, 87);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(236, 240, 246);
const TEXT_MUTED: Color32 = Color32::from_rgb(148, 158, 176);

#[derive(Debug, Clone, PartialEq)]
enum JobStatus {
    Queued,
    Running(Stage),
    Done,
    Cancelled,
    Failed(String),
}

impl JobStatus {
    fn is_terminal(&self) -> bool {
        matches!(self, Self::Done | Self::Cancelled | Self::Failed(_))
    }

    fn is_active(&self) -> bool {
        matches!(self, Self::Running(_))
    }
}

struct JobView {
    job: ConversionJob,
    status: JobStatus,
    progress: f32,
    ratio_percent: Option<f32>,
    warnings: Vec<String>,
}

pub struct DreamcastChdApp {
    tools: ToolPaths,
    output_dir_override: Option<PathBuf>,
    jobs: Vec<JobView>,
    pending_queue: VecDeque<u64>,
    next_job_id: u64,
    active_job_id: Option<u64>,
    cancel_flag: Option<Arc<AtomicBool>>,
    event_tx: Sender<WorkerEvent>,
    event_rx: Receiver<WorkerEvent>,
    logs: Vec<String>,
    show_logs: bool,
    log_copied_until: Option<f64>,
    notice: Option<(String, bool)>, // (message, is_error)
}

impl DreamcastChdApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_theme(&cc.egui_ctx);
        let (event_tx, event_rx) = mpsc::channel();
        Self {
            tools: ToolPaths::detect(),
            output_dir_override: None,
            jobs: Vec::new(),
            pending_queue: VecDeque::new(),
            next_job_id: 1,
            active_job_id: None,
            cancel_flag: None,
            event_tx,
            event_rx,
            logs: Vec::new(),
            show_logs: false,
            log_copied_until: None,
            notice: None,
        }
    }

    fn append_log(&mut self, line: impl Into<String>) {
        const MAX_LOG_LINES: usize = 500;
        self.logs.push(line.into());
        if self.logs.len() > MAX_LOG_LINES {
            let drain_count = self.logs.len() - MAX_LOG_LINES;
            self.logs.drain(0..drain_count);
        }
    }

    fn enqueue_paths(&mut self, paths: Vec<PathBuf>) {
        let mut discovered: Vec<(PathBuf, bool)> = Vec::new(); // (path, from_folder)
        let mut skipped = 0usize;

        for path in paths {
            if path.is_dir() {
                let mut folder_files = Vec::new();
                collect_disc_images_recursive(&path, &mut folder_files);
                for f in folder_files {
                    discovered.push((f, true));
                }
            } else if path.is_file() {
                if InputFormat::from_path(&path).is_some() {
                    discovered.push((path, false));
                } else {
                    skipped += 1;
                }
            } else {
                skipped += 1;
            }
        }

        discovered.sort_by(|a, b| a.0.cmp(&b.0));
        discovered.dedup_by(|a, b| a.0 == b.0);

        let mut added = 0usize;
        let mut already_exists = 0usize;

        for (path, from_folder) in discovered {
            if self.jobs.iter().any(|j| j.job.input_path == path) {
                continue;
            }
            let Some(format) = InputFormat::from_path(&path) else {
                skipped += 1;
                continue;
            };
            // Folder scan is compression-only: never queue existing .chd files for extraction
            if from_folder && matches!(format, InputFormat::ChdExtract) {
                continue;
            }
            let output_path =
                converter::default_output_path(&path, self.output_dir_override.as_deref());
            // During folder scan, skip games whose target .chd already exists
            if from_folder && output_path.exists() {
                already_exists += 1;
                continue;
            }

            let id = self.next_job_id;
            self.next_job_id += 1;
            self.jobs.push(JobView {
                job: ConversionJob {
                    id,
                    input_path: path,
                    output_path,
                    format,
                },
                status: JobStatus::Queued,
                progress: 0.0,
                ratio_percent: None,
                warnings: Vec::new(),
            });
            self.pending_queue.push_back(id);
            added += 1;
        }

        if skipped > 0 && added == 0 && already_exists == 0 {
            self.notice = Some((
                "Unsupported file(s). Drop .cdi, .gdi, .cue, .iso, .toc, .zip, or .chd files."
                    .to_string(),
                true,
            ));
        } else if already_exists > 0 && added == 0 {
            self.notice = Some((
                format!("All {already_exists} disc image(s) in folder already have .chd files."),
                false,
            ));
        } else if already_exists > 0 {
            self.notice = Some((
                format!("Queued {added} file(s); skipped {already_exists} already converted."),
                false,
            ));
        } else if skipped > 0 {
            self.notice = Some((
                format!("Queued {added} file(s); skipped {skipped} unsupported item(s)."),
                false,
            ));
        } else if added > 0 {
            self.notice = None;
        }
    }

    fn poll_events(&mut self) {
        while let Ok(event) = self.event_rx.try_recv() {
            match event {
                WorkerEvent::Started { job_id } => {
                    if let Some(jv) = self.jobs.iter_mut().find(|j| j.job.id == job_id) {
                        jv.status = JobStatus::Running(Stage::Compressing);
                        jv.progress = 0.0;
                    }
                }
                WorkerEvent::Stage { job_id, stage } => {
                    if let Some(jv) = self.jobs.iter_mut().find(|j| j.job.id == job_id) {
                        if stage == Stage::CleaningUp {
                            jv.progress = 1.0;
                        }
                        jv.status = JobStatus::Running(stage);
                    }
                }
                WorkerEvent::Progress {
                    job_id,
                    fraction,
                    ratio_percent,
                } => {
                    if let Some(jv) = self.jobs.iter_mut().find(|j| j.job.id == job_id) {
                        jv.progress = fraction;
                        if ratio_percent.is_some() {
                            jv.ratio_percent = ratio_percent;
                        }
                    }
                }
                WorkerEvent::Log { job_id, line } => {
                    let prefix = self
                        .jobs
                        .iter()
                        .find(|j| j.job.id == job_id)
                        .and_then(|j| j.job.input_path.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or("job");
                    self.append_log(format!("[{prefix}] {line}"));
                }
                WorkerEvent::Warning { job_id, message } => {
                    if let Some(jv) = self.jobs.iter_mut().find(|j| j.job.id == job_id) {
                        if !jv.warnings.contains(&message) {
                            jv.warnings.push(message);
                        }
                    }
                }
                WorkerEvent::Finished {
                    job_id,
                    output_path,
                    ratio_percent,
                } => {
                    if let Some(jv) = self.jobs.iter_mut().find(|j| j.job.id == job_id) {
                        jv.status = JobStatus::Done;
                        jv.progress = 1.0;
                        if ratio_percent.is_some() {
                            jv.ratio_percent = ratio_percent;
                        }
                    }
                    self.append_log(format!("Done: {}", output_path.display()));
                    if self.active_job_id == Some(job_id) {
                        self.active_job_id = None;
                        self.cancel_flag = None;
                    }
                }
                WorkerEvent::Cancelled { job_id } => {
                    if let Some(jv) = self.jobs.iter_mut().find(|j| j.job.id == job_id) {
                        jv.status = JobStatus::Cancelled;
                    }
                    self.append_log("Conversion cancelled (temp files cleaned up).");
                    if self.active_job_id == Some(job_id) {
                        self.active_job_id = None;
                        self.cancel_flag = None;
                    }
                }
                WorkerEvent::Failed { job_id, error } => {
                    if let Some(jv) = self.jobs.iter_mut().find(|j| j.job.id == job_id) {
                        jv.status = JobStatus::Failed(error.clone());
                    }
                    self.append_log(format!("ERROR: {error}"));
                    self.show_logs = true;
                    if self.active_job_id == Some(job_id) {
                        self.active_job_id = None;
                        self.cancel_flag = None;
                    }
                }
            }
        }
    }

    fn start_next_if_idle(&mut self, ctx: &egui::Context) {
        if self.active_job_id.is_some() {
            return;
        }
        while let Some(next_id) = self.pending_queue.pop_front() {
            let Some(jv) = self.jobs.iter().find(|j| j.job.id == next_id) else {
                continue;
            };
            if jv.status != JobStatus::Queued {
                continue;
            }
            let job = jv.job.clone();
            let cancel = Arc::new(AtomicBool::new(false));
            self.active_job_id = Some(next_id);
            self.cancel_flag = Some(Arc::clone(&cancel));
            let ctx_clone = ctx.clone();
            converter::spawn_job(
                job,
                self.tools.clone(),
                self.event_tx.clone(),
                cancel,
                move || ctx_clone.request_repaint(),
            );
            break;
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if !dropped.is_empty() {
            self.enqueue_paths(dropped);
        }
    }

    fn pick_input_files(&mut self) {
        let picked = rfd::FileDialog::new()
            .set_title("Select disc image(s) to convert")
            .add_filter("Disc Images", &["cdi", "gdi", "cue", "iso", "toc", "zip", "chd", "CDI", "GDI", "CUE", "ISO", "TOC", "ZIP", "CHD"])
            .pick_files();
        if let Some(paths) = picked {
            self.enqueue_paths(paths);
        }
    }

    fn pick_input_folder(&mut self) {
        if let Some(folder) = rfd::FileDialog::new()
            .set_title("Select folder to scan for disc images")
            .pick_folder()
        {
            self.enqueue_paths(vec![folder]);
        }
    }

    fn pick_output_folder(&mut self) {
        if let Some(dir) = rfd::FileDialog::new()
            .set_title("Choose output folder for .chd files")
            .pick_folder()
        {
            self.output_dir_override = Some(dir.clone());
            // Update output path of still-queued items
            for jv in &mut self.jobs {
                if jv.status == JobStatus::Queued {
                    jv.job.output_path =
                        converter::default_output_path(&jv.job.input_path, Some(&dir));
                }
            }
        }
    }

    fn render_header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("RetroCHD")
                            .size(22.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                            .size(12.0)
                            .color(ACCENT_ORANGE_DIM),
                    );
                });
                ui.label(
                    RichText::new("Universal CHD converter for .cdi, .gdi, .cue, .iso, .toc, .zip & .chd")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
            });

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .small_button("↻")
                    .on_hover_text("Re-check tool locations")
                    .clicked()
                {
                    self.tools = ToolPaths::detect();
                }
                tool_pill(ui, "cdirip", self.tools.cdirip.as_deref());
                tool_pill(ui, "chdman", self.tools.chdman.as_deref());
            });
        });
    }

    fn render_output_bar(&mut self, ui: &mut egui::Ui) {
        Frame::new()
            .fill(CARD_BG)
            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Output:").size(12.5).color(TEXT_MUTED));
                    let path_text = match &self.output_dir_override {
                        Some(dir) => dir.display().to_string(),
                        None => "Same folder as source file".to_string(),
                    };
                    ui.label(RichText::new(path_text).size(12.5).color(TEXT_PRIMARY));

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.output_dir_override.is_some()
                            && ui.small_button("Reset").clicked()
                        {
                            self.output_dir_override = None;
                            for jv in &mut self.jobs {
                                if jv.status == JobStatus::Queued {
                                    jv.job.output_path =
                                        converter::default_output_path(&jv.job.input_path, None);
                                }
                            }
                        }
                        if ui.small_button("Scan Folder…").on_hover_text("Recursively scan a folder and subfolders for disc images").clicked() {
                            self.pick_input_folder();
                        }
                        if ui.small_button("Choose…").clicked() {
                            self.pick_output_folder();
                        }
                    });
                });
            });
    }

    fn render_drop_zone(&mut self, ui: &mut egui::Ui, is_hovering: bool) {
        let desired_height = if self.jobs.is_empty() { 200.0 } else { 116.0 };
        let (rect, response) = ui.allocate_exact_size(
            Vec2::new(ui.available_width(), desired_height),
            egui::Sense::click(),
        );

        let painter = ui.painter_at(rect);
        let fill = if is_hovering {
            CARD_BG_HOVER
        } else {
            CARD_BG
        };
        let stroke_color = if is_hovering {
            ACCENT_ORANGE
        } else if response.hovered() {
            ACCENT_ORANGE_DIM
        } else {
            BORDER_SUBTLE
        };

        painter.rect_filled(rect, CornerRadius::same(14), fill);
        paint_dashed_rounded_rect(
            &painter,
            rect.shrink(4.0),
            12.0,
            Stroke::new(if is_hovering { 2.0_f32 } else { 1.5_f32 }, stroke_color),
            8.0,
            6.0,
        );

        let center = rect.center();
        if is_hovering {
            painter.text(
                center - Vec2::new(0.0, 4.0),
                egui::Align2::CENTER_CENTER,
                "Drop to add to conversion queue",
                FontId::proportional(17.0),
                ACCENT_ORANGE,
            );
        } else {
            let title_y = center.y - if self.jobs.is_empty() { 22.0 } else { 16.0 };
            painter.text(
                egui::pos2(center.x, title_y),
                egui::Align2::CENTER_CENTER,
                "Drop disc images or folders here (.cdi, .gdi, .cue, .iso, .toc, .zip, .chd)",
                FontId::proportional(16.0),
                TEXT_PRIMARY,
            );
            painter.text(
                egui::pos2(center.x, title_y + 22.0),
                egui::Align2::CENTER_CENTER,
                "Click to browse, or drop multiple images to batch convert",
                FontId::proportional(12.0),
                TEXT_MUTED,
            );

            // Stylized badge strip in empty state
            if self.jobs.is_empty() {
                let badge_y = title_y + 52.0;
                painter.text(
                    egui::pos2(center.x, badge_y),
                    egui::Align2::CENTER_CENTER,
                    "PS1 · PS2 · Dreamcast · Saturn · Sega CD · PSP · 3DO · Neo Geo CD",
                    FontId::monospace(11.0),
                    ACCENT_ORANGE_DIM,
                );
            }
        }

        if response.clicked() {
            self.pick_input_files();
        }
    }

    fn render_jobs(&mut self, ui: &mut egui::Ui) {
        let has_terminal = self.jobs.iter().any(|j| j.status.is_terminal());

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("Queue ({})", self.jobs.len()))
                    .size(13.0)
                    .strong()
                    .color(TEXT_MUTED),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if has_terminal && ui.small_button("Clear Finished").clicked() {
                    self.jobs.retain(|j| !j.status.is_terminal());
                }
                if self.active_job_id.is_some()
                    && ui
                        .small_button(RichText::new("Cancel Active").color(ACCENT_RED))
                        .clicked()
                {
                    if let Some(flag) = &self.cancel_flag {
                        flag.store(true, Ordering::Relaxed);
                    }
                }
            });
        });

        let mut remove_id: Option<u64> = None;

        egui::ScrollArea::vertical()
            .id_salt("jobs_scroll")
            .max_height(if self.show_logs { 200.0 } else { 300.0 })
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for jv in &self.jobs {
                    Frame::new()
                        .fill(CARD_BG)
                        .stroke(Stroke::new(
                            1.0_f32,
                            if jv.status.is_active() {
                                ACCENT_ORANGE_DIM
                            } else {
                                BORDER_SUBTLE
                            },
                        ))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                format_badge(ui, jv.job.format);
                                let file_name = jv
                                    .job
                                    .input_path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("unknown");
                                ui.label(RichText::new(file_name).strong().color(TEXT_PRIMARY));

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if !jv.status.is_active() && ui.small_button("✕").clicked() {
                                        remove_id = Some(jv.job.id);
                                    }
                                    if jv.status == JobStatus::Done
                                        && ui
                                            .small_button("Reveal")
                                            .on_hover_text("Reveal output .chd in Finder")
                                            .clicked()
                                    {
                                        reveal_in_finder(&jv.job.output_path);
                                    }
                                    status_label(ui, &jv.status, jv.ratio_percent);
                                });
                            });

                            let out_name = jv.job.output_path.display().to_string();
                            ui.label(
                                RichText::new(format!("→ {out_name}"))
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                            );

                            ui.add_space(4.0);

                            match &jv.status {
                                JobStatus::Running(Stage::Extracting) => {
                                    let bar = egui::ProgressBar::new(1.0)
                                        .animate(true)
                                        .desired_height(10.0)
                                        .fill(ACCENT_BLUE)
                                        .text("Extracting tracks with cdirip…");
                                    ui.add(bar);
                                }
                                JobStatus::Running(Stage::RepackingDataData) => {
                                    let bar = egui::ProgressBar::new(1.0)
                                        .animate(true)
                                        .desired_height(10.0)
                                        .fill(ACCENT_BLUE)
                                        .text("Repacking Data/Data ISO (LBA 11702)…");
                                    ui.add(bar);
                                }
                                JobStatus::Running(Stage::BuildingCue) => {
                                    let bar = egui::ProgressBar::new(1.0)
                                        .animate(true)
                                        .desired_height(10.0)
                                        .fill(ACCENT_BLUE)
                                        .text("Building fixed.cue…");
                                    ui.add(bar);
                                }
                                JobStatus::Running(Stage::Compressing) => {
                                    let label = match jv.ratio_percent {
                                        Some(r) => format!("{:.1}%  (ratio {r:.1}%)", jv.progress * 100.0),
                                        None => format!("{:.1}%", jv.progress * 100.0),
                                    };
                                    let bar = egui::ProgressBar::new(jv.progress)
                                        .animate(jv.progress < 0.01)
                                        .desired_height(14.0)
                                        .fill(ACCENT_ORANGE)
                                        .text(label);
                                    ui.add(bar);
                                }
                                JobStatus::Running(Stage::CleaningUp) => {
                                    let bar = egui::ProgressBar::new(1.0)
                                        .desired_height(10.0)
                                        .fill(ACCENT_GREEN)
                                        .text("Cleaning up temp folder…");
                                    ui.add(bar);
                                }
                                JobStatus::Done => {
                                    let text = match jv.ratio_percent {
                                        Some(r) => format!("100%  ·  final ratio {r:.1}%"),
                                        None => "100%  ·  complete".to_string(),
                                    };
                                    let bar = egui::ProgressBar::new(1.0)
                                        .desired_height(10.0)
                                        .fill(ACCENT_GREEN)
                                        .text(text);
                                    ui.add(bar);
                                }
                                JobStatus::Failed(err) => {
                                    ui.label(
                                        RichText::new(err)
                                            .size(11.5)
                                            .color(ACCENT_RED),
                                    );
                                }
                                JobStatus::Queued | JobStatus::Cancelled => {}
                            }

                            for warning in &jv.warnings {
                                ui.add_space(4.0);
                                Frame::new()
                                    .fill(ACCENT_YELLOW.linear_multiply(0.14))
                                    .stroke(Stroke::new(
                                        1.0_f32,
                                        ACCENT_YELLOW.linear_multiply(0.65),
                                    ))
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(Margin::symmetric(8, 4))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(format!("⚠ {warning}"))
                                                .size(11.5)
                                                .color(ACCENT_YELLOW),
                                        );
                                    });
                            }
                        });
                    ui.add_space(6.0);
                }
            });

        if let Some(id) = remove_id {
            self.jobs.retain(|j| j.job.id != id);
            self.pending_queue.retain(|&q| q != id);
        }
    }

    fn render_log_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        let recently_copied = self
            .log_copied_until
            .map(|until| now < until)
            .unwrap_or(false);
        if recently_copied {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }

        ui.horizontal(|ui| {
            let label = if self.show_logs {
                "▾ Hide Log"
            } else {
                "▸ Show Log"
            };
            if ui.small_button(label).clicked() {
                self.show_logs = !self.show_logs;
            }
            if !self.logs.is_empty() {
                let copy_label = if recently_copied {
                    RichText::new("Copied!").color(ACCENT_GREEN)
                } else {
                    RichText::new("Copy Log")
                };
                if ui.small_button(copy_label).clicked() {
                    ctx.copy_text(self.logs.join("\n"));
                    self.log_copied_until = Some(now + 2.0);
                }
            }
            if self.show_logs && !self.logs.is_empty() && ui.small_button("Clear Log").clicked() {
                self.logs.clear();
                self.log_copied_until = None;
            }
        });

        if self.show_logs {
            Frame::new()
                .fill(Color32::from_rgb(14, 16, 22))
                .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(8))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("log_scroll")
                        .stick_to_bottom(true)
                        .max_height(140.0)
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            if self.logs.is_empty() {
                                ui.label(
                                    RichText::new("No log output yet.")
                                        .monospace()
                                        .size(11.0)
                                        .color(TEXT_MUTED),
                                );
                            } else {
                                for line in &self.logs {
                                    ui.label(
                                        RichText::new(line)
                                            .monospace()
                                            .size(11.0)
                                            .color(Color32::from_rgb(205, 214, 228)),
                                    );
                                }
                            }
                        });
                });
        }
    }
}

impl eframe::App for DreamcastChdApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_events();
        self.handle_dropped_files(ctx);
        self.start_next_if_idle(ctx);

        let is_hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG_DARK)
                    .inner_margin(Margin::same(18)),
            )
            .show(ctx, |ui| {
                self.render_header(ui);
                ui.add_space(12.0);
                self.render_output_bar(ui);
                ui.add_space(12.0);
                self.render_drop_zone(ui, is_hovering);

                if let Some((msg, is_error)) = &self.notice {
                    ui.add_space(8.0);
                    let color = if *is_error { ACCENT_RED } else { ACCENT_BLUE };
                    ui.label(RichText::new(msg).size(12.0).color(color));
                }

                if !self.jobs.is_empty() {
                    ui.add_space(14.0);
                    self.render_jobs(ui);
                }

                ui.add_space(10.0);
                self.render_log_panel(ui, ctx);
            });

        // Keep smooth animations alive while hovering or converting
        if is_hovering || self.active_job_id.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }
}

fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_DARK;
    visuals.panel_fill = BG_DARK;
    visuals.widgets.noninteractive.bg_fill = CARD_BG;
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(38, 44, 58);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(52, 60, 78);
    visuals.widgets.active.bg_fill = ACCENT_ORANGE_DIM;
    visuals.selection.bg_fill = ACCENT_ORANGE;
    ctx.set_visuals(visuals);
}

fn tool_pill(ui: &mut egui::Ui, name: &str, path: Option<&Path>) {
    let (dot_color, hover) = match path {
        Some(p) => (ACCENT_GREEN, format!("{name} found at {}", p.display())),
        None => (
            ACCENT_RED,
            format!("{name} not found in Resources/bin, /opt/homebrew/bin, /usr/local/bin, or PATH"),
        ),
    };

    let response = Frame::new()
        .fill(CARD_BG)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let (dot_rect, _) =
                    ui.allocate_exact_size(Vec2::splat(7.0), egui::Sense::hover());
                ui.painter().circle_filled(dot_rect.center(), 3.5, dot_color);
                ui.label(RichText::new(name).size(11.5).color(TEXT_PRIMARY));
            });
        })
        .response;

    response.on_hover_text(hover);
}

fn format_badge(ui: &mut egui::Ui, format: InputFormat) {
    let color = match format {
        InputFormat::Cdi => ACCENT_ORANGE,
        InputFormat::Gdi => ACCENT_BLUE,
        InputFormat::Cue | InputFormat::Toc => Color32::from_rgb(168, 130, 240),
        InputFormat::IsoCd | InputFormat::IsoDvd => Color32::from_rgb(72, 199, 178),
        InputFormat::ZipArchive => ACCENT_YELLOW,
        InputFormat::ChdExtract => ACCENT_GREEN,
    };
    Frame::new()
        .fill(color.linear_multiply(0.18))
        .stroke(Stroke::new(1.0_f32, color.linear_multiply(0.6)))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(
                RichText::new(format.label())
                    .size(10.0)
                    .strong()
                    .color(color),
            );
        });
}

fn status_label(ui: &mut egui::Ui, status: &JobStatus, ratio: Option<f32>) {
    let (text, color) = match status {
        JobStatus::Queued => ("Queued".to_string(), TEXT_MUTED),
        JobStatus::Running(Stage::Extracting) => ("Extracting".to_string(), ACCENT_BLUE),
        JobStatus::Running(Stage::RepackingDataData) => ("Repacking".to_string(), ACCENT_BLUE),
        JobStatus::Running(Stage::BuildingCue) => ("Building .cue".to_string(), ACCENT_BLUE),
        JobStatus::Running(Stage::Compressing) => ("Compressing".to_string(), ACCENT_ORANGE),
        JobStatus::Running(Stage::CleaningUp) => ("Cleaning up".to_string(), ACCENT_GREEN),
        JobStatus::Done => match ratio {
            Some(r) => (format!("Done ({r:.1}%)"), ACCENT_GREEN),
            None => ("Done".to_string(), ACCENT_GREEN),
        },
        JobStatus::Cancelled => ("Cancelled".to_string(), TEXT_MUTED),
        JobStatus::Failed(_) => ("Failed".to_string(), ACCENT_RED),
    };
    ui.label(RichText::new(text).size(11.5).strong().color(color));
}

fn reveal_in_finder(path: &Path) {
    let _ = Command::new("open").arg("-R").arg(path).spawn();
}

fn paint_dashed_rounded_rect(
    painter: &egui::Painter,
    rect: egui::Rect,
    radius: f32,
    stroke: Stroke,
    dash: f32,
    gap: f32,
) {
    let r = radius.min(rect.width() * 0.5).min(rect.height() * 0.5);
    let mut points = Vec::new();
    let corner_steps = 8;

    let corners = [
        (rect.right() - r, rect.top() + r, -std::f32::consts::FRAC_PI_2, 0.0),
        (rect.right() - r, rect.bottom() - r, 0.0, std::f32::consts::FRAC_PI_2),
        (
            rect.left() + r,
            rect.bottom() - r,
            std::f32::consts::FRAC_PI_2,
            std::f32::consts::PI,
        ),
        (
            rect.left() + r,
            rect.top() + r,
            std::f32::consts::PI,
            std::f32::consts::PI * 1.5,
        ),
    ];

    for (cx, cy, start, end) in corners {
        for i in 0..=corner_steps {
            let t = i as f32 / corner_steps as f32;
            let angle = start + (end - start) * t;
            points.push(egui::pos2(cx + r * angle.cos(), cy + r * angle.sin()));
        }
    }

    let n = points.len();
    let mut drawing = true;
    let mut remaining = dash;

    for i in 0..n {
        let a = points[i];
        let b = points[(i + 1) % n];
        let seg_vec = b - a;
        let seg_len = seg_vec.length();
        if seg_len < f32::EPSILON {
            continue;
        }
        let dir = seg_vec / seg_len;
        let mut cursor = 0.0;

        while cursor < seg_len {
            let step = remaining.min(seg_len - cursor);
            if drawing {
                let p0 = a + dir * cursor;
                let p1 = a + dir * (cursor + step);
                painter.line_segment([p0, p1], stroke);
            }
            cursor += step;
            remaining -= step;
            if remaining <= f32::EPSILON {
                drawing = !drawing;
                remaining = if drawing { dash } else { gap };
            }
        }
    }
}

fn collect_disc_images_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut subdirs: Vec<PathBuf> = Vec::new();
    let mut local_files: Vec<PathBuf> = Vec::new();

    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with('.') || n == "__MACOSX")
                .unwrap_or(false)
            {
                continue;
            }
            subdirs.push(p);
        } else if p.is_file() {
            local_files.push(p);
        }
    }

    let has_descriptor = local_files.iter().any(|p| {
        p.extension()
            .and_then(|e| e.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "gdi" | "cue" | "toc"))
            .unwrap_or(false)
    });

    for f in local_files {
        let Some(fmt) = InputFormat::from_path(&f) else {
            continue;
        };
        if matches!(fmt, InputFormat::ChdExtract) {
            continue;
        }
        if has_descriptor && matches!(fmt, InputFormat::IsoCd | InputFormat::IsoDvd) {
            continue;
        }
        out.push(f);
    }

    for sub in subdirs {
        collect_disc_images_recursive(&sub, out);
    }
}
