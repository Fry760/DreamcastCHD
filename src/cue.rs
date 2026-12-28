static SESSION2_LBA: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    /// taudio*.wav -> WAVE / AUDIO
    AudioWav,
    /// tdata*.iso -> BINARY / MODE1/2048
    DataMode1_2048,
    /// tdata*.bin -> BINARY / MODE2/2352
    DataMode2_2352,
}

impl TrackKind {
    pub fn file_type(self) -> &'static str {
        match self {
            TrackKind::AudioWav => "WAVE",
            TrackKind::DataMode1_2048 | TrackKind::DataMode2_2352 => "BINARY",
        }
    }

    pub fn track_mode(self) -> &'static str {
        match self {
            TrackKind::AudioWav => "AUDIO",
            TrackKind::DataMode1_2048 => "MODE1/2048",
            TrackKind::DataMode2_2352 => "MODE2/2352",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackEntry {
    pub parsed_number: Option<u32>,
    pub file_name: String,
    pub kind: TrackKind,
}

#[derive(Debug, Clone)]
pub struct GeneratedCue {
    pub cue_path: PathBuf,
    pub cue_content: String,
    pub track_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CdiLayout {
    /// `taudio01.wav` exists — standard Audio/Data (exact V1 `.cue` logic).
    AudioData,
    /// `tdata01.iso` and `tdata02.iso` exist with no `taudio01.wav` — Data/Data repack.
    DataData {
        tdata01_iso: PathBuf,
        tdata02_iso: PathBuf,
    },
    /// Neither marker found — fall back to V1 `.cue` builder.
    Other,
}

/// Detects whether a `cdirip` extraction directory is Audio/Data or Data/Data.
pub fn detect_cdi_layout(temp_dir: &Path) -> Result<CdiLayout, String> {
    let entries = fs::read_dir(temp_dir)
        .map_err(|e| format!("Failed to read temp folder {}: {e}", temp_dir.display()))?;

    let mut has_taudio01_wav = false;
    let mut tdata01_iso: Option<PathBuf> = None;
    let mut tdata02_iso: Option<PathBuf> = None;

    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to inspect temp folder entry: {e}"))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        match name.to_ascii_lowercase().as_str() {
            "taudio01.wav" => has_taudio01_wav = true,
            "tdata01.iso" => tdata01_iso = Some(path),
            "tdata02.iso" => tdata02_iso = Some(path),
            _ => {}
        }
    }

    if has_taudio01_wav {
        Ok(CdiLayout::AudioData)
    } else if let (Some(t1), Some(t2)) = (tdata01_iso, tdata02_iso) {
        Ok(CdiLayout::DataData {
            tdata01_iso: t1,
            tdata02_iso: t2,
        })
    } else {
        Ok(CdiLayout::Other)
    }
}

/// Track metadata parsed from `cdirip` stdout (`Saving Track:` lines).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackMeta {
    pub track_num: u32,
    pub type_str: String,
    pub size_sectors: u64,
    pub cut_sectors: u64,
    pub lba: u64,
}

impl TrackMeta {
    pub fn end_lba(&self) -> u64 {
        self.lba
            .saturating_add(self.size_sectors)
            .saturating_add(self.cut_sectors)
    }
}

/// Parses a `cdirip` stdout track line, e.g.:
/// `Saving  Track:  1  Type: Mode2/2336  Size: 45000  LBA: 0`
/// `Track:  2  Type: Audio/2352  Pregap: 150  Size: 12000  LBA: 56400  [cut: 2]`
pub fn parse_cdirip_track_line(line: &str) -> Option<TrackMeta> {
    let track_num = parse_labeled_u64(line, "track:")? as u32;
    let size_sectors = parse_labeled_u64(line, "size:")?;
    let lba = parse_labeled_u64(line, "lba:")?;
    let cut_sectors = parse_labeled_u64(line, "cut:").unwrap_or(0);
    let type_str = parse_labeled_token(line, "type:").unwrap_or_default();
    if track_num == 0 || track_num > 99 {
        return None;
    }
    Some(TrackMeta {
        track_num,
        type_str,
        size_sectors,
        cut_sectors,
        lba,
    })
}

fn parse_labeled_u64(line: &str, label_lower: &str) -> Option<u64> {
    let lower = line.to_ascii_lowercase();
    let idx = lower.find(label_lower)?;
    let after = &lower[idx + label_lower.len()..];
    let trimmed = after.trim_start();
    let digits_len = trimmed
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digits_len == 0 {
        return None;
    }
    trimmed[..digits_len].parse::<u64>().ok()
}

fn parse_labeled_token(line: &str, label_lower: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let idx = lower.find(label_lower)?;
    let orig_after = &line[idx + label_lower.len()..];
    let trimmed = orig_after.trim_start();
    let token = trimmed.split_whitespace().next()?;
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

/// Computes `gap_sectors = track2_lba - (track1_lba + track1_size + track1_cut)`.
pub fn compute_session_gap_sectors(
    track_meta: &HashMap<u32, TrackMeta>,
) -> Result<(u64, &TrackMeta, &TrackMeta), String> {
    let t1 = track_meta.get(&1).ok_or_else(|| {
        "Missing Track 1 metadata (Size/LBA) from cdirip stdout; cannot align merged.iso."
            .to_string()
    })?;
    let t2 = track_meta.get(&2).ok_or_else(|| {
        "Missing Track 2 metadata (Size/LBA) from cdirip stdout; cannot align merged.iso."
            .to_string()
    })?;
    let t1_end = t1.end_lba();
    if t2.lba < t1_end {
        return Err(format!(
            "Invalid track layout from cdirip: Track 2 LBA ({}) is before Track 1 end ({t1_end}).",
            t2.lba
        ));
    }
    Ok((t2.lba - t1_end, t1, t2))
}

/// Stitches `tdata01.iso` + (`gap_sectors * 2048` zero bytes) + `tdata02.iso` into `merged_iso`
/// so Session 2's ISO9660 directory table aligns to its exact LBA offset (`track2_lba * 2048`).
/// Then reads bytes `0x8000..0x10000` (32768..65536) from `tdata02.iso` and overwrites
/// `0x8000..0x10000` of `merged.iso` so `7z` reads Session 2's real ISO9660 directory tree.
///
/// Returns `(total_bytes, patched_vd_bytes)`.
pub fn build_merged_iso(
    tdata01_iso: &Path,
    tdata02_iso: &Path,
    gap_sectors: u64,
    merged_iso: &Path,
) -> Result<(u64, usize), String> {
    const SECTOR_SIZE: u64 = 2048;
    const VD_OFFSET: u64 = 32_768; // 0x8000

    let mut out = OpenOptions::new()
        .create(true)
        .write(true)
        .read(true)
        .truncate(true)
        .open(merged_iso)
        .map_err(|e| format!("Failed to create {}: {e}", merged_iso.display()))?;

    let mut f1 = File::open(tdata01_iso)
        .map_err(|e| format!("Failed to open {}: {e}", tdata01_iso.display()))?;
    let written_1 = io::copy(&mut f1, &mut out)
        .map_err(|e| format!("Failed to copy {} into merged.iso: {e}", tdata01_iso.display()))?;

    let gap_bytes = gap_sectors
        .checked_mul(SECTOR_SIZE)
        .ok_or_else(|| format!("Session gap overflowed u64: {gap_sectors} sectors"))?;
    let mut remaining = gap_bytes;
    let zeros = vec![0u8; (1024 * 1024).min(remaining as usize).max(1)];
    while remaining > 0 {
        let to_write = (zeros.len() as u64).min(remaining) as usize;
        out.write_all(&zeros[..to_write])
            .map_err(|e| format!("Failed to write session gap zeros to merged.iso: {e}"))?;
        remaining -= to_write as u64;
    }

    let session2_offset = written_1 + gap_bytes;
    let mut f2 = File::open(tdata02_iso)
        .map_err(|e| format!("Failed to open {}: {e}", tdata02_iso.display()))?;
    let written_2 = io::copy(&mut f2, &mut out)
        .map_err(|e| format!("Failed to copy {} into merged.iso: {e}", tdata02_iso.display()))?;

    // Read bytes 32768..65536 (0x8000..0x10000) from tdata02.iso and overwrite bytes
    // 32768..65536 of merged.iso so 7z reads Session 2's real ISO9660 directory tree.
    let mut patched_vd_bytes = 0usize;
    if written_2 > VD_OFFSET {
        f2.seek(SeekFrom::Start(VD_OFFSET))
            .map_err(|e| format!("Failed to seek 0x8000 in {}: {e}", tdata02_iso.display()))?;
        let mut vd_buf = Vec::new();
        f2.read_to_end(&mut vd_buf)
            .map_err(|e| format!("Failed to read directory tree from {}: {e}", tdata02_iso.display()))?;
        if !vd_buf.is_empty() {
            out.seek(SeekFrom::Start(VD_OFFSET))
                .map_err(|e| format!("Failed to seek 0x8000 in merged.iso: {e}"))?;
            out.write_all(&vd_buf)
                .map_err(|e| format!("Failed to patch directory tree in merged.iso: {e}"))?;
            patched_vd_bytes = vd_buf.len();
        }
    }

    out.flush()
        .map_err(|e| format!("Failed to flush {}: {e}", merged_iso.display()))?;

    Ok((session2_offset + written_2, patched_vd_bytes))
}

/// Returns `true` if `dir` exists and contains at least one entry.
pub fn dir_has_entries(dir: &Path) -> Result<bool, String> {
    let mut entries = fs::read_dir(dir)
        .map_err(|e| format!("Failed to inspect {}: {e}", dir.display()))?;
    match entries.next() {
        Some(Ok(_)) => Ok(true),
        Some(Err(e)) => Err(format!("Failed to read entry in {}: {e}", dir.display())),
        None => Ok(false),
    }
}

/// Pure-Rust ISO9660 extractor that reads the Primary Volume Descriptor at offset `0x8000`
/// of `iso_path` and recursively extracts all files into `dest_dir`.
///
/// Returns the number of extracted files.
pub fn extract_iso9660(iso_path: &Path, dest_dir: &Path) -> Result<usize, String> {
    const SECTOR_SIZE: usize = 2048;
    const PVD_OFFSET: u64 = 0x8000;
    const ROOT_DIR_RECORD_OFFSET: usize = 156;
    const ROOT_DIR_RECORD_LEN: usize = 34;

    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("Failed to create {}: {e}", dest_dir.display()))?;

    let mut iso = File::open(iso_path)
        .map_err(|e| format!("Failed to open {}: {e}", iso_path.display()))?;
    let iso_len = iso
        .metadata()
        .map_err(|e| format!("Failed to stat {}: {e}", iso_path.display()))?
        .len();

    if iso_len < PVD_OFFSET + SECTOR_SIZE as u64 {
        return Err(format!(
            "{} is too small ({iso_len} bytes) to contain an ISO9660 Primary Volume Descriptor at 0x8000.",
            iso_path.display()
        ));
    }

    let mut pvd = [0u8; SECTOR_SIZE];
    iso.seek(SeekFrom::Start(PVD_OFFSET))
        .map_err(|e| format!("Failed to seek to 0x8000 in {}: {e}", iso_path.display()))?;
    iso.read_exact(&mut pvd)
        .map_err(|e| format!("Failed to read PVD at 0x8000 in {}: {e}", iso_path.display()))?;

    if pvd[0] != 0x01 || &pvd[1..6] != b"CD001" {
        return Err(format!(
            "Invalid ISO9660 Primary Volume Descriptor at 0x8000 in {} (type=0x{:02X}, id={:?}).",
            iso_path.display(),
            pvd[0],
            String::from_utf8_lossy(&pvd[1..6])
        ));
    }

    let mut copy_buf = vec![0u8; 256 * 1024];
    let mut file_count = 0usize;

    // Try PVD (0x8000) and SVD/Joliet (0x8800), plus session-relative LBA fallback
    for desc_offset in [0x8000u64, 0x8800u64] {
        if iso_len < desc_offset + SECTOR_SIZE as u64 {
            continue;
        }
        let mut vd = [0u8; SECTOR_SIZE];
        iso.seek(SeekFrom::Start(desc_offset))
            .map_err(|e| format!("Failed to seek VD: {e}"))?;
        if iso.read_exact(&mut vd).is_err() {
            continue;
        }
        if (vd[0] != 0x01 && vd[0] != 0x02) || &vd[1..6] != b"CD001" {
            continue;
        }
        let is_joliet = vd[0] == 0x02;
        let root = &vd[ROOT_DIR_RECORD_OFFSET..ROOT_DIR_RECORD_OFFSET + ROOT_DIR_RECORD_LEN];
        let root_lba = u32::from_le_bytes(root[2..6].try_into().unwrap());
        let root_len = u32::from_le_bytes(root[10..14].try_into().unwrap());
        if root_len == 0 {
            continue;
        }

        let mut visited_dirs: HashSet<u32> = HashSet::new();
        walk_iso_dir_ex(
            &mut iso,
            iso_len,
            root_lba,
            root_len,
            dest_dir,
            0,
            is_joliet,
            &mut visited_dirs,
            &mut copy_buf,
            &mut file_count,
        )?;
        if file_count > 0 {
            return Ok(file_count);
        }
    }

    // Fallback: locate the root directory sector directly by searching merged.iso for "1ST_READ.BIN;1"
    let mut full_buf = Vec::new();
    iso.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    iso.read_to_end(&mut full_buf).map_err(|e| e.to_string())?;

    let needle = b"1ST_READ.BIN";
    if let Some(pos) = full_buf.windows(needle.len()).position(|w| w == needle) {
        let sector_lba = (pos / SECTOR_SIZE) as u32;
        // Walk up to 16 sectors starting at sector_lba to capture multi-sector root directories
        let dir_len = ((16 * SECTOR_SIZE) as u64).min(iso_len - (sector_lba as u64 * SECTOR_SIZE as u64)) as u32;
        let mut visited_dirs: HashSet<u32> = HashSet::new();
        walk_iso_dir(
            &mut iso,
            iso_len,
            sector_lba,
            dir_len,
            dest_dir,
            0,
            &mut visited_dirs,
            &mut copy_buf,
            &mut file_count,
        )?;
    }

    Ok(file_count)
}

#[allow(clippy::too_many_arguments)]
fn walk_iso_dir_ex(
    iso: &mut File,
    iso_len: u64,
    dir_lba: u32,
    dir_len: u32,
    out_dir: &Path,
    depth: usize,
    is_joliet: bool,
    visited_dirs: &mut HashSet<u32>,
    copy_buf: &mut [u8],
    file_count: &mut usize,
) -> Result<(), String> {
    if !is_joliet {
        return walk_iso_dir(iso, iso_len, dir_lba, dir_len, out_dir, depth, visited_dirs, copy_buf, file_count);
    }
    const SECTOR_SIZE: usize = 2048;
    if depth > 64 || !visited_dirs.insert(dir_lba) {
        return Ok(());
    }
    let dir_offset = (dir_lba as u64) * (SECTOR_SIZE as u64);
    if dir_offset + (dir_len as u64) > iso_len {
        return Ok(());
    }
    let mut dir_buf = vec![0u8; dir_len as usize];
    iso.seek(SeekFrom::Start(dir_offset)).map_err(|e| e.to_string())?;
    iso.read_exact(&mut dir_buf).map_err(|e| e.to_string())?;
    let mut pos = 0usize;
    while pos < dir_buf.len() {
        let rec_len = dir_buf[pos] as usize;
        if rec_len == 0 {
            pos = ((pos / SECTOR_SIZE) + 1) * SECTOR_SIZE;
            continue;
        }
        if rec_len < 34 || pos + rec_len > dir_buf.len() { break; }
        let rec = &dir_buf[pos..pos + rec_len];
        let extent_lba = u32::from_le_bytes(rec[2..6].try_into().unwrap());
        let data_len = u32::from_le_bytes(rec[10..14].try_into().unwrap());
        let flags = rec[25];
        let name_len = rec[32] as usize;
        pos += rec_len;
        if 33 + name_len > rec_len || name_len == 0 { continue; }
        let raw = &rec[33..33 + name_len];
        if raw == [0x00] || raw == [0x01] { continue; }
        let u16s: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        let decoded = String::from_utf16_lossy(&u16s);
        let clean = clean_iso9660_name(decoded.as_bytes());
        if clean.is_empty() || clean == "." || clean == ".." { continue; }
        let target = out_dir.join(&clean);
        if (flags & 0x02) != 0 {
            fs::create_dir_all(&target).map_err(|e| e.to_string())?;
            walk_iso_dir_ex(iso, iso_len, extent_lba, data_len, &target, depth + 1, true, visited_dirs, copy_buf, file_count)?;
        } else {
            let f_off = (extent_lba as u64) * (SECTOR_SIZE as u64);
            if f_off + (data_len as u64) > iso_len { continue; }
            let mut dest = File::create(&target).map_err(|e| e.to_string())?;
            iso.seek(SeekFrom::Start(f_off)).map_err(|e| e.to_string())?;
            let mut rem = data_len as u64;
            while rem > 0 {
                let n = (copy_buf.len() as u64).min(rem) as usize;
                iso.read_exact(&mut copy_buf[..n]).map_err(|e| e.to_string())?;
                dest.write_all(&copy_buf[..n]).map_err(|e| e.to_string())?;
                rem -= n as u64;
            }
            *file_count += 1;
        }
    }
    Ok(())
}

fn walk_iso_dir(
    iso: &mut File,
    iso_len: u64,
    dir_lba: u32,
    dir_len: u32,
    out_dir: &Path,
    depth: usize,
    visited_dirs: &mut HashSet<u32>,
    copy_buf: &mut [u8],
    file_count: &mut usize,
) -> Result<(), String> {
    const SECTOR_SIZE: usize = 2048;
    const MAX_DEPTH: usize = 64;

    if depth > MAX_DEPTH {
        return Err("ISO9660 directory nesting exceeded maximum depth (64).".to_string());
    }
    if !visited_dirs.insert(dir_lba) {
        return Ok(());
    }

    let dir_offset = (dir_lba as u64)
        .checked_mul(SECTOR_SIZE as u64)
        .ok_or_else(|| format!("ISO9660 directory LBA overflow: {dir_lba}"))?;
    let dir_end = dir_offset
        .checked_add(dir_len as u64)
        .ok_or_else(|| format!("ISO9660 directory length overflow at LBA {dir_lba}"))?;
    if dir_end > iso_len {
        return Err(format!(
            "ISO9660 directory at LBA {dir_lba} (len {dir_len}) extends past end of merged.iso ({iso_len} bytes)."
        ));
    }

    let mut dir_buf = vec![0u8; dir_len as usize];
    iso.seek(SeekFrom::Start(dir_offset))
        .map_err(|e| format!("Failed to seek to directory LBA {dir_lba}: {e}"))?;
    iso.read_exact(&mut dir_buf)
        .map_err(|e| format!("Failed to read directory at LBA {dir_lba}: {e}"))?;

    // If subdirectory points to zero-filled dummy area (tdata01), retry at Session 2 offset
    if !dir_buf.is_empty() && dir_buf[0] == 0 {
        let s2_lba = SESSION2_LBA.load(std::sync::atomic::Ordering::Relaxed);
        if s2_lba > 0 && dir_lba < s2_lba {
            let alt_offset = ((s2_lba + dir_lba) as u64) * (SECTOR_SIZE as u64);
            if alt_offset + (dir_len as u64) <= iso_len {
                iso.seek(SeekFrom::Start(alt_offset)).map_err(|e| e.to_string())?;
                iso.read_exact(&mut dir_buf).map_err(|e| e.to_string())?;
            }
        }
    }

    // If subdirectory points to zero-filled dummy area (tdata01), retry at Session 2 offset
    if !dir_buf.is_empty() && dir_buf[0] == 0 {
        let s2_lba = SESSION2_LBA.load(std::sync::atomic::Ordering::Relaxed);
        if s2_lba > 0 && dir_lba < s2_lba {
            let alt_offset = ((s2_lba + dir_lba) as u64) * (SECTOR_SIZE as u64);
            if alt_offset + (dir_len as u64) <= iso_len {
                iso.seek(SeekFrom::Start(alt_offset)).map_err(|e| e.to_string())?;
                iso.read_exact(&mut dir_buf).map_err(|e| e.to_string())?;
            }
        }
    }

    let mut pos = 0usize;
    let mut prev_multi_extent: Option<PathBuf> = None;

    while pos < dir_buf.len() {
        let rec_len = dir_buf[pos] as usize;
        if rec_len == 0 {
            // Honor sector boundaries: jump to start of next 2048-byte sector.
            let next_sector = ((pos / SECTOR_SIZE) + 1) * SECTOR_SIZE;
            if next_sector <= pos {
                break;
            }
            pos = next_sector;
            continue;
        }
        if rec_len < 34 || pos + rec_len > dir_buf.len() {
            break;
        }

        let rec = &dir_buf[pos..pos + rec_len];
        let extent_lba = u32::from_le_bytes(rec[2..6].try_into().unwrap());
        let data_len = u32::from_le_bytes(rec[10..14].try_into().unwrap());
        let flags = rec[25];
        let is_dir = (flags & 0x02) != 0;
        let is_multi_extent = (flags & 0x80) != 0;
        let name_len = rec[32] as usize;
        pos += rec_len;

        if 33 + name_len > rec_len || name_len == 0 {
            continue;
        }
        let raw_name = &rec[33..33 + name_len];
        // Skip '.' (0x00) and '..' (0x01) entries.
        if raw_name == [0x00] || raw_name == [0x01] {
            continue;
        }

        let clean_name = clean_iso9660_name(raw_name);
        if clean_name.is_empty() || clean_name == "." || clean_name == ".." {
            continue;
        }

        let target_path = out_dir.join(&clean_name);
        if is_dir {
            prev_multi_extent = None;
            fs::create_dir_all(&target_path)
                .map_err(|e| format!("Failed to create dir {}: {e}", target_path.display()))?;
            walk_iso_dir(
                iso,
                iso_len,
                extent_lba,
                data_len,
                &target_path,
                depth + 1,
                visited_dirs,
                copy_buf,
                file_count,
            )?;
        } else {
            let file_offset = (extent_lba as u64)
                .checked_mul(SECTOR_SIZE as u64)
                .ok_or_else(|| format!("ISO9660 file LBA overflow for {clean_name}"))?;
            let file_end = file_offset
                .checked_add(data_len as u64)
                .ok_or_else(|| format!("ISO9660 file size overflow for {clean_name}"))?;
            if file_end > iso_len {
                return Err(format!(
                    "ISO9660 file '{clean_name}' (LBA {extent_lba}, {data_len} bytes) extends past end of merged.iso ({iso_len} bytes)."
                ));
            }

            let is_continuation = prev_multi_extent
                .as_ref()
                .map(|p| p == &target_path)
                .unwrap_or(false);

            let mut dest = if is_continuation {
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&target_path)
            } else {
                File::create(&target_path)
            }
            .map_err(|e| format!("Failed to create {}: {e}", target_path.display()))?;

            iso.seek(SeekFrom::Start(file_offset))
                .map_err(|e| format!("Failed to seek to '{clean_name}' at LBA {extent_lba}: {e}"))?;

            let mut remaining = data_len as u64;
            while remaining > 0 {
                let chunk_len = (copy_buf.len() as u64).min(remaining) as usize;
                iso.read_exact(&mut copy_buf[..chunk_len])
                    .map_err(|e| format!("Failed to read '{clean_name}' from merged.iso: {e}"))?;
                dest.write_all(&copy_buf[..chunk_len])
                    .map_err(|e| format!("Failed to write {}: {e}", target_path.display()))?;
                remaining -= chunk_len as u64;
            }

            if !is_continuation {
                *file_count += 1;
            }
            prev_multi_extent = if is_multi_extent {
                Some(target_path)
            } else {
                None
            };
        }
    }

    Ok(())
}

fn clean_iso9660_name(raw: &[u8]) -> String {
    let mut name = String::from_utf8_lossy(raw).into_owned();
    // Strip ISO9660 ';1' (or ';NNN') version suffix.
    if let Some(idx) = name.rfind(';') {
        if idx + 1 < name.len() && name[idx + 1..].bytes().all(|b| b.is_ascii_digit()) {
            name.truncate(idx);
        }
    }
    // Strip any path separators defensively.
    name.replace(['/', '\\'], "_")
}

/// Reads the first 32,768 bytes of `tdata02.iso` and writes them to `dest_ip_bin`.
pub fn extract_ip_bin(tdata02_iso: &Path, dest_ip_bin: &Path) -> Result<(), String> {
    const IP_BIN_SIZE: usize = 32_768;
    let mut file = File::open(tdata02_iso)
        .map_err(|e| format!("Failed to open {}: {e}", tdata02_iso.display()))?;
    let mut buf = vec![0u8; IP_BIN_SIZE];
    file.read_exact(&mut buf).map_err(|e| {
        format!(
            "Failed to read first {IP_BIN_SIZE} bytes from {}: {e}",
            tdata02_iso.display()
        )
    })?;
    fs::write(dest_ip_bin, &buf)
        .map_err(|e| format!("Failed to write {}: {e}", dest_ip_bin.display()))
}

/// Writes a 4-second silent stereo 16-bit 44.1 kHz WAV file
/// (44-byte RIFF/WAVE header + 300 sectors × 2352 = 705,600 zero bytes).
pub fn write_silent_wav_4s(dest_path: &Path) -> Result<(), String> {
    const SAMPLE_RATE: u32 = 44_100;
    const CHANNELS: u16 = 2;
    const BITS_PER_SAMPLE: u16 = 16;
    const BLOCK_ALIGN: u16 = CHANNELS * (BITS_PER_SAMPLE / 8); // 4
    const BYTE_RATE: u32 = SAMPLE_RATE * BLOCK_ALIGN as u32; // 176,400
    const DATA_SIZE: u32 = 300 * 2352; // 705,600 bytes (4.0 seconds)

    let mut header = [0u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36 + DATA_SIZE).to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    header[22..24].copy_from_slice(&CHANNELS.to_le_bytes());
    header[24..28].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
    header[28..32].copy_from_slice(&BYTE_RATE.to_le_bytes());
    header[32..34].copy_from_slice(&BLOCK_ALIGN.to_le_bytes());
    header[34..36].copy_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&DATA_SIZE.to_le_bytes());

    let mut file = File::create(dest_path)
        .map_err(|e| format!("Failed to create {}: {e}", dest_path.display()))?;
    file.write_all(&header)
        .map_err(|e| format!("Failed to write WAV header to {}: {e}", dest_path.display()))?;
    let zeros = vec![0u8; DATA_SIZE as usize];
    file.write_all(&zeros)
        .map_err(|e| format!("Failed to write WAV samples to {}: {e}", dest_path.display()))
}

/// Writes `fixed.cue` for a repacked Data/Data -> Audio/Data disc:
/// `new_taudio01.wav` (WAVE / TRACK 01 AUDIO) + `new_tdata02.iso` (BINARY / TRACK 02 MODE1/2048).
pub fn build_fixed_cue_repacked_audio_data(temp_dir: &Path) -> Result<GeneratedCue, String> {
    let cue_content = concat!(
        "FILE \"new_taudio01.wav\" WAVE\n",
        "  TRACK 01 AUDIO\n",
        "    INDEX 01 00:00:00\n",
        "FILE \"new_tdata02.iso\" BINARY\n",
        "  TRACK 02 MODE1/2048\n",
        "    INDEX 01 00:00:00\n",
    )
    .to_string();
    let cue_path = temp_dir.join("fixed.cue");
    fs::write(&cue_path, &cue_content)
        .map_err(|e| format!("Failed to write {}: {e}", cue_path.display()))?;
    Ok(GeneratedCue {
        cue_path,
        cue_content,
        track_count: 2,
    })
}

/// Scans the first 64 KB of the boot data track (`new_tdata02.iso`, `tdata02.*`, or `tdata01.*`)
/// in `temp_dir` for ASCII `WINCE` or `0WINCEOS.BIN`.
pub fn detect_wince_boot_header(temp_dir: &Path) -> bool {
    const SCAN_BYTES: usize = 64 * 1024;
    let Ok(entries) = fs::read_dir(temp_dir) else {
        return false;
    };

    let mut candidates: Vec<(u8, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower == "new_tdata02.iso" {
            candidates.push((0, path));
        } else if lower.starts_with("tdata02.") {
            candidates.push((1, path));
        } else if lower.starts_with("tdata01.") {
            candidates.push((2, path));
        }
    }

    candidates.sort_by_key(|(prio, _)| *prio);

    let mut buf = vec![0u8; SCAN_BYTES];
    for (_, path) in candidates {
        let Ok(mut file) = File::open(&path) else {
            continue;
        };
        let Ok(n) = file.read(&mut buf) else {
            continue;
        };
        let slice = &buf[..n];
        if contains_subslice(slice, b"WINCE") || contains_subslice(slice, b"0WINCEOS.BIN") {
            return true;
        }
    }

    false
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Exact V1 Audio/Data `fixed.cue` builder:
/// - No `PREGAP` lines.
/// - Files sorted alphabetically.
/// - `taudio*.wav` -> `WAVE` / `AUDIO`
/// - `tdata*.iso`  -> `BINARY` / `MODE1/2048`
/// - `tdata*.bin`  -> `BINARY` / `MODE2/2352`
pub fn build_fixed_cue_v1_audio_data(temp_dir: &Path) -> Result<GeneratedCue, String> {
    let entries = fs::read_dir(temp_dir)
        .map_err(|e| format!("Failed to read temp folder {}: {e}", temp_dir.display()))?;

    let mut tracks: Vec<TrackEntry> = Vec::new();
    let mut all_files: Vec<String> = Vec::new();

    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to inspect temp folder entry: {e}"))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let file_name = file_name.to_string();
        all_files.push(file_name.clone());

        let lower = file_name.to_ascii_lowercase();
        if let Some(middle) = lower
            .strip_prefix("taudio")
            .and_then(|s| s.strip_suffix(".wav"))
        {
            tracks.push(TrackEntry {
                parsed_number: parse_track_digits(middle),
                file_name,
                kind: TrackKind::AudioWav,
            });
        } else if let Some(middle) = lower
            .strip_prefix("tdata")
            .and_then(|s| s.strip_suffix(".iso"))
        {
            tracks.push(TrackEntry {
                parsed_number: parse_track_digits(middle),
                file_name,
                kind: TrackKind::DataMode1_2048,
            });
        } else if let Some(middle) = lower
            .strip_prefix("tdata")
            .and_then(|s| s.strip_suffix(".bin"))
        {
            tracks.push(TrackEntry {
                parsed_number: parse_track_digits(middle),
                file_name,
                kind: TrackKind::DataMode2_2352,
            });
        }
    }

    if tracks.is_empty() {
        all_files.sort();
        let found = if all_files.is_empty() {
            "(no files extracted)".to_string()
        } else {
            all_files.join(", ")
        };
        return Err(format!(
            "No supported cdirip track files (taudio*.wav, tdata*.iso, tdata*.bin) found. Extracted files: {found}"
        ));
    }

    tracks.sort_by(|a, b| {
        a.file_name
            .to_ascii_lowercase()
            .cmp(&b.file_name.to_ascii_lowercase())
    });

    let cue_content = format_cue(&tracks);
    let cue_path = temp_dir.join("fixed.cue");
    fs::write(&cue_path, &cue_content)
        .map_err(|e| format!("Failed to write {}: {e}", cue_path.display()))?;

    Ok(GeneratedCue {
        cue_path,
        cue_content,
        track_count: tracks.len(),
    })
}

fn parse_track_digits(s: &str) -> Option<u32> {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse::<u32>().ok().filter(|&n| (1..=99).contains(&n))
    } else {
        None
    }
}

fn format_cue(tracks: &[TrackEntry]) -> String {
    let mut out = String::new();
    let mut prev_track_num: u32 = 0;

    for (idx, track) in tracks.iter().enumerate() {
        let track_num = match track.parsed_number {
            Some(n) if n > prev_track_num && n <= 99 => n,
            _ => {
                let fallback = (idx as u32 + 1).max(prev_track_num + 1);
                fallback.min(99)
            }
        };
        prev_track_num = track_num;

        out.push_str(&format!(
            "FILE \"{}\" {}\n  TRACK {:02} {}\n    INDEX 01 00:00:00\n",
            track.file_name,
            track.kind.file_type(),
            track_num,
            track.kind.track_mode()
        ));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("dreamcast_chd_cue_test_{tag}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn detects_audio_data_vs_data_data_layout() {
        let dir_ad = make_temp_test_dir("layout_ad");
        fs::write(dir_ad.join("taudio01.wav"), b"wav").unwrap();
        fs::write(dir_ad.join("tdata02.iso"), b"iso").unwrap();
        assert_eq!(detect_cdi_layout(&dir_ad).unwrap(), CdiLayout::AudioData);
        let _ = fs::remove_dir_all(&dir_ad);

        let dir_dd = make_temp_test_dir("layout_dd");
        let t1 = dir_dd.join("tdata01.iso");
        let t2 = dir_dd.join("tdata02.iso");
        fs::write(&t1, b"iso1").unwrap();
        fs::write(&t2, b"iso2").unwrap();
        assert_eq!(
            detect_cdi_layout(&dir_dd).unwrap(),
            CdiLayout::DataData {
                tdata01_iso: t1,
                tdata02_iso: t2,
            }
        );
        let _ = fs::remove_dir_all(&dir_dd);

        // Missing tdata02.iso should not trigger DataData repack
        let dir_partial = make_temp_test_dir("layout_partial");
        fs::write(dir_partial.join("tdata01.iso"), b"iso1").unwrap();
        assert_eq!(detect_cdi_layout(&dir_partial).unwrap(), CdiLayout::Other);
        let _ = fs::remove_dir_all(&dir_partial);
    }

    #[test]
    fn parses_cdirip_track_lines_and_computes_gap() {
        let line1 = "Saving  Track:  1  Type: Mode1/2048  Size: 45000   LBA: 0  [cut: 2] ";
        let line2 = "Saving  Track:  2  Type: Mode1/2048  Size: 12000   LBA: 56402";
        let m1 = parse_cdirip_track_line(line1).unwrap();
        let m2 = parse_cdirip_track_line(line2).unwrap();
        assert_eq!(m1.track_num, 1);
        assert_eq!(m1.type_str, "Mode1/2048");
        assert_eq!(m1.size_sectors, 45000);
        assert_eq!(m1.cut_sectors, 2);
        assert_eq!(m1.lba, 0);
        assert_eq!(m2.track_num, 2);
        assert_eq!(m2.cut_sectors, 0);
        assert_eq!(m2.lba, 56402);

        let mut map = HashMap::new();
        map.insert(1, m1);
        map.insert(2, m2);
        let (gap, _, _) = compute_session_gap_sectors(&map).unwrap();
        assert_eq!(gap, 11400);
    }

    #[test]
    fn stitches_merged_iso_with_exact_gap_alignment() {
        let dir = make_temp_test_dir("merged_iso");
        let t1 = dir.join("tdata01.iso");
        let t2 = dir.join("tdata02.iso");
        let merged = dir.join("merged.iso");

        fs::write(&t1, vec![0x11u8; 2048 * 3]).unwrap();
        fs::write(&t2, vec![0x22u8; 2048 * 2]).unwrap();

        let (total, patched_vd) = build_merged_iso(&t1, &t2, 5, &merged).unwrap();
        assert_eq!(total, 2048 * (3 + 5 + 2));
        assert_eq!(patched_vd, 0);

        let bytes = fs::read(&merged).unwrap();
        assert_eq!(bytes.len(), 2048 * 10);
        assert!(bytes[..2048 * 3].iter().all(|&b| b == 0x11));
        assert!(bytes[2048 * 3..2048 * 8].iter().all(|&b| b == 0x00));
        assert!(bytes[2048 * 8..].iter().all(|&b| b == 0x22));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merged_iso_overwrites_0x8000_to_0x10000_from_tdata02() {
        let dir = make_temp_test_dir("merged_iso_pvd");
        let t1 = dir.join("tdata01.iso");
        let t2 = dir.join("tdata02.iso");
        let merged = dir.join("merged.iso");

        fs::write(&t1, vec![0xAAu8; 2048 * 40]).unwrap();
        let mut s2 = vec![0x55u8; 2048 * 40];
        // Mark 0x8000..0x10000 of tdata02.iso with a recognizable Volume Descriptor block
        s2[32_768..65_536].fill(0xCC);
        s2[32_768] = 0x01;
        s2[32_769..32_774].copy_from_slice(b"CD001");
        s2[32_768 + 40..32_768 + 48].copy_from_slice(b"SESSION2");
        s2[32_768 + 2048] = 0xFF;
        s2[32_768 + 2049..32_768 + 2054].copy_from_slice(b"CD001");
        fs::write(&t2, &s2).unwrap();

        let (total, patched_bytes) = build_merged_iso(&t1, &t2, 5, &merged).unwrap();
        assert_eq!(total, 2048 * (40 + 5 + 40));
        assert_eq!(patched_bytes, 32_768);

        let bytes = fs::read(&merged).unwrap();
        // Bytes before 0x8000 remain tdata01.iso
        assert!(bytes[..32_768].iter().all(|&b| b == 0xAA));
        // Bytes 0x8000..0x10000 are copied verbatim from tdata02.iso
        assert_eq!(&bytes[32_768..65_536], &s2[32_768..65_536]);
        // Bytes after 0x10000 up to Session 1 end remain tdata01.iso
        assert!(bytes[65_536..2048 * 40].iter().all(|&b| b == 0xAA));
        // Gap bytes remain zero
        assert!(bytes[2048 * 40..2048 * 45].iter().all(|&b| b == 0x00));
        // Session 2 starts intact at 2048 * 45
        assert_eq!(&bytes[2048 * 45..], &s2[..]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn checks_dir_has_entries() {
        let dir = make_temp_test_dir("dir_entries");
        assert!(!dir_has_entries(&dir).unwrap());
        fs::write(dir.join("file.bin"), b"x").unwrap();
        assert!(dir_has_entries(&dir).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_files_and_subdirs_with_native_iso9660_walker() {
        let dir = make_temp_test_dir("iso9660_walk");
        let iso_path = dir.join("merged.iso");
        let out_dir = dir.join("extracted_files");

        // Layout (2048-byte sectors):
        //   0..16:  System area (zeros)
        //   16:     Primary Volume Descriptor (root dir at LBA 18, len 4096 = 2 sectors)
        //   17:     Volume Descriptor Set Terminator
        //   18..20: Root directory ('.', '..', '1ST_READ.BIN;1', padded to sector 19, then 'DATA')
        //   20:     DATA subdirectory ('.', '..', 'TEX.PVR;1')
        //   21:     1ST_READ.BIN content
        //   22:     TEX.PVR content
        let mut iso = vec![0u8; 23 * 2048];

        fn write_dir_rec(
            buf: &mut [u8],
            offset: usize,
            lba: u32,
            len: u32,
            flags: u8,
            name: &[u8],
        ) -> usize {
            let mut rec_len = 33 + name.len();
            if rec_len % 2 == 1 {
                rec_len += 1;
            }
            buf[offset] = rec_len as u8;
            buf[offset + 2..offset + 6].copy_from_slice(&lba.to_le_bytes());
            buf[offset + 10..offset + 14].copy_from_slice(&len.to_le_bytes());
            buf[offset + 25] = flags;
            buf[offset + 32] = name.len() as u8;
            buf[offset + 33..offset + 33 + name.len()].copy_from_slice(name);
            offset + rec_len
        }

        // PVD at sector 16
        let pvd = 16 * 2048;
        iso[pvd] = 0x01;
        iso[pvd + 1..pvd + 6].copy_from_slice(b"CD001");
        iso[pvd + 6] = 0x01;
        write_dir_rec(&mut iso, pvd + 156, 18, 4096, 0x02, &[0x00]);
        // Terminator at sector 17
        iso[17 * 2048] = 0xFF;
        iso[17 * 2048 + 1..17 * 2048 + 6].copy_from_slice(b"CD001");

        // Root dir sector 18: '.', '..', '1ST_READ.BIN;1'
        let mut off = 18 * 2048;
        off = write_dir_rec(&mut iso, off, 18, 4096, 0x02, &[0x00]);
        off = write_dir_rec(&mut iso, off, 18, 4096, 0x02, &[0x01]);
        let boot_data = b"DREAMCAST_BOOT_BINARY";
        write_dir_rec(&mut iso, off, 21, boot_data.len() as u32, 0x00, b"1ST_READ.BIN;1");
        // Rest of sector 18 stays 0x00 to test sector boundary skipping!

        // Root dir sector 19: 'DATA' directory
        write_dir_rec(&mut iso, 19 * 2048, 20, 2048, 0x02, b"DATA");

        // DATA subdir at sector 20: '.', '..', 'TEX.PVR;1'
        let mut sub_off = 20 * 2048;
        sub_off = write_dir_rec(&mut iso, sub_off, 20, 2048, 0x02, &[0x00]);
        sub_off = write_dir_rec(&mut iso, sub_off, 18, 4096, 0x02, &[0x01]);
        let tex_data = b"PVR_TEXTURE_DATA";
        write_dir_rec(&mut iso, sub_off, 22, tex_data.len() as u32, 0x00, b"TEX.PVR;1");

        // File payloads
        iso[21 * 2048..21 * 2048 + boot_data.len()].copy_from_slice(boot_data);
        iso[22 * 2048..22 * 2048 + tex_data.len()].copy_from_slice(tex_data);

        fs::write(&iso_path, &iso).unwrap();

        let count = extract_iso9660(&iso_path, &out_dir).unwrap();
        assert_eq!(count, 2);
        assert_eq!(fs::read(out_dir.join("1ST_READ.BIN")).unwrap(), boot_data);
        assert_eq!(fs::read(out_dir.join("DATA").join("TEX.PVR")).unwrap(), tex_data);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn iso9660_walker_rejects_invalid_pvd() {
        let dir = make_temp_test_dir("iso9660_bad_pvd");
        let iso_path = dir.join("bad.iso");
        let out_dir = dir.join("out");
        fs::write(&iso_path, vec![0u8; 20 * 2048]).unwrap();

        let err = extract_iso9660(&iso_path, &out_dir).unwrap_err();
        assert!(err.contains("Invalid ISO9660 Primary Volume Descriptor"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_first_32768_bytes_for_ip_bin() {
        let dir = make_temp_test_dir("ip_bin");
        let iso = dir.join("tdata02.iso");
        let ip = dir.join("ip.bin");
        let mut content = vec![0xABu8; 40_000];
        content[0..15].copy_from_slice(b"SEGA SEGAKATANA");
        fs::write(&iso, &content).unwrap();

        extract_ip_bin(&iso, &ip).unwrap();
        let written = fs::read(&ip).unwrap();
        assert_eq!(written.len(), 32_768);
        assert_eq!(&written[0..15], b"SEGA SEGAKATANA");
        assert_eq!(written[32_767], 0xAB);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_exact_4s_silent_wav() {
        let dir = make_temp_test_dir("silent_wav");
        let wav = dir.join("new_taudio01.wav");
        write_silent_wav_4s(&wav).unwrap();

        let bytes = fs::read(&wav).unwrap();
        assert_eq!(bytes.len(), 44 + 705_600);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 36 + 705_600);
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(bytes[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(bytes[22..24].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 44_100);
        assert_eq!(u32::from_le_bytes(bytes[28..32].try_into().unwrap()), 176_400);
        assert_eq!(u16::from_le_bytes(bytes[32..34].try_into().unwrap()), 4);
        assert_eq!(u16::from_le_bytes(bytes[34..36].try_into().unwrap()), 16);
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 705_600);
        assert!(bytes[44..].iter().all(|&b| b == 0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn builds_repacked_fixed_cue() {
        let dir = make_temp_test_dir("repack_cue");
        let generated = build_fixed_cue_repacked_audio_data(&dir).unwrap();
        assert_eq!(generated.track_count, 2);
        assert!(generated.cue_path.ends_with("fixed.cue"));
        assert_eq!(
            generated.cue_content,
            concat!(
                "FILE \"new_taudio01.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n",
                "FILE \"new_tdata02.iso\" BINARY\n  TRACK 02 MODE1/2048\n    INDEX 01 00:00:00\n",
            )
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v1_audio_data_uses_mode1_2048_and_no_pregap() {
        let dir = make_temp_test_dir("v1_default");
        fs::write(dir.join("taudio01.wav"), b"wav").unwrap();
        fs::write(dir.join("tdata02.iso"), vec![0u8; 2336 * 4]).unwrap();
        fs::write(dir.join("tdata03.bin"), vec![0u8; 2048]).unwrap();
        fs::write(dir.join("tdisc.cue"), b"old").unwrap();

        let result = build_fixed_cue_v1_audio_data(&dir).unwrap();
        assert_eq!(result.track_count, 3);
        assert_eq!(
            result.cue_content,
            concat!(
                "FILE \"taudio01.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n",
                "FILE \"tdata02.iso\" BINARY\n  TRACK 02 MODE1/2048\n    INDEX 01 00:00:00\n",
                "FILE \"tdata03.bin\" BINARY\n  TRACK 03 MODE2/2352\n    INDEX 01 00:00:00\n",
            )
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_wince_boot_header_within_64kb() {
        let dir = make_temp_test_dir("wince_hit");
        let mut data = vec![0u8; 4096];
        data[100..105].copy_from_slice(b"WINCE");
        fs::write(dir.join("new_tdata02.iso"), &data).unwrap();
        assert!(detect_wince_boot_header(&dir));
        let _ = fs::remove_dir_all(&dir);

        let dir_past = make_temp_test_dir("wince_past64k");
        let mut data3 = vec![0u8; 70 * 1024];
        data3[66 * 1024..66 * 1024 + 5].copy_from_slice(b"WINCE");
        fs::write(dir_past.join("tdata02.iso"), &data3).unwrap();
        assert!(!detect_wince_boot_header(&dir_past));
        let _ = fs::remove_dir_all(&dir_past);
    }

    #[test]
    fn errors_when_no_tracks_found() {
        let dir = make_temp_test_dir("empty");
        fs::write(dir.join("readme.txt"), b"hi").unwrap();

        let err = build_fixed_cue_v1_audio_data(&dir).unwrap_err();
        assert!(err.contains("No supported cdirip track files"));
        assert!(err.contains("readme.txt"));

        let _ = fs::remove_dir_all(&dir);
    }
}

pub fn build_clean_merged_iso(
    tdata01_iso: &Path,
    tdata02_iso: &Path,
    gap_sectors: u64,
    merged_iso: &Path,
) -> Result<(u64, usize), String> {
    let mut out = File::create(merged_iso)
        .map_err(|e| format!("Failed to create {}: {e}", merged_iso.display()))?;
    let mut f1 = File::open(tdata01_iso)
        .map_err(|e| format!("Failed to open {}: {e}", tdata01_iso.display()))?;
    let w1 = io::copy(&mut f1, &mut out)
        .map_err(|e| format!("Failed to copy tdata01.iso: {e}"))?;

    let mut rem = gap_sectors * 2048;
    let zeros = vec![0u8; 1024 * 1024];
    while rem > 0 {
        let n = (zeros.len() as u64).min(rem) as usize;
        out.write_all(&zeros[..n])
            .map_err(|e| format!("Failed to write gap zeros: {e}"))?;
        rem -= n as u64;
    }

    let mut f2 = File::open(tdata02_iso)
        .map_err(|e| format!("Failed to open {}: {e}", tdata02_iso.display()))?;
    let w2 = io::copy(&mut f2, &mut out)
        .map_err(|e| format!("Failed to copy tdata02.iso: {e}"))?;
    out.flush().map_err(|e| e.to_string())?;
    Ok((w1 + gap_sectors * 2048 + w2, 0))
}

pub fn extract_iso9660_multisession(
    merged_iso: &Path,
    tdata02_iso: &Path,
    track2_lba: u32,
    dest_dir: &Path,
) -> Result<usize, String> {
    SESSION2_LBA.store(track2_lba, std::sync::atomic::Ordering::Relaxed);
    const SECTOR_SIZE: usize = 2048;
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("Failed to create {}: {e}", dest_dir.display()))?;

    let mut s2 = File::open(tdata02_iso)
        .map_err(|e| format!("Failed to open {}: {e}", tdata02_iso.display()))?;
    let mut iso = File::open(merged_iso)
        .map_err(|e| format!("Failed to open {}: {e}", merged_iso.display()))?;
    let iso_len = iso.metadata().map_err(|e| e.to_string())?.len();

    let mut copy_buf = vec![0u8; 256 * 1024];
    let mut file_count = 0usize;

    // Read PVD (0x8000) or SVD/Joliet (0x8800) directly from Session 2 (tdata02.iso)
    for desc_offset in [0x8000u64, 0x8800u64] {
        if s2.seek(SeekFrom::Start(desc_offset)).is_err() {
            continue;
        }
        let mut vd = [0u8; SECTOR_SIZE];
        if s2.read_exact(&mut vd).is_err() {
            continue;
        }
        if (vd[0] != 0x01 && vd[0] != 0x02) || &vd[1..6] != b"CD001" {
            continue;
        }
        let is_joliet = vd[0] == 0x02;
        let root = &vd[156..190];
        let raw_root_lba = u32::from_le_bytes(root[2..6].try_into().unwrap());
        let root_len = u32::from_le_bytes(root[10..14].try_into().unwrap());
        if root_len == 0 {
            continue;
        }

        // Try absolute LBA first, then session-relative LBA (track2_lba + raw_root_lba)
        let candidate_lbas = if raw_root_lba < track2_lba {
            vec![track2_lba + raw_root_lba, raw_root_lba]
        } else {
            vec![raw_root_lba]
        };

        for root_lba in candidate_lbas {
            let mut visited = HashSet::new();
            let _ = walk_iso_dir_ex(
                &mut iso,
                iso_len,
                root_lba,
                root_len,
                dest_dir,
                0,
                is_joliet,
                &mut visited,
                &mut copy_buf,
                &mut file_count,
            );
            if file_count > 0 {
                return Ok(file_count);
            }
        }
    }

    Ok(file_count)
}

/// Scrambles `1ST_READ.BIN` (or `0WINCEOS.BIN`) in `extracted_dir` using Sega's Dreamcast
/// CD-ROM Audio/Data scrambler algorithm so the Dreamcast BIOS descrambles it properly at LBA 11702.
pub fn scramble_boot_binary(extracted_dir: &Path) -> Result<Option<String>, String> {
    let entries = fs::read_dir(extracted_dir).map_err(|e| e.to_string())?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let upper = name.to_ascii_uppercase();
        if upper == "1ST_READ.BIN" || upper == "0WINCEOS.BIN" {
            let mut data = fs::read(&path).map_err(|e| format!("Failed to read {name}: {e}"))?;
            let scrambled = dreamcast_scramble_bytes(&data);
            fs::write(&path, &scrambled).map_err(|e| format!("Failed to write scrambled {name}: {e}"))?;
            return Ok(Some(name.to_string()));
        }
    }
    Ok(None)
}

fn dreamcast_scramble_bytes(input: &[u8]) -> Vec<u8> {
    const MAX_CHUNK: usize = 2048 * 1024;
    let mut out = vec![0u8; input.len()];
    let mut idx = vec![0usize; MAX_CHUNK / 32];
    let mut seed: u32 = input.len() as u32;

    let mut my_rand = || -> u32 {
        seed = (seed.wrapping_mul(2109).wrapping_add(9273)) & 0x7FFF;
        (seed.wrapping_add(0xC000)) & 0x7FFF
    };

    let mut offset = 0usize;
    let mut chunk_sz = MAX_CHUNK;
    while chunk_sz >= 32 {
        while offset + chunk_sz <= input.len() {
            let count = chunk_sz / 32;
            for i in 0..count {
                idx[i] = i;
            }
            for i in (0..count).rev() {
                let x = ((my_rand() as usize) * i) >> 15;
                idx.swap(i, x);
                let src = offset + idx[i] * 32;
                let dst = offset + i * 32;
                out[dst..dst + 32].copy_from_slice(&input[src..src + 32]);
            }
            offset += chunk_sz;
        }
        chunk_sz >>= 1;
    }
    if offset < input.len() {
        out[offset..].copy_from_slice(&input[offset..]);
    }
    out
}

pub fn build_gdi_for_datadata(temp_dir: &Path, t1_lba: u64, t1_end: u64, t2_lba: u64) -> Result<GeneratedCue, String> {
    // Write a 4-sector (9408-byte) silent raw audio track so GD-ROM >= 3 tracks check passes
    let audio_path = temp_dir.join("taudio02.raw");
    fs::write(&audio_path, vec![0u8; 4 * 2352])
        .map_err(|e| format!("Failed to write {}: {e}", audio_path.display()))?;

    let gdi_content = format!(
        "3\n1 {} 4 2048 tdata01.iso 0\n2 {} 0 2352 taudio02.raw 0\n3 {} 4 2048 tdata02.iso 0\n",
        t1_lba, t1_end, t2_lba
    );
    let gdi_path = temp_dir.join("disc.gdi");
    fs::write(&gdi_path, &gdi_content)
        .map_err(|e| format!("Failed to write {}: {e}", gdi_path.display()))?;
    Ok(GeneratedCue {
        cue_path: gdi_path,
        cue_content: gdi_content,
        track_count: 3,
    })
}

pub fn build_lba0_boot_cue(
    temp_dir: &Path,
    tdata01_iso: &Path,
    tdata02_iso: &Path,
    gap_sectors: u64,
    track2_lba: u32,
) -> Result<GeneratedCue, String> {
    // Check if tdata01.iso's directory sectors (0x8000..0x20000) actually reference 1ST_READ.BIN (like Crazy Taxi).
    let mut f1_check = File::open(tdata01_iso)
        .map_err(|e| format!("Failed to open {}: {e}", tdata01_iso.display()))?;
    let mut dir_scan = vec![0u8; 96 * 1024];
    let has_boot_in_t1 = f1_check.seek(SeekFrom::Start(0x8000)).is_ok()
        && f1_check.read(&mut dir_scan).map(|n| {
            let s = &dir_scan[..n];
            contains_subslice(s, b"1ST_READ.BIN") || contains_subslice(s, b"0WINCEOS.BIN")
        }).unwrap_or(false);

    if has_boot_in_t1 {
        // Crazy Taxi style: game files live in Session 1 (LBA 0), IP.BIN lives at start of Session 2.
        let merged_iso = temp_dir.join("merged.iso");
        build_clean_merged_iso(tdata01_iso, tdata02_iso, gap_sectors, &merged_iso)?;

        let mut f2 = File::open(tdata02_iso)
            .map_err(|e| format!("Failed to open {}: {e}", tdata02_iso.display()))?;
        let mut ip_buf = vec![0u8; 32_768];
        f2.read_exact(&mut ip_buf)
            .map_err(|e| format!("Failed to read IP.BIN from {}: {e}", tdata02_iso.display()))?;

        let mut out = OpenOptions::new()
            .write(true)
            .open(&merged_iso)
            .map_err(|e| format!("Failed to open {} for IP.BIN patch: {e}", merged_iso.display()))?;
        out.seek(SeekFrom::Start(0))
            .map_err(|e| format!("Failed to seek LBA 0 in merged.iso: {e}"))?;
        out.write_all(&ip_buf)
            .map_err(|e| format!("Failed to write IP.BIN at LBA 0: {e}"))?;
        out.flush().map_err(|e| e.to_string())?;

        let cue_content = "FILE \"merged.iso\" BINARY\n  TRACK 01 MODE1/2048\n    INDEX 01 00:00:00\n".to_string();
        let cue_path = temp_dir.join("fixed.cue");
        fs::write(&cue_path, &cue_content)
            .map_err(|e| format!("Failed to write {}: {e}", cue_path.display()))?;

        return Ok(GeneratedCue {
            cue_path,
            cue_content,
            track_count: 1,
        });
    }

    // Rez style: tdata01.iso is 000DUMMY.DAT; IP.BIN + PVD + all game files live inside tdata02.iso!
    // Shift any Session-2-based ISO9660 directory record LBAs (>= track2_lba) down to LBA 0 in-place.
    let mut iso_data = fs::read(tdata02_iso)
        .map_err(|e| format!("Failed to read {}: {e}", tdata02_iso.display()))?;
    rebase_iso9660_lbas_in_place(&mut iso_data, track2_lba);

    let rebased_iso = temp_dir.join("rebased_s2.iso");
    fs::write(&rebased_iso, &iso_data)
        .map_err(|e| format!("Failed to write {}: {e}", rebased_iso.display()))?;

    let cue_content = "FILE \"rebased_s2.iso\" BINARY\n  TRACK 01 MODE1/2048\n    INDEX 01 00:00:00\n".to_string();
    let cue_path = temp_dir.join("fixed.cue");
    fs::write(&cue_path, &cue_content)
        .map_err(|e| format!("Failed to write {}: {e}", cue_path.display()))?;

    Ok(GeneratedCue {
        cue_path,
        cue_content,
        track_count: 1,
    })
}

fn rebase_iso9660_lbas_in_place(buf: &mut [u8], shift_lba: u32) {
    if shift_lba == 0 || buf.len() < 0x8800 {
        return;
    }
    let mut dirs_to_visit: Vec<(u32, u32)> = Vec::new();
    let mut visited: HashSet<u32> = HashSet::new();

    for desc_off in [0x8000usize, 0x8800usize] {
        if desc_off + 2048 > buf.len() {
            continue;
        }
        if (buf[desc_off] == 0x01 || buf[desc_off] == 0x02) && &buf[desc_off + 1..desc_off + 6] == b"CD001" {
            let root = desc_off + 156;
            let raw_lba = u32::from_le_bytes(buf[root + 2..root + 6].try_into().unwrap());
            let rlen = u32::from_le_bytes(buf[root + 10..root + 14].try_into().unwrap());
            let new_lba = if raw_lba >= shift_lba { raw_lba - shift_lba } else { raw_lba };
            buf[root + 2..root + 6].copy_from_slice(&new_lba.to_le_bytes());
            buf[root + 6..root + 10].copy_from_slice(&new_lba.to_be_bytes());
            if rlen > 0 {
                dirs_to_visit.push((new_lba, rlen));
            }
        }
    }

    while let Some((dlba, dlen)) = dirs_to_visit.pop() {
        if !visited.insert(dlba) {
            continue;
        }
        let start = (dlba as usize) * 2048;
        let end = start.saturating_add(dlen as usize).min(buf.len());
        let mut pos = start;
        while pos < end {
            let rec_len = buf[pos] as usize;
            if rec_len == 0 {
                pos = (((pos - start) / 2048) + 1) * 2048 + start;
                continue;
            }
            if rec_len < 34 || pos + rec_len > end {
                break;
            }
            let elba = u32::from_le_bytes(buf[pos + 2..pos + 6].try_into().unwrap());
            let elen = u32::from_le_bytes(buf[pos + 10..pos + 14].try_into().unwrap());
            let flags = buf[pos + 25];
            let new_elba = if elba >= shift_lba { elba - shift_lba } else { elba };
            buf[pos + 2..pos + 6].copy_from_slice(&new_elba.to_le_bytes());
            buf[pos + 6..pos + 10].copy_from_slice(&new_elba.to_be_bytes());
            if (flags & 0x02) != 0 && elen > 0 {
                dirs_to_visit.push((new_elba, elen));
            } else if elen > 0 {
                let nlen = buf[pos + 32] as usize;
                if pos + 33 + nlen <= end {
                    let fname = clean_iso9660_name(&buf[pos + 33..pos + 33 + nlen]).to_ascii_uppercase();
                    if fname == "1ST_READ.BIN" || fname == "0WINCEOS.BIN" {
                        let fstart = (new_elba as usize) * 2048;
                        let fend = fstart.saturating_add(elen as usize);
                        if fend <= buf.len() {
                            let is_unscrambled = contains_subslice(&buf[fstart..fend], b"KATANA")
                                || contains_subslice(&buf[fstart..fend], b"SEGA")
                                || contains_subslice(&buf[fstart..fend], b"CRI ");
                            if !is_unscrambled {
                                let descrambled = dreamcast_descramble_bytes(&buf[fstart..fend]);
                                buf[fstart..fend].copy_from_slice(&descrambled);
                            }
                            // Apply Dreamcast binhack: shift hardcoded Session-2 LBA literals (shift_lba / shift_lba + 16) down to LBA 0
                            binhack_lba_in_place(&mut buf[fstart..fend], shift_lba);
                            binhack_lba_in_place(&mut buf[..32_768], shift_lba);
                        }
                    }
                }
            }
            pos += rec_len;
        }
    }
}

fn dreamcast_descramble_bytes(input: &[u8]) -> Vec<u8> {
    const MAX_CHUNK: usize = 2048 * 1024;
    let mut out = vec![0u8; input.len()];
    let mut idx = vec![0usize; MAX_CHUNK / 32];
    let mut seed: u32 = input.len() as u32;

    let mut my_rand = || -> u32 {
        seed = (seed.wrapping_mul(2109).wrapping_add(9273)) & 0x7FFF;
        (seed.wrapping_add(0xC000)) & 0x7FFF
    };

    let mut offset = 0usize;
    let mut chunk_sz = MAX_CHUNK;
    while chunk_sz >= 32 {
        while offset + chunk_sz <= input.len() {
            let count = chunk_sz / 32;
            for i in 0..count {
                idx[i] = i;
            }
            for i in (0..count).rev() {
                let x = ((my_rand() as usize) * i) >> 15;
                idx.swap(i, x);
                let dst = offset + idx[i] * 32;
                let src = offset + i * 32;
                out[dst..dst + 32].copy_from_slice(&input[src..src + 32]);
            }
            offset += chunk_sz;
        }
        chunk_sz >>= 1;
    }
    if offset < input.len() {
        out[offset..].copy_from_slice(&input[offset..]);
    }
    out
}

fn binhack_lba_in_place(slice: &mut [u8], shift_lba: u32) {
    if shift_lba == 0 || slice.len() < 4 {
        return;
    }
    // Dreamcast GD-ROM binaries store session start in FAD (LBA + 150) as well as LBA
    let pairs: [([u8; 4], [u8; 4]); 4] = [
        ((shift_lba + 150).to_le_bytes(), 150u32.to_le_bytes()),
        ((shift_lba + 166).to_le_bytes(), 166u32.to_le_bytes()),
        (shift_lba.to_le_bytes(), 0u32.to_le_bytes()),
        ((shift_lba + 16).to_le_bytes(), 16u32.to_le_bytes()),
    ];

    let mut i = 0usize;
    while i + 4 <= slice.len() {
        let word = &mut slice[i..i + 4];
        for (target, replacement) in &pairs {
            if word == target {
                word.copy_from_slice(replacement);
                break;
            }
        }
        i += 4;
    }
}

/// Checks if a single-track .cdi (`tdata01.iso` only) lacks a valid `SEGA SEGAKATANA` boot sector
/// (meaning it is an older non-self-boot rip made for the Utopia Boot Disc).
pub fn is_non_selfboot_single_track(temp_dir: &Path) -> bool {
    let t1 = temp_dir.join("tdata01.iso");
    let t2 = temp_dir.join("tdata02.iso");
    let a1 = temp_dir.join("taudio01.wav");
    if !t1.is_file() || t2.is_file() || a1.is_file() {
        return false;
    }
    let Ok(mut f) = File::open(&t1) else { return false; };
    let mut hdr = [0u8; 32];
    if f.read_exact(&mut hdr).is_err() {
        return false;
    }
    &hdr[0..15] != b"SEGA SEGAKATANA"
}
