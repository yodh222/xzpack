use anyhow::{Context, Result};
use colored::*;
use indicatif::{ProgressBar, ProgressStyle};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use walkdir::WalkDir;
use xz2::stream::{Check, Filters, LzmaOptions, Stream};
use xz2::write::XzEncoder;

const MPEG_TS_KEY: &str = "ts(video)";

const ALREADY_COMPRESSED: &[&str] = &[
    // Video
    "mp4", "mkv", "webm", "mov", "avi", "m4v", "wmv", "flv", "m2v", "m2ts", "mts", MPEG_TS_KEY,
    // Audio
    "mp3", "aac", "ogg", "opus", "m4a", "wma", "flac", "at3",
    // Images
    "jpg", "jpeg", "png", "webp", "avif", "heic", "gif", "jp2", "icns",
    // Archives & containers
    "zip", "rar", "7z", "xz", "gz", "bz2", "zst", "lz4", "cab", "jar", "apk", "ipa", "xpi", "whl",
    "deb", "rpm", "docx", "xlsx", "pptx", "odt", "ods", "epub", "pdf", "pack",
    // Game / media packs
    "psarc", "pak", "pck", "vpk", "bsa",
];

const HIGHLY_COMPRESSIBLE: &[&str] = &[
    "txt", "md", "log", "csv", "tsv", "json", "xml", "yaml", "yml", "toml", "ini", "cfg", "conf",
    "html", "htm", "css", "scss", "svg", "js", "ts", "jsx", "tsx", "py", "rs", "c", "cpp", "h",
    "hpp", "java", "go", "php", "rb", "cs", "sh", "ps1", "bat", "sql", "sqlite", "sqlite3", "db",
    "mdb", "bmp", "wav", "tif", "tiff", "raw", "tar", "iso", "ova", "vdi", "vmdk", "vhdx", "img",
    "exe", "dll", "so", "bin", "obj", "pdb", "map", "mq5", "mqh", "rlib", "rmeta", "o", "npy",
    "smali", "litematic", "nbt", "snbt", "ct", "pnach", "gbf",
];

const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "webm", "mov", "avi", "m4v", "wmv", "m2v", "m2ts", "mts", MPEG_TS_KEY,
];
const IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "webp", "avif", "heic", "gif", "bmp", "tif", "tiff", "icns",
];
const ARCHIVE_EXTS: &[&str] = &[
    "zip", "rar", "7z", "xz", "gz", "bz2", "zst", "jar", "apk", "pack",
];

pub struct EstimateReport {
    pub target: PathBuf,
    pub total_size: u64,
    pub file_count: usize,
    pub skipped_files: usize,
    pub sampled_bytes: u64,
    pub auto_sample: bool,
    pub level: u32,
    pub compressible_size: u64,
    pub already_compressed_size: u64,
    pub other_size: u64,
    pub est_xz_size: f64,
    pub est_savings_bytes: f64,
    pub est_savings_pct: f64,
    pub top_exts: Vec<(String, u64, f64)>,
    pub ext_breakdown: HashMap<String, (u64, f64)>,
    pub video_bytes: u64,
    pub archive_bytes: u64,
    pub image_bytes: u64,
    pub video_pct: f64,
    pub archive_pct: f64,
    pub image_pct: f64,
}

pub fn fmt_size(bytes: f64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes.max(0.0);
    for (i, u) in units.iter().enumerate() {
        if val < 1024.0 || i == units.len() - 1 {
            if i == 0 {
                return format!("{} {}", val as u64, u);
            }
            return format!("{:.2} {}", val, u);
        }
        val /= 1024.0;
    }
    format!("{:.2} TB", val)
}

/// Automatically choose an accurate sampling budget based on target size:
/// - <= 16 MB: 100% full scan (exact)
/// - 16..=256 MB: 12.5% clamped to 16..=28 MB
/// - 256 MB..=2 GB: 32 MB
/// - 2 GB..=10 GB: 48 MB
/// - > 10 GB: 64 MB
pub fn auto_sample_budget_bytes(total_size: u64) -> usize {
    const MB: u64 = 1024 * 1024;
    if total_size <= 16 * MB {
        total_size as usize
    } else if total_size <= 256 * MB {
        (total_size / 8).clamp(16 * MB, 28 * MB) as usize
    } else if total_size <= 2048 * MB {
        (32 * MB) as usize
    } else if total_size <= 10 * 1024 * MB {
        (48 * MB) as usize
    } else {
        (64 * MB) as usize
    }
}

fn estimator_worker_count(level: u32) -> usize {
    let total = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let anti_lag = if total >= 8 {
        total - 2
    } else if total >= 4 {
        total - 1
    } else {
        total
    };
    let cap = match level.clamp(0, 9) {
        0..=6 => 8,
        7 => 6,
        _ => 4,
    };
    anti_lag.min(cap).max(1)
}

fn preset_dict_size(preset: u32) -> u32 {
    match preset {
        0 => 256 * 1024,
        1 => 1024 * 1024,
        2 => 2 * 1024 * 1024,
        3 | 4 => 4 * 1024 * 1024,
        5 | 6 => 8 * 1024 * 1024,
        7 => 16 * 1024 * 1024,
        8 => 32 * 1024 * 1024,
        _ => 64 * 1024 * 1024,
    }
}

fn read_up_to<R: Read>(reader: &mut R, max: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; max];
    let mut total = 0;
    while total < max {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    buf.truncate(total);
    Ok(buf)
}

/// Detect whether a `.ts` file is an MPEG Transport Stream video rather than TypeScript source.
fn is_mpeg_ts(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let Ok(buf) = read_up_to(&mut f, 576) else {
        return false;
    };
    // Standard 188-byte MPEG-TS packets start with sync byte 0x47
    if buf.len() >= 377 && buf[0] == 0x47 && buf[188] == 0x47 && buf[376] == 0x47 {
        return true;
    }
    if buf.len() >= 189 && buf[0] == 0x47 && buf[188] == 0x47 {
        return true;
    }
    // 192-byte BDAV M2TS packets have sync byte 0x47 at offset 4
    if buf.len() >= 389 && buf[4] == 0x47 && buf[196] == 0x47 && buf[388] == 0x47 {
        return true;
    }
    false
}

fn classify_ext(path: &Path) -> String {
    let raw = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(noext)".to_string());

    if raw == "ts" && is_mpeg_ts(path) {
        MPEG_TS_KEY.to_string()
    } else {
        raw
    }
}

fn heuristic_ratio(ext: &str) -> f64 {
    if ALREADY_COMPRESSED.contains(&ext) {
        0.98
    } else if HIGHLY_COMPRESSIBLE.contains(&ext) {
        0.35
    } else {
        0.75
    }
}

/// Sample `num_slices` evenly spaced interior chunks from a file without exceeding `max_sample`.
fn sample_file_slices(
    path: &Path,
    file_size: u64,
    max_sample: usize,
    num_slices: usize,
) -> Result<Vec<u8>> {
    if max_sample == 0 || file_size == 0 {
        return Ok(Vec::new());
    }

    let mut f = File::open(path)?;
    if file_size <= max_sample as u64 {
        return Ok(read_up_to(&mut f, file_size as usize)?);
    }

    let slices = if max_sample < 48 * 1024 {
        1
    } else {
        num_slices.clamp(1, 6)
    };
    let chunk = (max_sample / slices).max(1);
    let mut out = Vec::with_capacity(chunk * slices);

    for i in 0..slices {
        let frac = (i as f64 + 1.0) / (slices as f64 + 1.0);
        let center = (file_size as f64 * frac) as u64;
        let half = (chunk / 2) as u64;
        let pos = center
            .saturating_sub(half)
            .min(file_size.saturating_sub(chunk as u64));
        f.seek(SeekFrom::Start(pos))?;
        let part = read_up_to(&mut f, chunk)?;
        out.extend_from_slice(&part);
    }
    Ok(out)
}

/// Unbiased size-weighted systematic sampling across all files of one extension.
/// Every byte in the extension has equal probability of being sampled, eliminating
/// bias toward either giant files or tiny files.
fn collect_extension_sample(
    items: &[(u64, PathBuf)],
    ext_tot: u64,
    ext_budget: usize,
) -> (Vec<u8>, usize) {
    let mut raw_buf = Vec::with_capacity(ext_budget.min(8 * 1024 * 1024));
    let mut skipped = 0usize;

    if items.is_empty() || ext_budget == 0 || ext_tot == 0 {
        return (raw_buf, skipped);
    }

    // If total bytes for this extension fit within the budget, read 100% (exact!)
    if ext_tot <= ext_budget as u64 {
        for (sz, fp) in items {
            match sample_file_slices(fp, *sz, *sz as usize, 1) {
                Ok(chunk) => raw_buf.extend_from_slice(&chunk),
                Err(_) => skipped += 1,
            }
        }
        return (raw_buf, skipped);
    }

    // Size-weighted systematic strata across cumulative byte offsets
    let num_slots = (ext_budget / (256 * 1024)).clamp(6, 48);
    let slot_bytes = (ext_budget / num_slots).max(16 * 1024);
    let mut slot_counts: HashMap<usize, usize> = HashMap::new();

    let mut file_idx = 0usize;
    let mut cum_end = items[0].0;
    for s in 0..num_slots {
        let target_byte = ((s as f64 + 0.5) * (ext_tot as f64 / num_slots as f64)) as u64;
        while file_idx + 1 < items.len() && cum_end <= target_byte {
            file_idx += 1;
            cum_end = cum_end.saturating_add(items[file_idx].0);
        }
        *slot_counts.entry(file_idx).or_default() += 1;
    }

    // Sample all selected strata files proportionally to their assigned slot count
    let mut sampled_indices: Vec<(usize, usize)> = slot_counts.into_iter().collect();
    sampled_indices.sort_unstable_by_key(|(idx, _)| *idx);

    let mut visited: HashSet<usize> = HashSet::with_capacity(sampled_indices.len());
    for (idx, slots) in sampled_indices {
        if raw_buf.len() >= ext_budget {
            break;
        }
        visited.insert(idx);
        let (sz, fp) = &items[idx];
        let rem = ext_budget - raw_buf.len();
        let want = (slots * slot_bytes).min(*sz as usize).min(rem);
        let slices = if want >= *sz as usize {
            1
        } else {
            slots.clamp(2, 6)
        };
        match sample_file_slices(fp, *sz, want, slices) {
            Ok(chunk) => raw_buf.extend_from_slice(&chunk),
            Err(_) => skipped += 1,
        }
    }

    // If many small files left remaining budget, top up evenly across unsampled files
    if raw_buf.len() < ext_budget && visited.len() < items.len() {
        let unsampled: Vec<usize> = (0..items.len()).filter(|i| !visited.contains(i)).collect();
        let step = (unsampled.len() / 64).max(1);
        for &idx in unsampled.iter().step_by(step) {
            if raw_buf.len() >= ext_budget {
                break;
            }
            let (sz, fp) = &items[idx];
            let rem = ext_budget - raw_buf.len();
            let take = (*sz as usize).min(slot_bytes).min(rem);
            match sample_file_slices(fp, *sz, take, 2) {
                Ok(chunk) => raw_buf.extend_from_slice(&chunk),
                Err(_) => skipped += 1,
            }
        }
    }

    (raw_buf, skipped)
}

/// Measure real XZ ratio at the EXACT requested preset (0..=9), capping only dictionary
/// allocation to `data.len()` so high presets stay fast & RAM-safe with identical accuracy.
fn measure_xz_ratio(data: &[u8], level: u32) -> f64 {
    if data.is_empty() {
        return 1.0;
    }
    let preset = level.clamp(0, 9);
    let max_dict = preset_dict_size(preset);
    let eff_dict = (data.len().min(max_dict as usize) as u32).max(64 * 1024);

    let encoder_res = LzmaOptions::new_preset(preset).and_then(|mut opts| {
        opts.dict_size(eff_dict);
        let mut filters = Filters::new();
        filters.lzma2(&opts);
        Stream::new_stream_encoder(&filters, Check::Crc64)
            .map(|stream| XzEncoder::new_stream(Vec::new(), stream))
    });

    let mut encoder = match encoder_res {
        Ok(enc) => enc,
        Err(_) => XzEncoder::new(Vec::new(), preset),
    };

    if encoder.write_all(data).is_err() {
        return 1.0;
    }
    match encoder.finish() {
        Ok(compressed) => (compressed.len() as f64 / data.len() as f64).min(1.0),
        Err(_) => 1.0,
    }
}

pub fn estimate_path(
    target: &Path,
    sample_mb: Option<usize>,
    level: u32,
) -> Result<EstimateReport> {
    estimate_path_internal(target, sample_mb, level, true)
}

fn estimate_path_internal(
    target: &Path,
    sample_mb: Option<usize>,
    level: u32,
    parallel_exts: bool,
) -> Result<EstimateReport> {
    if !target.exists() {
        anyhow::bail!("Path tidak ditemukan: {}", target.display());
    }

    let preset = level.clamp(0, 9);
    let is_dir = target.is_dir();
    let mut files: Vec<(PathBuf, u64, String)> = Vec::new();
    let mut ext_sizes: HashMap<String, u64> = HashMap::new();
    let mut total_size: u64 = 0;
    let mut dir_count: usize = 0;
    let mut skipped_files: usize = 0;

    if target.is_file() {
        let sz = target
            .metadata()
            .with_context(|| format!("Gagal membaca metadata {}", target.display()))?
            .len();
        let ext = classify_ext(target);
        total_size = sz;
        *ext_sizes.entry(ext.clone()).or_default() += sz;
        files.push((target.to_path_buf(), sz, ext));
    } else {
        for entry_res in WalkDir::new(target).follow_links(false) {
            let entry = match entry_res {
                Ok(e) => e,
                Err(_) => {
                    skipped_files += 1;
                    continue;
                }
            };
            let ft = entry.file_type();
            if ft.is_dir() {
                dir_count += 1;
            } else if ft.is_file() {
                match entry.metadata() {
                    Ok(meta) => {
                        let sz = meta.len();
                        let ext = classify_ext(entry.path());
                        total_size += sz;
                        *ext_sizes.entry(ext.clone()).or_default() += sz;
                        files.push((entry.into_path(), sz, ext));
                    }
                    Err(_) => {
                        skipped_files += 1;
                    }
                }
            }
        }
    }

    let auto_sample = sample_mb.is_none();

    if total_size == 0 {
        return Ok(EstimateReport {
            target: target.to_path_buf(),
            total_size: 0,
            file_count: files.len(),
            skipped_files,
            sampled_bytes: 0,
            auto_sample,
            level: preset,
            compressible_size: 0,
            already_compressed_size: 0,
            other_size: 0,
            est_xz_size: 0.0,
            est_savings_bytes: 0.0,
            est_savings_pct: 0.0,
            top_exts: Vec::new(),
            ext_breakdown: HashMap::new(),
            video_bytes: 0,
            archive_bytes: 0,
            image_bytes: 0,
            video_pct: 0.0,
            archive_pct: 0.0,
            image_pct: 0.0,
        });
    }

    let mut compressible_size = 0u64;
    let mut already_compressed_size = 0u64;
    let mut other_size = 0u64;
    let mut by_ext: HashMap<String, Vec<(u64, PathBuf)>> = HashMap::new();

    for (fp, sz, ext) in &files {
        if ALREADY_COMPRESSED.contains(&ext.as_str()) {
            already_compressed_size += *sz;
        } else if HIGHLY_COMPRESSIBLE.contains(&ext.as_str()) {
            compressible_size += *sz;
        } else {
            other_size += *sz;
        }
        if *sz > 0 {
            by_ext
                .entry(ext.clone())
                .or_default()
                .push((*sz, fp.clone()));
        }
    }

    let budget_bytes = match sample_mb {
        Some(mb) => mb.max(1) * 1024 * 1024,
        None => auto_sample_budget_bytes(total_size),
    };

    let mut sorted_exts: Vec<(String, u64)> =
        ext_sizes.iter().map(|(k, v)| (k.clone(), *v)).collect();
    sorted_exts.sort_by_key(|a| Reverse(a.1));

    struct ExtJob {
        ext: String,
        ext_tot: u64,
        ext_budget: usize,
        items: Vec<(u64, PathBuf)>,
    }

    let mut jobs: Vec<ExtJob> = Vec::new();
    let mut ext_ratios: HashMap<String, f64> = HashMap::new();
    let mut est_xz_size = 0.0_f64;

    for (ext, ext_tot) in &sorted_exts {
        let proportion = *ext_tot as f64 / total_size as f64;
        // Skip only tiny extensions (< 0.1%) unless total folder fits in budget
        if total_size > budget_bytes as u64 && proportion < 0.001 {
            let r = heuristic_ratio(ext.as_str());
            ext_ratios.insert(ext.clone(), r);
            est_xz_size += *ext_tot as f64 * r;
            continue;
        }

        let ext_budget = if total_size <= budget_bytes as u64 {
            *ext_tot as usize
        } else {
            ((budget_bytes as f64 * proportion) as usize)
                .max(128 * 1024)
                .min(*ext_tot as usize)
        };
        let mut items = by_ext.remove(ext).unwrap_or_default();
        items.sort_by_key(|a| Reverse(a.0));
        jobs.push(ExtJob {
            ext: ext.clone(),
            ext_tot: *ext_tot,
            ext_budget,
            items,
        });
    }

    let sampled_bytes_total = AtomicUsize::new(0);
    let skipped_sample_total = AtomicUsize::new(0);

    let results: Vec<(String, u64, f64)> = if parallel_exts && jobs.len() > 1 {
        let workers = estimator_worker_count(preset).min(jobs.len());
        let next_idx = AtomicUsize::new(0);
        let out_mutex: Mutex<Vec<(String, u64, f64)>> = Mutex::new(Vec::with_capacity(jobs.len()));

        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| {
                    loop {
                        let i = next_idx.fetch_add(1, Ordering::Relaxed);
                        if i >= jobs.len() {
                            break;
                        }
                        let job = &jobs[i];
                        let (raw_buf, sk) =
                            collect_extension_sample(&job.items, job.ext_tot, job.ext_budget);
                        skipped_sample_total.fetch_add(sk, Ordering::Relaxed);
                        sampled_bytes_total.fetch_add(raw_buf.len(), Ordering::Relaxed);
                        let ratio = if raw_buf.is_empty() {
                            heuristic_ratio(job.ext.as_str())
                        } else {
                            measure_xz_ratio(&raw_buf, preset)
                        };
                        out_mutex
                            .lock()
                            .unwrap()
                            .push((job.ext.clone(), job.ext_tot, ratio));
                    }
                });
            }
        });

        out_mutex.into_inner().unwrap()
    } else {
        jobs.iter()
            .map(|job| {
                let (raw_buf, sk) =
                    collect_extension_sample(&job.items, job.ext_tot, job.ext_budget);
                skipped_sample_total.fetch_add(sk, Ordering::Relaxed);
                sampled_bytes_total.fetch_add(raw_buf.len(), Ordering::Relaxed);
                let ratio = if raw_buf.is_empty() {
                    heuristic_ratio(job.ext.as_str())
                } else {
                    measure_xz_ratio(&raw_buf, preset)
                };
                (job.ext.clone(), job.ext_tot, ratio)
            })
            .collect()
    };

    skipped_files += skipped_sample_total.load(Ordering::Relaxed);
    let sampled_bytes = (sampled_bytes_total.load(Ordering::Relaxed) as u64).min(total_size);

    for (ext, ext_tot, ratio) in results {
        ext_ratios.insert(ext, ratio);
        est_xz_size += ext_tot as f64 * ratio;
    }

    // Account for compressed tar header & alignment overhead on directories with many files
    if is_dir {
        let tar_entries = (files.len() + dir_count) as f64;
        let raw_tar_meta = tar_entries * 512.0 + files.len() as f64 * 256.0 + 1024.0;
        let compressed_tar_meta = raw_tar_meta * 0.12;
        est_xz_size = (est_xz_size + compressed_tar_meta).min(total_size as f64 * 1.02);
    }

    let est_savings_bytes = (total_size as f64 - est_xz_size).max(0.0);
    let est_savings_pct = (est_savings_bytes / total_size as f64) * 100.0;

    let ext_breakdown: HashMap<String, (u64, f64)> = sorted_exts
        .iter()
        .map(|(ext, sz)| {
            let r = *ext_ratios.get(ext).unwrap_or(&1.0);
            (ext.clone(), (*sz, *sz as f64 * r))
        })
        .collect();

    let top_exts = sorted_exts
        .into_iter()
        .take(6)
        .map(|(ext, sz)| {
            let r = *ext_ratios.get(&ext).unwrap_or(&1.0);
            (ext, sz, (1.0 - r) * 100.0)
        })
        .collect();

    let sum_ext_bytes =
        |list: &[&str]| -> u64 { list.iter().filter_map(|e| ext_sizes.get(*e)).sum() };
    let video_bytes = sum_ext_bytes(VIDEO_EXTS);
    let archive_bytes = sum_ext_bytes(ARCHIVE_EXTS);
    let image_bytes = sum_ext_bytes(IMAGE_EXTS);

    Ok(EstimateReport {
        target: target.to_path_buf(),
        total_size,
        file_count: files.len(),
        skipped_files,
        sampled_bytes,
        auto_sample,
        level: preset,
        compressible_size,
        already_compressed_size,
        other_size,
        est_xz_size,
        est_savings_bytes,
        est_savings_pct,
        top_exts,
        ext_breakdown,
        video_bytes,
        archive_bytes,
        image_bytes,
        video_pct: (video_bytes as f64 / total_size as f64) * 100.0,
        archive_pct: (archive_bytes as f64 / total_size as f64) * 100.0,
        image_pct: (image_bytes as f64 / total_size as f64) * 100.0,
    })
}

/// Estimate multiple targets in parallel with a clean spinner that clears once finished.
pub fn estimate_many(
    paths: &[PathBuf],
    sample_mb: Option<usize>,
    level: u32,
    fail_fast: bool,
) -> Result<(Vec<EstimateReport>, usize)> {
    if paths.len() <= 1 {
        let mut reports = Vec::with_capacity(paths.len());
        let mut err_count = 0usize;
        if let Some(p) = paths.first() {
            match estimate_path(p, sample_mb, level) {
                Ok(r) => reports.push(r),
                Err(e) => {
                    if fail_fast {
                        return Err(e);
                    }
                    err_count += 1;
                    eprintln!("{} {}: {}", "[ERROR]".red().bold(), p.display(), e);
                }
            }
        }
        return Ok((reports, err_count));
    }

    let pb = ProgressBar::new_spinner();
    pb.set_style(
        ProgressStyle::with_template("{spinner:.cyan} {msg}")
            .unwrap()
            .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏ "),
    );
    pb.enable_steady_tick(Duration::from_millis(100));
    pb.set_message(format!("Mengestimasi [0/{}] target secara paralel...", paths.len()));

    let workers = estimator_worker_count(level).min(paths.len());
    let next_idx = AtomicUsize::new(0);
    let done_count = AtomicUsize::new(0);
    let slots: Mutex<Vec<Option<Result<EstimateReport>>>> =
        Mutex::new((0..paths.len()).map(|_| None).collect());

    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= paths.len() {
                        break;
                    }
                    let res = estimate_path_internal(&paths[i], sample_mb, level, false);
                    slots.lock().unwrap()[i] = Some(res);
                    let done = done_count.fetch_add(1, Ordering::Relaxed) + 1;
                    pb.set_message(format!(
                        "Mengestimasi [{}/{}]: {}",
                        done,
                        paths.len(),
                        paths[i].display()
                    ));
                }
            });
        }
    });

    pb.finish_and_clear();

    let mut reports = Vec::with_capacity(paths.len());
    let mut err_count = 0usize;
    let results = slots.into_inner().unwrap();

    for (i, item) in results.into_iter().enumerate() {
        if let Some(res) = item {
            match res {
                Ok(r) => reports.push(r),
                Err(e) => {
                    if fail_fast {
                        return Err(e);
                    }
                    err_count += 1;
                    eprintln!("{} {}: {}", "[ERROR]".red().bold(), paths[i].display(), e);
                }
            }
        }
    }

    Ok((reports, err_count))
}

fn format_ext_label(ext: &str) -> String {
    if ext == "(noext)" {
        ext.to_string()
    } else if ext == MPEG_TS_KEY {
        ".ts (video)".to_string()
    } else {
        format!(".{}", ext)
    }
}

fn truncate_display(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        s.to_string()
    } else if max_chars <= 3 {
        chars.into_iter().take(max_chars).collect()
    } else {
        let prefix: String = chars.into_iter().take(max_chars - 3).collect();
        format!("{}...", prefix)
    }
}

fn format_sampling_info(sampled: u64, total: u64, auto: bool, level: u32) -> String {
    let mode = if auto { "Auto" } else { "Manual" };
    if total == 0 {
        format!("{} (level {})", mode, level)
    } else if sampled >= total {
        format!("{} 100% full scan (level {})", mode, level)
    } else {
        let pct = (sampled as f64 / total as f64) * 100.0;
        format!(
            "{} ({} / {:.1}% disampling, level {})",
            mode,
            fmt_size(sampled as f64),
            pct,
            level
        )
    }
}

fn print_verdict_block(est_savings_pct: f64, video_pct: f64, archive_pct: f64, image_pct: f64) {
    if est_savings_pct >= 35.0 {
        println!(
            "{} {} Sangat cocok dikompres ke .xz / .tar.xz!",
            "VERDICT :".bold(),
            "[WORTH IT!]".green().bold()
        );
    } else if est_savings_pct >= 15.0 {
        println!(
            "{} {} Masih lumayan hemat untuk dikompres ke .xz.",
            "VERDICT :".bold(),
            "[LUMAYAN]".yellow().bold()
        );
    } else {
        println!(
            "{} {} Penghematan terlalu kecil & cuma buang waktu CPU.",
            "VERDICT :".bold(),
            "[TIDAK WORTH .xz!]".red().bold()
        );
        if video_pct >= 40.0 {
            println!(
                "  {} {:.0}% isinya VIDEO -> kecilkan dengan re-encode FFmpeg/HandBrake ke HEVC (H.265) / AV1.",
                "->".yellow(),
                video_pct
            );
        }
        if archive_pct >= 40.0 {
            println!(
                "  {} {:.0}% isinya ARSIP (.zip/.rar/.7z/.jar/.pack) yang sudah terkompresi.",
                "->".yellow(),
                archive_pct
            );
        }
        if image_pct >= 40.0 {
            println!(
                "  {} {:.0}% isinya GAMBAR -> convert ke WebP/AVIF kalau mau jauh lebih kecil.",
                "->".yellow(),
                image_pct
            );
        }
    }
}

fn short_status_badge(r: &EstimateReport, is_skipped: bool) -> ColoredString {
    if is_skipped {
        "[SKIP <15%]".yellow().bold()
    } else if r.total_size == 0 {
        "[KOSONG]".dimmed()
    } else if r.est_savings_pct >= 35.0 {
        "[WORTH IT!]".green().bold()
    } else if r.est_savings_pct >= 15.0 {
        "[LUMAYAN]".yellow().bold()
    } else {
        "[TIDAK WORTH]".red().bold()
    }
}

/// Merge multiple target reports into ONE unified summary view.
pub fn print_combined_report(
    reports: &[EstimateReport],
    skipped_indices: &HashSet<usize>,
    mode_label: Option<&str>,
) {
    if reports.is_empty() {
        return;
    }
    if reports.len() == 1 && skipped_indices.is_empty() && mode_label.is_none() {
        print_report(&reports[0]);
        return;
    }

    let sep = "=".repeat(76).dimmed();
    let line = "-".repeat(76).dimmed();

    let mut total_size = 0u64;
    let mut total_files = 0usize;
    let mut total_skipped_files = 0usize;
    let mut total_sampled = 0u64;
    let mut compressible_size = 0u64;
    let mut already_compressed_size = 0u64;
    let mut other_size = 0u64;
    let mut est_xz_size = 0.0_f64;
    let mut video_bytes = 0u64;
    let mut archive_bytes = 0u64;
    let mut image_bytes = 0u64;
    let mut merged_exts: HashMap<String, (u64, f64)> = HashMap::new();

    let mut sel_orig = 0u64;
    let mut sel_est = 0.0_f64;
    let mut sel_count = 0usize;

    let auto_sample = reports.first().is_some_and(|r| r.auto_sample);
    let level = reports.first().map(|r| r.level).unwrap_or(6);

    for (idx, r) in reports.iter().enumerate() {
        total_size += r.total_size;
        total_files += r.file_count;
        total_skipped_files += r.skipped_files;
        total_sampled += r.sampled_bytes;
        compressible_size += r.compressible_size;
        already_compressed_size += r.already_compressed_size;
        other_size += r.other_size;
        est_xz_size += r.est_xz_size;
        video_bytes += r.video_bytes;
        archive_bytes += r.archive_bytes;
        image_bytes += r.image_bytes;

        for (ext, (raw, est)) in &r.ext_breakdown {
            let entry = merged_exts.entry(ext.clone()).or_insert((0, 0.0));
            entry.0 += *raw;
            entry.1 += *est;
        }

        if !skipped_indices.contains(&idx) {
            sel_orig += r.total_size;
            sel_est += r.est_xz_size;
            sel_count += 1;
        }
    }

    println!("{}", sep);
    if let Some(mode) = mode_label {
        println!(
            "{} {} target ({})",
            "ESTIMASI GABUNGAN :".bold(),
            reports.len().to_string().bright_cyan().bold(),
            mode.cyan()
        );
    } else {
        println!(
            "{} {} target",
            "ESTIMASI GABUNGAN :".bold(),
            reports.len().to_string().bright_cyan().bold()
        );
    }
    println!(
        "{} {} ({} file)",
        "Total Ukuran      :".bold(),
        fmt_size(total_size as f64).yellow().bold(),
        total_files
    );
    println!(
        "{} {}",
        "Mode Sampling     :".bold(),
        format_sampling_info(total_sampled, total_size, auto_sample, level).dimmed()
    );

    if total_skipped_files > 0 {
        println!(
            "{} {} file/entri tidak dapat dibaca saat estimasi.",
            "[WARN]".yellow().bold(),
            total_skipped_files
        );
    }

    println!("{}", line);
    println!("{}", "Rincian per Target:".bold());
    println!(
        "  {:<28} {:>10} {:>10} {:>7}  {}",
        "Target".dimmed(),
        "Asli".dimmed(),
        "Est. .xz".dimmed(),
        "Hemat".dimmed(),
        "Status".dimmed()
    );
    for (idx, r) in reports.iter().enumerate() {
        let label = truncate_display(&r.target.display().to_string(), 28);
        let badge = short_status_badge(r, skipped_indices.contains(&idx));
        println!(
            "  {:<28} {:>10} {:>10} {:>6.1}%  {}",
            label.cyan(),
            fmt_size(r.total_size as f64),
            fmt_size(r.est_xz_size),
            r.est_savings_pct,
            badge
        );
    }

    if total_size == 0 {
        println!("{}", line);
        println!("{}", "Semua target kosong (0 B).".dimmed());
        println!("{}", sep);
        return;
    }

    let total_f = total_size as f64;
    println!("{}", line);
    println!("{}", "Komposisi Gabungan:".bold());
    println!(
        "  - {:<22}: {:>10} ({:5.1}%)",
        "Sangat Bisa Dikompres",
        fmt_size(compressible_size as f64),
        (compressible_size as f64 / total_f) * 100.0
    );
    println!(
        "  - {:<22}: {:>10} ({:5.1}%)",
        "Sudah Terkompresi",
        fmt_size(already_compressed_size as f64),
        (already_compressed_size as f64 / total_f) * 100.0
    );
    println!(
        "  - {:<22}: {:>10} ({:5.1}%)",
        "Lainnya / Biner",
        fmt_size(other_size as f64),
        (other_size as f64 / total_f) * 100.0
    );

    let mut top_merged: Vec<(String, u64, f64)> = merged_exts
        .into_iter()
        .map(|(ext, (raw, est))| {
            let save_pct = if raw > 0 {
                ((raw as f64 - est).max(0.0) / raw as f64) * 100.0
            } else {
                0.0
            };
            (ext, raw, save_pct)
        })
        .collect();
    top_merged.sort_by_key(|a| Reverse(a.1));

    println!("\n{}", "Top Ekstensi Terbesar (Gabungan):".bold());
    for (ext, sz, save_pct) in top_merged.into_iter().take(6) {
        println!(
            "  - {:<12}: {:>10} ({:5.1}%)  -> hemat ~{:4.1}%",
            format_ext_label(&ext),
            fmt_size(sz as f64),
            (sz as f64 / total_f) * 100.0,
            save_pct
        );
    }

    let save_bytes = (total_f - est_xz_size).max(0.0);
    let save_pct = (save_bytes / total_f) * 100.0;

    println!("{}", line);
    println!(
        "{} ~{}  (hemat ~{} / {:.1}%)",
        "Total Estimasi .xz :".bold(),
        fmt_size(est_xz_size).bright_cyan().bold(),
        fmt_size(save_bytes).green().bold(),
        save_pct
    );

    if !skipped_indices.is_empty() {
        let sel_save = (sel_orig as f64 - sel_est).max(0.0);
        let sel_pct = if sel_orig > 0 {
            (sel_save / sel_orig as f64) * 100.0
        } else {
            0.0
        };
        println!(
            "{} {}/{} target | {} -> ~{} (hemat ~{} / {:.1}%)",
            "Target Dipilih     :".bold(),
            sel_count,
            reports.len(),
            fmt_size(sel_orig as f64).yellow().bold(),
            fmt_size(sel_est).bright_cyan().bold(),
            fmt_size(sel_save).green().bold(),
            sel_pct
        );
    }

    println!("{}", line);
    print_verdict_block(
        save_pct,
        (video_bytes as f64 / total_f) * 100.0,
        (archive_bytes as f64 / total_f) * 100.0,
        (image_bytes as f64 / total_f) * 100.0,
    );
    println!("{}", sep);
}

pub fn print_report(r: &EstimateReport) {
    let sep = "=".repeat(68).dimmed();
    let line = "-".repeat(68).dimmed();

    println!("{}", sep);
    println!(
        "{} {}",
        "TARGET        :".bold(),
        r.target.display().to_string().cyan()
    );
    println!(
        "{} {} ({} file)",
        "Total Ukuran  :".bold(),
        fmt_size(r.total_size as f64).yellow().bold(),
        r.file_count
    );
    println!(
        "{} {}",
        "Mode Sampling :".bold(),
        format_sampling_info(r.sampled_bytes, r.total_size, r.auto_sample, r.level).dimmed()
    );

    if r.skipped_files > 0 {
        println!(
            "{} {} file/entri tidak dapat dibaca saat estimasi.",
            "[WARN]".yellow().bold(),
            r.skipped_files
        );
    }

    if r.total_size == 0 {
        println!("{}", "Folder kosong (0 B).".dimmed());
        println!("{}", sep);
        return;
    }

    println!("{}", line);
    println!("{}", "Komposisi:".bold());
    let total_f = r.total_size as f64;
    println!(
        "  - {:<22}: {:>10} ({:5.1}%)",
        "Sangat Bisa Dikompres",
        fmt_size(r.compressible_size as f64),
        (r.compressible_size as f64 / total_f) * 100.0
    );
    println!(
        "  - {:<22}: {:>10} ({:5.1}%)",
        "Sudah Terkompresi",
        fmt_size(r.already_compressed_size as f64),
        (r.already_compressed_size as f64 / total_f) * 100.0
    );
    println!(
        "  - {:<22}: {:>10} ({:5.1}%)",
        "Lainnya / Biner",
        fmt_size(r.other_size as f64),
        (r.other_size as f64 / total_f) * 100.0
    );

    println!("\n{}", "Top Ekstensi Terbesar & Estimasi Hemat .xz:".bold());
    for (ext, sz, save_pct) in &r.top_exts {
        println!(
            "  - {:<12}: {:>10} ({:5.1}%)  -> hemat ~{:4.1}%",
            format_ext_label(ext),
            fmt_size(*sz as f64),
            (*sz as f64 / total_f) * 100.0,
            save_pct
        );
    }

    println!("{}", line);
    println!(
        "{} ~{}  (hemat ~{} / {:.1}%)",
        "Estimasi Hasil .xz :".bold(),
        fmt_size(r.est_xz_size).bright_cyan().bold(),
        fmt_size(r.est_savings_bytes).green().bold(),
        r.est_savings_pct
    );
    println!("{}", line);

    print_verdict_block(r.est_savings_pct, r.video_pct, r.archive_pct, r.image_pct);
    println!("{}", sep);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "xzpack_est_test_{}_{}_{}",
                tag,
                std::process::id(),
                id
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ts_typescript_classified_as_compressible_not_video() {
        let dir = TestDir::new("ts_code");
        let ts_file = dir.0.join("app.ts");
        let content = "export function greet(name: string): string { return `hello ${name}`; }\n"
            .repeat(500);
        std::fs::write(&ts_file, content).unwrap();

        let report = estimate_path(&dir.0, None, 6).unwrap();
        assert_eq!(report.compressible_size, report.total_size);
        assert_eq!(report.already_compressed_size, 0);
        assert_eq!(report.video_pct, 0.0);
        assert!(report.auto_sample);
        assert_eq!(report.sampled_bytes, report.total_size);
        assert!(report.est_savings_pct > 50.0);
    }

    #[test]
    fn ts_mpeg_video_classified_as_video() {
        let dir = TestDir::new("ts_mpeg");
        let ts_file = dir.0.join("clip.ts");
        let mut fake_mpeg = vec![0xAAu8; 188 * 10];
        for i in 0..10 {
            fake_mpeg[i * 188] = 0x47;
        }
        std::fs::write(&ts_file, &fake_mpeg).unwrap();

        let report = estimate_path(&dir.0, None, 6).unwrap();
        assert_eq!(report.already_compressed_size, report.total_size);
        assert_eq!(report.compressible_size, 0);
        assert!((report.video_pct - 100.0).abs() < 0.01);
    }

    #[test]
    fn sample_file_slices_respects_small_budget() {
        let dir = TestDir::new("sample_budget");
        let fp = dir.0.join("big.txt");
        let data = vec![b'A'; 100 * 1024];
        std::fs::write(&fp, &data).unwrap();

        let sampled = sample_file_slices(&fp, data.len() as u64, 1024, 3).unwrap();
        assert_eq!(sampled.len(), 1024);

        let sampled_large = sample_file_slices(&fp, data.len() as u64, 60 * 1024, 3).unwrap();
        assert!(sampled_large.len() <= 60 * 1024);
    }

    #[test]
    fn auto_budget_scales_with_target_size() {
        const MB: u64 = 1024 * 1024;
        assert_eq!(auto_sample_budget_bytes(5 * MB), (5 * MB) as usize);
        assert_eq!(auto_sample_budget_bytes(16 * MB), (16 * MB) as usize);
        assert!(auto_sample_budget_bytes(200 * MB) >= (16 * MB) as usize);
        assert_eq!(auto_sample_budget_bytes(1000 * MB), (32 * MB) as usize);
        assert_eq!(auto_sample_budget_bytes(5000 * MB), (48 * MB) as usize);
        assert_eq!(auto_sample_budget_bytes(20000 * MB), (64 * MB) as usize);
    }
}
