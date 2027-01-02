use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::cue;
use crate::tools::ToolPaths;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFormat { Cdi, Gdi, Cue, Toc, IsoCd, IsoDvd, ZipArchive, ChdExtract }

impl InputFormat {
    pub fn from_path(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "cdi" => Some(Self::Cdi),
            "gdi" => Some(Self::Gdi),
            "cue" => Some(Self::Cue),
            "toc" => Some(Self::Toc),
            "iso" => Some(detect_iso_format(path)),
            "zip" => Some(Self::ZipArchive),
            "chd" => Some(Self::ChdExtract),
            _ => None,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Cdi => "CDI", Self::Gdi => "GDI", Self::Cue => "CUE", Self::Toc => "TOC",
            Self::IsoCd => "ISO (CD)", Self::IsoDvd => "ISO (DVD)",
            Self::ZipArchive => "ZIP", Self::ChdExtract => "CHD -> BIN/ISO",
        }
    }
}

fn detect_iso_format(path: &Path) -> InputFormat {
    if fs::metadata(path).map(|m| m.len() > 850 * 1024 * 1024).unwrap_or(false) { return InputFormat::IsoDvd; }
    if let Ok(mut f) = fs::File::open(path) {
        use std::io::Seek;
        let mut pvd = [0u8; 512];
        if f.seek(std::io::SeekFrom::Start(0x8000)).is_ok() && f.read_exact(&mut pvd).is_ok() && pvd.windows(8).any(|w| w == b"PSP_GAME") {
            return InputFormat::IsoDvd;
        }
    }
    InputFormat::IsoCd
}

#[derive(Debug, Clone)]
pub struct ConversionJob {
    pub id: u64,
    pub input_path: PathBuf,
    pub output_path: PathBuf,
    pub format: InputFormat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    Extracting,
    RepackingDataData,
    BuildingCue,
    Compressing,
    CleaningUp,
}

#[derive(Debug, Clone)]
pub enum WorkerEvent {
    Started {
        job_id: u64,
    },
    Stage {
        job_id: u64,
        stage: Stage,
    },
    Progress {
        job_id: u64,
        /// 0.0..=1.0
        fraction: f32,
        ratio_percent: Option<f32>,
    },
    Log {
        job_id: u64,
        line: String,
    },
    Warning {
        job_id: u64,
        message: String,
    },
    Finished {
        job_id: u64,
        output_path: PathBuf,
        ratio_percent: Option<f32>,
    },
    Cancelled {
        job_id: u64,
    },
    Failed {
        job_id: u64,
        error: String,
    },
}

/// Removes a temporary directory automatically when dropped (on success, failure, or cancel).
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create() -> io::Result<Self> {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("dreamcast_chd_{pid}_{seq}_{nanos}"));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// Formats the temp directory path with a guaranteed trailing `/` for `cdirip`.
    fn path_with_trailing_slash(&self) -> String {
        let mut s = self.path.to_string_lossy().into_owned();
        if !s.ends_with('/') {
            s.push('/');
        }
        s
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

pub fn spawn_job(
    job: ConversionJob,
    tools: ToolPaths,
    tx: Sender<WorkerEvent>,
    cancel: Arc<AtomicBool>,
    repaint: impl Fn() + Send + 'static,
) {
    thread::spawn(move || {
        let job_id = job.id;
        let _ = tx.send(WorkerEvent::Started { job_id });
        repaint();

        match run_job(&job, &tools, &tx, &cancel, &repaint) {
            Ok(ratio_percent) => {
                let _ = tx.send(WorkerEvent::Finished {
                    job_id,
                    output_path: job.output_path,
                    ratio_percent,
                });
            }
            Err(JobError::Cancelled) => {
                let _ = tx.send(WorkerEvent::Cancelled { job_id });
            }
            Err(JobError::Failed(error)) => {
                let _ = tx.send(WorkerEvent::Failed { job_id, error });
            }
        }
        repaint();
    });
}

enum JobError {
    Cancelled,
    Failed(String),
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), JobError> {
    if cancel.load(Ordering::Relaxed) {
        Err(JobError::Cancelled)
    } else {
        Ok(())
    }
}

fn send_log(tx: &Sender<WorkerEvent>, job_id: u64, line: impl Into<String>, repaint: &dyn Fn()) {
    let _ = tx.send(WorkerEvent::Log {
        job_id,
        line: line.into(),
    });
    repaint();
}

fn run_job(
    job: &ConversionJob,
    tools: &ToolPaths,
    tx: &Sender<WorkerEvent>,
    cancel: &AtomicBool,
    repaint: &dyn Fn(),
) -> Result<Option<f32>, JobError> {
    let chdman = tools.chdman.as_ref().ok_or_else(|| {
        JobError::Failed(
            "chdman not found (checked Resources/bin, /opt/homebrew/bin, /usr/local/bin, PATH)."
                .to_string(),
        )
    })?;

    if let Some(parent) = job.output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                JobError::Failed(format!(
                    "Could not create output folder {}: {e}",
                    parent.display()
                ))
            })?;
        }
    }

    match job.format {
        InputFormat::Cdi => {
            let cdirip = tools.cdirip.as_ref().ok_or_else(|| {
                JobError::Failed(
                    "cdirip not found (checked Resources/bin, /opt/homebrew/bin, /usr/local/bin, PATH)."
                        .to_string(),
                )
            })?;

            check_cancelled(cancel)?;
            let temp_dir = TempDirGuard::create()
                .map_err(|e| JobError::Failed(format!("Could not create temp folder: {e}")))?;
            let dest_with_slash = temp_dir.path_with_trailing_slash();

            send_log(
                tx,
                job.id,
                format!(
                    "Running: cdirip \"{}\" \"{dest_with_slash}\"",
                    job.input_path.display()
                ),
                repaint,
            );
            let _ = tx.send(WorkerEvent::Stage {
                job_id: job.id,
                stage: Stage::Extracting,
            });
            repaint();

            let (track_meta, _) = run_logged_command(
                "cdirip",
                Command::new(cdirip)
                    .arg(&job.input_path)
                    .arg(&dest_with_slash),
                true,
                job.id,
                tx,
                cancel,
                repaint,
            )?;
            check_cancelled(cancel)?;
            if !track_meta.is_empty() {
                let mut sorted: Vec<_> = track_meta.values().collect();
                sorted.sort_by_key(|m| m.track_num);
                let summary: Vec<String> = sorted
                    .iter()
                    .map(|m| {
                        format!(
                            "Track {:02} ({}): size={} cut={} lba={} end={}",
                            m.track_num,
                            if m.type_str.is_empty() {
                                "unknown"
                            } else {
                                m.type_str.as_str()
                            },
                            m.size_sectors,
                            m.cut_sectors,
                            m.lba,
                            m.end_lba()
                        )
                    })
                    .collect();
                send_log(
                    tx,
                    job.id,
                    format!("Parsed cdirip layout: {}", summary.join(", ")),
                    repaint,
                );
            }

            let layout = cue::detect_cdi_layout(temp_dir.path()).map_err(JobError::Failed)?;

            let generated = match layout {
                cue::CdiLayout::DataData {
                    tdata01_iso,
                    tdata02_iso,
                } => {
                    let (gap_sectors, t1, t2) =
                        cue::compute_session_gap_sectors(&track_meta).map_err(JobError::Failed)?;
                    let _ = tx.send(WorkerEvent::Stage {
                        job_id: job.id,
                        stage: Stage::RepackingDataData,
                    });
                    send_log(
                        tx,
                        job.id,
                        format!(
                            "Detected Data/Data layout (Track 1 LBA {}, Track 2 LBA {}). Building LBA-0 bootable merged.iso...",
                            t1.lba, t2.lba
                        ),
                        repaint,
                    );
                    cue::build_lba0_boot_cue(
                        temp_dir.path(),
                        &tdata01_iso,
                        &tdata02_iso,
                        gap_sectors,
                        t2.lba as u32,
                    )
                    .map_err(JobError::Failed)?
                }
                cue::CdiLayout::AudioData | cue::CdiLayout::Other => {
                    if layout == cue::CdiLayout::AudioData {
                        send_log(
                            tx,
                            job.id,
                            "Detected standard Audio/Data layout (taudio01.wav present). Using V1 .cue logic.",
                            repaint,
                        );
                    }
                    let _ = tx.send(WorkerEvent::Stage {
                        job_id: job.id,
                        stage: Stage::BuildingCue,
                    });
                    repaint();
                    cue::build_fixed_cue_v1_audio_data(temp_dir.path())
                        .map_err(JobError::Failed)?
                }
            };

            send_log(
                tx,
                job.id,
                format!(
                    "Built fixed.cue with {} track(s):\n{}",
                    generated.track_count,
                    generated.cue_content.trim_end()
                ),
                repaint,
            );

            if cue::is_non_selfboot_single_track(temp_dir.path()) {
                let msg = "Non-self-boot single-track CDI detected (missing IP.BIN). This rip requires a Utopia Boot Disc or a self-boot source.".to_string();
                send_log(tx, job.id, format!("WARNING: {msg}"), repaint);
                let _ = tx.send(WorkerEvent::Warning {
                    job_id: job.id,
                    message: msg,
                });
                repaint();
            }

            if cue::detect_wince_boot_header(temp_dir.path()) {
                let msg = "Windows CE game detected — CDI-to-CHD may not boot; use a .GDI source if it fails.".to_string();
                send_log(tx, job.id, format!("WARNING: {msg}"), repaint);
                let _ = tx.send(WorkerEvent::Warning {
                    job_id: job.id,
                    message: msg,
                });
                repaint();
            }

            check_cancelled(cancel)?;
            let _ = tx.send(WorkerEvent::Stage {
                job_id: job.id,
                stage: Stage::Compressing,
            });
            repaint();

            let ratio = run_chdman(
                chdman,
                &generated.cue_path,
                &job.output_path,
                Some(temp_dir.path()),
                job.id,
                tx,
                cancel,
                repaint,
            )?;

            let _ = tx.send(WorkerEvent::Stage {
                job_id: job.id,
                stage: Stage::CleaningUp,
            });
            send_log(tx, job.id, "Cleaning up temp folder...", repaint);
            drop(temp_dir);

            Ok(ratio)
        }
        InputFormat::Gdi | InputFormat::Cue | InputFormat::Toc | InputFormat::IsoCd => {
            check_cancelled(cancel)?;
            let _ = tx.send(WorkerEvent::Stage { job_id: job.id, stage: Stage::Compressing });
            repaint();
            run_chdman_subcmd(chdman, "createcd", &job.input_path, &job.output_path, job.input_path.parent(), job.id, tx, cancel, repaint)
        }
        InputFormat::IsoDvd => {
            check_cancelled(cancel)?;
            let _ = tx.send(WorkerEvent::Stage { job_id: job.id, stage: Stage::Compressing });
            repaint();
            run_chdman_subcmd(chdman, "createdvd", &job.input_path, &job.output_path, job.input_path.parent(), job.id, tx, cancel, repaint)
        }
        InputFormat::ZipArchive => {
            check_cancelled(cancel)?;
            let tmp = TempDirGuard::create().map_err(|e| JobError::Failed(e.to_string()))?;
            let _ = tx.send(WorkerEvent::Stage { job_id: job.id, stage: Stage::Extracting });
            let disc = extract_zip_and_find_disc(&job.input_path, tmp.path(), cancel)?;
            let fmt = InputFormat::from_path(&disc).ok_or_else(|| JobError::Failed("Unsupported image in .zip".into()))?;
            let inner = ConversionJob { id: job.id, input_path: disc, output_path: job.output_path.clone(), format: fmt };
            run_job(&inner, tools, tx, cancel, repaint)
        }
        InputFormat::ChdExtract => {
            check_cancelled(cancel)?;
            let _ = tx.send(WorkerEvent::Stage { job_id: job.id, stage: Stage::Extracting });
            repaint();
            extract_chd_to_disc(chdman, &job.input_path, &job.output_path, job.id, tx, cancel, repaint)?;
            Ok(None)
        }
    }
}


fn apply_no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

fn run_logged_command(
    label: &str,
    cmd: &mut Command,
    parse_cdirip_tracks: bool,
    job_id: u64,
    tx: &Sender<WorkerEvent>,
    cancel: &AtomicBool,
    repaint: &dyn Fn(),
) -> Result<(HashMap<u32, cue::TrackMeta>, Vec<String>), JobError> {
    apply_no_window(cmd);
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| JobError::Failed(format!("Failed to launch {label}: {e}")))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let tx_out = tx.clone();
    let out_handle = thread::spawn(move || {
        let mut parsed: HashMap<u32, cue::TrackMeta> = HashMap::new();
        let mut out_tail: Vec<String> = Vec::new();
        if let Some(stream) = stdout {
            read_cr_lf_lines(stream, |line| {
                if !line.is_empty() {
                    if parse_cdirip_tracks {
                        if let Some(meta) = cue::parse_cdirip_track_line(&line) {
                            parsed.insert(meta.track_num, meta);
                        }
                    }
                    if out_tail.len() >= 15 {
                        out_tail.remove(0);
                    }
                    out_tail.push(line.clone());
                    let _ = tx_out.send(WorkerEvent::Log { job_id, line });
                }
            });
        }
        (parsed, out_tail)
    });

    let tx_err = tx.clone();
    let err_handle = thread::spawn(move || {
        let mut last_lines = Vec::new();
        if let Some(stream) = stderr {
            read_cr_lf_lines(stream, |line| {
                if !line.is_empty() {
                    if last_lines.len() >= 15 {
                        last_lines.remove(0);
                    }
                    last_lines.push(line.clone());
                    let _ = tx_err.send(WorkerEvent::Log { job_id, line });
                }
            });
        }
        last_lines
    });

    let status = wait_with_cancel(&mut child, cancel)?;
    let (parsed_tracks, stdout_tail) = out_handle.join().unwrap_or_default();
    let stderr_tail = err_handle.join().unwrap_or_default();
    repaint();

    if !status.success() {
        let detail = if !stderr_tail.is_empty() {
            format!("{label} failed ({status}): {}", stderr_tail.join(" | "))
        } else if !stdout_tail.is_empty() {
            format!("{label} failed ({status}): {}", stdout_tail.join(" | "))
        } else {
            format!("{label} exited with status {status}")
        };
        return Err(JobError::Failed(detail));
    }

    Ok((parsed_tracks, stderr_tail))
}

#[allow(clippy::too_many_arguments)]
fn run_chdman(chdman: &Path, input_path: &Path, output_path: &Path, work_dir: Option<&Path>, job_id: u64, tx: &Sender<WorkerEvent>, cancel: &AtomicBool, repaint: &dyn Fn()) -> Result<Option<f32>, JobError> {
    run_chdman_subcmd(chdman, "createcd", input_path, output_path, work_dir, job_id, tx, cancel, repaint)
}

fn run_chdman_subcmd(chdman: &Path, subcmd: &str, input_path: &Path, output_path: &Path, work_dir: Option<&Path>, job_id: u64, tx: &Sender<WorkerEvent>, cancel: &AtomicBool, repaint: &dyn Fn()) -> Result<Option<f32>, JobError> {
    send_log(tx, job_id, format!("Running: chdman {subcmd} -i {} -o {} -f", input_path.display(), output_path.display()), repaint);
    let mut cmd = Command::new(chdman);
    cmd.arg(subcmd)
        .arg("-i")
        .arg(input_path)
        .arg("-o")
        .arg(output_path)
        .arg("-f")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(dir) = work_dir {
        if !dir.as_os_str().is_empty() {
            cmd.current_dir(dir);
        }
    }

    apply_no_window(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| JobError::Failed(format!("Failed to launch chdman: {e}")))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let final_ratio = Arc::new(std::sync::Mutex::new(None::<f32>));

    let spawn_reader = |stream: Box<dyn Read + Send>, capture_errors: bool| {
        let tx = tx.clone();
        let final_ratio = Arc::clone(&final_ratio);
        thread::spawn(move || {
            let mut tail = Vec::new();
            read_cr_lf_lines(stream, |line| {
                if line.is_empty() {
                    return;
                }
                if let Some((fraction, ratio)) = parse_chdman_progress(&line) {
                    if let Some(r) = ratio {
                        if let Ok(mut guard) = final_ratio.lock() {
                            *guard = Some(r);
                        }
                    }
                    let _ = tx.send(WorkerEvent::Progress {
                        job_id,
                        fraction,
                        ratio_percent: ratio,
                    });
                } else if let Some(ratio) = parse_chdman_complete(&line) {
                    if let Some(r) = ratio {
                        if let Ok(mut guard) = final_ratio.lock() {
                            *guard = Some(r);
                        }
                    }
                    let _ = tx.send(WorkerEvent::Progress {
                        job_id,
                        fraction: 1.0,
                        ratio_percent: ratio,
                    });
                    let _ = tx.send(WorkerEvent::Log { job_id, line });
                } else {
                    if capture_errors {
                        if tail.len() >= 15 {
                            tail.remove(0);
                        }
                        tail.push(line.clone());
                    }
                    let _ = tx.send(WorkerEvent::Log { job_id, line });
                }
            });
            tail
        })
    };

    let out_handle = stdout.map(|s| spawn_reader(Box::new(s), false));
    let err_handle = stderr.map(|s| spawn_reader(Box::new(s), true));

    let status = wait_with_cancel(&mut child, cancel)?;
    if let Some(h) = out_handle {
        let _ = h.join();
    }
    let stderr_tail = err_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    repaint();

    if !status.success() {
        let detail = if stderr_tail.is_empty() {
            format!("chdman exited with status {status}")
        } else {
            format!("chdman failed ({status}): {}", stderr_tail.join(" | "))
        };
        return Err(JobError::Failed(detail));
    }

    let ratio = final_ratio.lock().ok().and_then(|g| *g);
    Ok(ratio)
}

fn wait_with_cancel(child: &mut Child, cancel: &AtomicBool) -> Result<std::process::ExitStatus, JobError> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(JobError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(JobError::Failed(format!("Failed while waiting for process: {e}"))),
        }
    }
}

/// Reads chunks from a stream and emits lines delimited by `\r` or `\n`.
/// Needed because `chdman` updates progress in place using carriage returns (`\r`).
fn read_cr_lf_lines<R: Read>(mut reader: R, mut on_line: impl FnMut(String)) {
    let mut chunk = [0u8; 4096];
    let mut line_buf: Vec<u8> = Vec::with_capacity(256);

    loop {
        match reader.read(&mut chunk) {
            Ok(0) => {
                if !line_buf.is_empty() {
                    let s = String::from_utf8_lossy(&line_buf).trim().to_string();
                    if !s.is_empty() {
                        on_line(s);
                    }
                }
                break;
            }
            Ok(n) => {
                for &byte in &chunk[..n] {
                    if byte == b'\r' || byte == b'\n' {
                        if !line_buf.is_empty() {
                            let s = String::from_utf8_lossy(&line_buf).trim().to_string();
                            line_buf.clear();
                            if !s.is_empty() {
                                on_line(s);
                            }
                        }
                    } else {
                        line_buf.push(byte);
                    }
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

/// Parses lines like: `Compressing, 42.3% complete... (ratio=61.5%)`
pub fn parse_chdman_progress(line: &str) -> Option<(f32, Option<f32>)> {
    let after = line.strip_prefix("Compressing, ").or_else(|| line.strip_prefix("Extracting, "))?;
    let pct_pos = after.find('%')?;
    let pct_str = after[..pct_pos].trim();
    let pct: f32 = pct_str.parse().ok()?;
    let fraction = (pct / 100.0).clamp(0.0, 1.0);

    let ratio = after.find("ratio=").and_then(|idx| {
        let rest = &after[idx + "ratio=".len()..];
        let end = rest.find('%')?;
        rest[..end].trim().parse::<f32>().ok()
    });

    Some((fraction, ratio))
}

/// Parses lines like: `Compression complete ... final ratio = 58.2%`
pub fn parse_chdman_complete(line: &str) -> Option<Option<f32>> {
    if !line.starts_with("Compression complete") && !line.starts_with("Extraction complete") {
        return None;
    }
    let ratio = line.find("final ratio =").and_then(|idx| {
        let rest = &line[idx + "final ratio =".len()..];
        let end = rest.find('%')?;
        rest[..end].trim().parse::<f32>().ok()
    });
    Some(ratio)
}

pub fn default_output_path(input: &Path, output_dir_override: Option<&Path>) -> PathBuf {
    let stem = input
        .file_stem()
        .unwrap_or_else(|| std::ffi::OsStr::new("output"));
    let mut name = stem.to_os_string();
    if input.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("chd")).unwrap_or(false) { name.push("_extracted"); } else { name.push(".chd"); }
    match output_dir_override {
        Some(dir) => dir.join(name),
        None => match input.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
            _ => PathBuf::from(name),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chdman_progress_line() {
        let line = "Compressing, 42.3% complete... (ratio=61.5%)";
        let (frac, ratio) = parse_chdman_progress(line).unwrap();
        assert!((frac - 0.423).abs() < 1e-4);
        assert_eq!(ratio, Some(61.5));
    }

    #[test]
    fn parses_chdman_complete_line() {
        let line = "Compression complete ... final ratio = 58.2%";
        assert_eq!(parse_chdman_complete(line), Some(Some(58.2)));
    }

    #[test]
    fn reads_carriage_return_delimited_progress() {
        let data = b"Input file: foo.cue\rCompressing, 10.0% complete... (ratio=50.0%)\rCompressing, 55.5% complete... (ratio=48.1%)\nCompression complete ... final ratio = 47.0%\n";
        let mut lines = Vec::new();
        read_cr_lf_lines(&data[..], |line| lines.push(line));
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[1], "Compressing, 10.0% complete... (ratio=50.0%)");
        assert_eq!(lines[2], "Compressing, 55.5% complete... (ratio=48.1%)");
        assert_eq!(lines[3], "Compression complete ... final ratio = 47.0%");
    }

    #[test]
    fn temp_dir_guard_adds_trailing_slash_and_cleans_up() {
        let path = {
            let guard = TempDirGuard::create().unwrap();
            let s = guard.path_with_trailing_slash();
            assert!(s.ends_with('/'));
            assert!(guard.path().exists());
            fs::write(guard.path().join("taudio01.wav"), b"test").unwrap();
            guard.path().to_path_buf()
        };
        assert!(!path.exists());
    }

    #[test]
    fn detects_supported_formats_case_insensitively() {
        assert_eq!(InputFormat::from_path(Path::new("Game.CDI")), Some(InputFormat::Cdi));
        assert_eq!(InputFormat::from_path(Path::new("Game.gdi")), Some(InputFormat::Gdi));
        assert_eq!(InputFormat::from_path(Path::new("Game.CuE")), Some(InputFormat::Cue));
        assert_eq!(InputFormat::from_path(Path::new("Game.iso")), None);
    }

    #[test]
    fn builds_default_output_path() {
        assert_eq!(
            default_output_path(Path::new("/roms/Sonic.cdi"), None),
            PathBuf::from("/roms/Sonic.chd")
        );
        assert_eq!(
            default_output_path(Path::new("/roms/Sonic.cdi"), Some(Path::new("/out"))),
            PathBuf::from("/out/Sonic.chd")
        );
    }
}

fn extract_zip_and_find_disc(zip_path: &Path, dest_dir: &Path, cancel: &AtomicBool) -> Result<PathBuf, JobError> {
    let file = fs::File::open(zip_path).map_err(|e| JobError::Failed(e.to_string()))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| JobError::Failed(e.to_string()))?;
    let mut files = Vec::new();
    for i in 0..archive.len() {
        check_cancelled(cancel)?;
        let mut entry = archive.by_index(i).map_err(|e| JobError::Failed(e.to_string()))?;
        let Some(rel) = entry.enclosed_name() else { continue; };
        let out = dest_dir.join(rel);
        if entry.is_dir() { fs::create_dir_all(&out).map_err(|e| JobError::Failed(e.to_string()))?; }
        else {
            if let Some(p) = out.parent() { fs::create_dir_all(p).map_err(|e| JobError::Failed(e.to_string()))?; }
            let mut f = fs::File::create(&out).map_err(|e| JobError::Failed(e.to_string()))?;
            io::copy(&mut entry, &mut f).map_err(|e| JobError::Failed(e.to_string()))?;
            files.push(out);
        }
    }
    for ext in ["gdi", "cue", "toc", "cdi", "iso"] {
        if let Some(p) = files.iter().find(|p| p.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case(ext)).unwrap_or(false)) {
            return Ok(p.clone());
        }
    }
    Err(JobError::Failed("No supported disc image found inside .zip".into()))
}

fn extract_chd_to_disc(chdman: &Path, input_chd: &Path, output_dir: &Path, job_id: u64, tx: &Sender<WorkerEvent>, cancel: &AtomicBool, repaint: &dyn Fn()) -> Result<(), JobError> {
    let mut info = Command::new(chdman);
    info.arg("info").arg("-i").arg(input_chd);
    apply_no_window(&mut info);
    let out = info.output().map_err(|e| JobError::Failed(e.to_string()))?;
    let is_dvd = String::from_utf8_lossy(&out.stdout).contains("DVD");
    fs::create_dir_all(output_dir).map_err(|e| JobError::Failed(e.to_string()))?;
    let stem = input_chd.file_stem().and_then(|s| s.to_str()).unwrap_or("disc");
    let (sub, target) = if is_dvd { ("extractdvd", output_dir.join(format!("{stem}.iso"))) } else { ("extractcd", output_dir.join(format!("{stem}.cue"))) };
    run_chdman_subcmd(chdman, sub, input_chd, &target, Some(output_dir), job_id, tx, cancel, repaint)?;
    Ok(())
}
