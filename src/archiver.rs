use crate::estimator::fmt_size;
use anyhow::{Context, Result};
use colored::*;
use indicatif::{ProgressBar, ProgressStyle};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use walkdir::WalkDir;
use xz2::bufread::XzDecoder;
use xz2::stream::MtStreamBuilder;
use xz2::write::XzEncoder;

const IO_BUF_SIZE: usize = 2 * 1024 * 1024; // 2 MB buffered I/O to prevent disk thrashing
static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[cfg(windows)]
pub fn apply_anti_lag_priority(normal_priority: bool) -> &'static str {
    use windows_sys::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, NORMAL_PRIORITY_CLASS, SetPriorityClass,
    };
    unsafe {
        let proc = GetCurrentProcess();
        if normal_priority {
            SetPriorityClass(proc, NORMAL_PRIORITY_CLASS);
            "Normal (full)"
        } else {
            let ok = SetPriorityClass(proc, BELOW_NORMAL_PRIORITY_CLASS);
            if ok != 0 {
                "BelowNormal (anti-lag)"
            } else {
                "Normal"
            }
        }
    }
}

#[cfg(not(windows))]
pub fn apply_anti_lag_priority(_normal_priority: bool) -> &'static str {
    "Standard"
}

#[cfg(windows)]
fn available_memory_bytes() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut status) != 0 {
            Some(status.ullAvailPhys)
        } else {
            None
        }
    }
}

#[cfg(not(windows))]
fn available_memory_bytes() -> Option<u64> {
    None
}

/// Choose maximum threads while reserving 1-2 logical cores for Windows UI/browser/audio.
pub fn recommended_threads(max_priority: bool) -> (u32, u32) {
    let total = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4);
    let used = if max_priority {
        total
    } else if total >= 8 {
        total - 2
    } else if total >= 4 {
        total - 1
    } else {
        total
    };
    (used.max(1), total)
}

fn block_size_for_level(preset: u32) -> u64 {
    match preset {
        0..=3 => 16 * 1024 * 1024, // 16 MB per thread block
        4..=6 => 32 * 1024 * 1024, // 32 MB per thread block
        _ => 64 * 1024 * 1024,     // 64 MB per thread block for high levels
    }
}

/// Conservative upper bound of RAM needed per LZMA2 MT worker thread.
fn estimated_mem_per_thread(preset: u32, block_size: u64) -> u64 {
    let dict_bytes: u64 = match preset {
        0 => 256 * 1024,
        1 => 1024 * 1024,
        2 => 2 * 1024 * 1024,
        3 | 4 => 4 * 1024 * 1024,
        5 | 6 => 8 * 1024 * 1024,
        7 => 16 * 1024 * 1024,
        8 => 32 * 1024 * 1024,
        _ => 64 * 1024 * 1024,
    };
    dict_bytes * 12 + block_size * 3
}

/// Tune thread count for small inputs and available RAM so high presets don't cause swap lag.
fn tune_threads(
    requested_threads: u32,
    explicit_threads: bool,
    max_priority: bool,
    level: u32,
    total_input_bytes: u64,
) -> (u32, Option<String>) {
    let preset = level.clamp(0, 9);
    let block_size = block_size_for_level(preset);
    let mut threads = requested_threads.max(1);
    let mut note: Option<String> = None;

    // Avoid spawning idle worker threads when input fits in fewer blocks
    if !explicit_threads && total_input_bytes > 0 {
        let blocks_needed = total_input_bytes.div_ceil(block_size).max(1);
        if (threads as u64) > blocks_needed {
            threads = blocks_needed as u32;
        }
    }

    // Keep RAM usage within 55% of currently available physical RAM in anti-lag mode
    if !explicit_threads
        && !max_priority
        && let Some(avail_ram) = available_memory_bytes()
    {
        let per_thread = estimated_mem_per_thread(preset, block_size);
        let budget = (avail_ram as f64 * 0.55) as u64;
        let max_safe = (budget / per_thread).max(1) as u32;
        if threads > max_safe {
            threads = max_safe;
            note = Some(format!(
                "auto-cap ke {} thread agar RAM aman (~{} tersedia, level {})",
                threads,
                fmt_size(avail_ram as f64),
                preset
            ));
        }
    }

    (threads.max(1), note)
}

pub struct CompressOptions<'a> {
    pub level: u32,
    pub threads: u32,
    pub explicit_threads: bool,
    pub total_threads: u32,
    pub max_priority: bool,
    pub priority_label: &'a str,
    pub delete_source: bool,
    pub force: bool,
}

pub struct CompressSummary {
    pub output_path: PathBuf,
    pub original_bytes: u64,
    pub compressed_bytes: u64,
    pub elapsed_secs: f64,
    pub skipped_items: usize,
}

/// RAII temporary output file in the destination directory; auto-cleans on error/drop.
struct TempOutput {
    temp_path: PathBuf,
    final_path: PathBuf,
    committed: bool,
}

pub fn ensure_dir_exists(dir: &Path) -> Result<()> {
    if dir.as_os_str().is_empty() || dir.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dir)
        .with_context(|| format!("Gagal membuat folder tujuan '{}'", dir.display()))
}

impl TempOutput {
    fn create(final_path: PathBuf, force: bool) -> Result<(Self, File)> {
        if !force && final_path.exists() {
            anyhow::bail!(
                "File output sudah ada: {} (hapus dulu, pakai -f/--force, atau pakai -o <nama_lain>)",
                final_path.display()
            );
        }

        if let Some(parent) = final_path.parent() {
            ensure_dir_exists(parent)?;
        }

        let parent = final_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let fname = final_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "output".to_string());
        let pid = std::process::id();

        for _ in 0..32 {
            let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".{}.xzpack.{}.{}.tmp", fname, pid, seq));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(file) => {
                    return Ok((
                        Self {
                            temp_path: candidate,
                            final_path,
                            committed: false,
                        },
                        file,
                    ));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "Gagal membuat file sementara untuk {}",
                            final_path.display()
                        )
                    });
                }
            }
        }

        anyhow::bail!(
            "Gagal membuat file sementara unik untuk {}",
            final_path.display()
        )
    }

    fn commit(mut self, force: bool) -> Result<PathBuf> {
        if self.final_path.exists() {
            if !force {
                anyhow::bail!(
                    "File output sudah ada: {} (gunakan -f/--force untuk menimpa)",
                    self.final_path.display()
                );
            }
            clear_readonly_if_needed(&self.final_path);
            fs::remove_file(&self.final_path).with_context(|| {
                format!(
                    "Gagal menghapus file lama sebelum menimpa: {}",
                    self.final_path.display()
                )
            })?;
        }

        fs::rename(&self.temp_path, &self.final_path).with_context(|| {
            format!(
                "Gagal memindahkan file sementara ke {}",
                self.final_path.display()
            )
        })?;
        self.committed = true;
        Ok(self.final_path.clone())
    }
}

impl Drop for TempOutput {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.temp_path);
        }
    }
}

fn clear_readonly_if_needed(path: &Path) {
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
    }
}

struct ProgressWriter<W: Write> {
    inner: W,
    pb: ProgressBar,
}

impl<W: Write> Write for ProgressWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.pb.inc(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct ProgressReader<R: Read> {
    inner: R,
    pb: ProgressBar,
}

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.pb.inc(n as u64);
        Ok(n)
    }
}

fn make_progress_bar(total_bytes: u64, msg: &str) -> ProgressBar {
    let pb = ProgressBar::new(total_bytes);
    pb.set_style(
        ProgressStyle::with_template(
            "{spinner:.cyan} [{elapsed_precise}] [{bar:32.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, ETA {eta}) {msg}",
        )
        .unwrap()
        .progress_chars("=> "),
    );
    pb.set_message(msg.to_string());
    pb.enable_steady_tick(Duration::from_millis(120));
    pb
}

pub fn looks_like_dir_path(path: &Path) -> bool {
    if path.is_dir() {
        return true;
    }
    let s = path.to_string_lossy();
    s.ends_with('/') || s.ends_with('\\')
}

pub fn looks_like_archive_path(path: &Path) -> bool {
    let lower = path
        .file_name()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    lower.ends_with(".tar.xz") || lower.ends_with(".txz") || lower.ends_with(".xz")
}

fn resolve_display_name(input: &Path) -> String {
    if let Some(name) = input.file_name() {
        let s = name.to_string_lossy().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    if let Ok(canon) = fs::canonicalize(input)
        && let Some(name) = canon.file_name()
    {
        let s = name.to_string_lossy().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    "archive".to_string()
}

fn resolve_default_parent(input: &Path) -> PathBuf {
    if input.file_name().is_none()
        && let Ok(canon) = fs::canonicalize(input)
        && let Some(parent) = canon.parent()
    {
        return parent.to_path_buf();
    }
    match input.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

pub fn default_output_path(input: &Path, output_dir: Option<&Path>) -> PathBuf {
    let file_name = resolve_display_name(input);
    let ext = if input.is_dir() { ".tar.xz" } else { ".xz" };
    let parent = match output_dir {
        Some(dir) => dir.to_path_buf(),
        None => resolve_default_parent(input),
    };
    parent.join(format!("{}{}", file_name, ext))
}

pub fn resolve_single_output_path(
    input: &Path,
    output: Option<&Path>,
    output_is_dir: bool,
) -> PathBuf {
    match output {
        Some(p) if output_is_dir || looks_like_dir_path(p) => default_output_path(input, Some(p)),
        Some(p) => p.to_path_buf(),
        None => default_output_path(input, None),
    }
}

/// Canonicalize the nearest existing ancestor of `path` and append remaining components.
fn canonicalize_planned_path(path: &Path) -> Option<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };

    let mut existing = abs.as_path();
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    while !existing.exists() {
        let name = existing.file_name()?;
        tail.push(name);
        existing = existing.parent()?;
    }

    let mut resolved = fs::canonicalize(existing).ok()?;
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    Some(resolved)
}

fn ensure_output_safe_from_input(input: &Path, out_path: &Path) -> Result<()> {
    let Ok(canon_in) = fs::canonicalize(input) else {
        return Ok(());
    };
    let Some(canon_out) = canonicalize_planned_path(out_path) else {
        return Ok(());
    };

    if input.is_dir() {
        if canon_out == canon_in || canon_out.starts_with(&canon_in) {
            anyhow::bail!(
                "Output '{}' berada di dalam folder sumber '{}'! Pilih lokasi output di luar folder sumber.",
                out_path.display(),
                input.display()
            );
        }
    } else if canon_out == canon_in {
        anyhow::bail!(
            "Output '{}' sama dengan file sumber! Pilih nama file output lain.",
            out_path.display()
        );
    }
    Ok(())
}

fn build_mt_encoder<W: Write>(writer: W, level: u32, threads: u32) -> Result<XzEncoder<W>> {
    let preset = level.clamp(0, 9);
    let block_size = block_size_for_level(preset);
    let stream = MtStreamBuilder::new()
        .threads(threads.max(1))
        .preset(preset)
        .block_size(block_size)
        .encoder()
        .context("Gagal menginisialisasi multi-threaded LZMA2 stream")?;
    Ok(XzEncoder::new_stream(writer, stream))
}

enum EntryKind {
    Dir,
    File(u64),
    Symlink(PathBuf),
}

struct ArchiveEntry {
    full_path: PathBuf,
    tar_rel: PathBuf,
    kind: EntryKind,
}

fn tar_entry_stream_bytes(tar_rel: &Path, kind: &EntryKind) -> u64 {
    let path_len = tar_rel.to_string_lossy().len();
    let longname_bytes = if path_len > 100 {
        512 + ((path_len as u64 + 1).div_ceil(512) * 512)
    } else {
        0
    };
    let data_bytes = match kind {
        EntryKind::File(sz) => sz.div_ceil(512) * 512,
        EntryKind::Dir | EntryKind::Symlink(_) => 0,
    };
    512 + longname_bytes + data_bytes
}

fn collect_dir_entries(
    dir: &Path,
    root_rel: &Path,
    entries: &mut Vec<ArchiveEntry>,
    total_data_bytes: &mut u64,
    tar_stream_bytes: &mut u64,
    skipped_items: &mut usize,
) {
    // Always include the root directory itself so empty directories are preserved
    *tar_stream_bytes += tar_entry_stream_bytes(root_rel, &EntryKind::Dir);
    entries.push(ArchiveEntry {
        full_path: dir.to_path_buf(),
        tar_rel: root_rel.to_path_buf(),
        kind: EntryKind::Dir,
    });

    for entry_res in WalkDir::new(dir).follow_links(false) {
        let entry = match entry_res {
            Ok(e) => e,
            Err(e) => {
                eprintln!(
                    "{} Tidak dapat mengakses entri: {}",
                    "[WARN]".yellow().bold(),
                    e
                );
                *skipped_items += 1;
                continue;
            }
        };

        let p = entry.path();
        if p == dir {
            continue;
        }
        let rel = match p.strip_prefix(dir) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let tar_rel = root_rel.join(rel);
        let ft = entry.file_type();

        if ft.is_symlink() {
            match fs::read_link(p) {
                Ok(target) => {
                    let kind = EntryKind::Symlink(target);
                    *tar_stream_bytes += tar_entry_stream_bytes(&tar_rel, &kind);
                    entries.push(ArchiveEntry {
                        full_path: p.to_path_buf(),
                        tar_rel,
                        kind,
                    });
                }
                Err(e) => {
                    eprintln!(
                        "{} Tidak dapat membaca symlink {}: {}",
                        "[WARN]".yellow().bold(),
                        p.display(),
                        e
                    );
                    *skipped_items += 1;
                }
            }
        } else if ft.is_dir() {
            let kind = EntryKind::Dir;
            *tar_stream_bytes += tar_entry_stream_bytes(&tar_rel, &kind);
            entries.push(ArchiveEntry {
                full_path: p.to_path_buf(),
                tar_rel,
                kind,
            });
        } else if ft.is_file() {
            match entry.metadata() {
                Ok(meta) => {
                    let len = meta.len();
                    *total_data_bytes += len;
                    let kind = EntryKind::File(len);
                    *tar_stream_bytes += tar_entry_stream_bytes(&tar_rel, &kind);
                    entries.push(ArchiveEntry {
                        full_path: p.to_path_buf(),
                        tar_rel,
                        kind,
                    });
                }
                Err(e) => {
                    eprintln!(
                        "{} Tidak dapat membaca metadata {}: {}",
                        "[WARN]".yellow().bold(),
                        p.display(),
                        e
                    );
                    *skipped_items += 1;
                }
            }
        } else {
            eprintln!(
                "{} Melewati entri khusus non-file: {}",
                "[WARN]".yellow().bold(),
                p.display()
            );
            *skipped_items += 1;
        }
    }
}

fn write_tar_entries<W: Write>(
    tar_builder: &mut tar::Builder<W>,
    entries: Vec<ArchiveEntry>,
    skipped_items: &mut usize,
) -> Result<()> {
    for item in entries {
        match item.kind {
            EntryKind::Dir => {
                if let Err(e) = tar_builder.append_dir(&item.tar_rel, &item.full_path) {
                    eprintln!(
                        "{} Gagal menambahkan folder {}: {}",
                        "[WARN]".yellow().bold(),
                        item.full_path.display(),
                        e
                    );
                    *skipped_items += 1;
                }
            }
            EntryKind::File(_) => match File::open(&item.full_path) {
                Ok(mut f) => {
                    tar_builder
                        .append_file(&item.tar_rel, &mut f)
                        .with_context(|| {
                            format!(
                                "Gagal menambahkan file ke arsip: {}",
                                item.full_path.display()
                            )
                        })?;
                }
                Err(e) => {
                    eprintln!(
                        "{} Tidak dapat membuka file {}: {}",
                        "[WARN]".yellow().bold(),
                        item.full_path.display(),
                        e
                    );
                    *skipped_items += 1;
                }
            },
            EntryKind::Symlink(target) => {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_size(0);
                header.set_mode(0o777);
                if let Err(e) = tar_builder.append_link(&mut header, &item.tar_rel, &target) {
                    eprintln!(
                        "{} Gagal menambahkan symlink {}: {}",
                        "[WARN]".yellow().bold(),
                        item.full_path.display(),
                        e
                    );
                    *skipped_items += 1;
                }
            }
        }
    }
    Ok(())
}

fn print_single_summary(s: &CompressSummary) {
    let saved = s.original_bytes.saturating_sub(s.compressed_bytes);
    let pct = if s.original_bytes > 0 {
        (saved as f64 / s.original_bytes as f64) * 100.0
    } else {
        0.0
    };
    let speed = if s.elapsed_secs > 0.0 {
        s.original_bytes as f64 / s.elapsed_secs
    } else {
        0.0
    };

    println!("\n{}", "=== HASIL KOMPRESI ===".green().bold());
    println!(
        "  Output     : {}",
        s.output_path.display().to_string().cyan()
    );
    println!("  Asli       : {}", fmt_size(s.original_bytes as f64));
    println!(
        "  Terkompres : {}",
        fmt_size(s.compressed_bytes as f64).bright_cyan().bold()
    );
    if s.compressed_bytes > s.original_bytes && s.original_bytes > 0 {
        let extra = s.compressed_bytes - s.original_bytes;
        println!(
            "  Perubahan  : +{} (membesar karena overhead / data sudah terkompresi)",
            fmt_size(extra as f64).yellow().bold()
        );
    } else {
        println!(
            "  Hemat      : {} ({:.1}%)",
            fmt_size(saved as f64).green().bold(),
            pct
        );
    }
    println!(
        "  Waktu      : {:.1}s ({}/s)",
        s.elapsed_secs,
        fmt_size(speed)
    );
    if s.skipped_items > 0 {
        println!(
            "  {} {} item dilewati karena tidak dapat dibaca.",
            "[WARN]".yellow().bold(),
            s.skipped_items
        );
    }
}

pub fn compress_single(
    input: &Path,
    output: Option<&Path>,
    output_is_dir: bool,
    opts: &CompressOptions<'_>,
) -> Result<CompressSummary> {
    if !input.exists() {
        anyhow::bail!("Path tidak ditemukan: {}", input.display());
    }

    let out_path = resolve_single_output_path(input, output, output_is_dir);
    ensure_output_safe_from_input(input, &out_path)?;

    let start = Instant::now();
    let total_bytes: u64;
    let mut skipped_items: usize = 0;

    if input.is_file() {
        total_bytes = input.metadata()?.len();
        let (eff_threads, ram_note) = tune_threads(
            opts.threads,
            opts.explicit_threads,
            opts.max_priority,
            opts.level,
            total_bytes,
        );

        println!(
            "\n{} {} -> {}\n  Config: level {}, {}/{} threads, priority: {}",
            "Mengompres file:".cyan().bold(),
            input.display(),
            out_path.display(),
            opts.level,
            eff_threads,
            opts.total_threads,
            opts.priority_label.green()
        );
        if let Some(note) = ram_note {
            println!("  {} {}", "[INFO]".cyan(), note);
        }

        let (temp_out, out_file) = TempOutput::create(out_path.clone(), opts.force)?;
        let encoder = build_mt_encoder(
            BufWriter::with_capacity(IO_BUF_SIZE, out_file),
            opts.level,
            eff_threads,
        )?;

        let pb = make_progress_bar(total_bytes, "compressing...");
        let mut reader = BufReader::with_capacity(IO_BUF_SIZE, File::open(input)?);
        let mut pw = ProgressWriter {
            inner: encoder,
            pb: pb.clone(),
        };

        io::copy(&mut reader, &mut pw)?;
        let encoder = pw.inner;
        pb.set_message("finishing LZMA2 stream...");
        let mut bw = encoder.finish()?;
        bw.flush()?;
        drop(bw);
        temp_out.commit(opts.force)?;
        pb.finish_with_message("selesai!");
    } else {
        let mut entries: Vec<ArchiveEntry> = Vec::new();
        let mut data_sum = 0u64;
        let mut tar_stream_sum = 1024u64; // 1024-byte tar EOF trailer
        let root_name = PathBuf::from(resolve_display_name(input));

        collect_dir_entries(
            input,
            &root_name,
            &mut entries,
            &mut data_sum,
            &mut tar_stream_sum,
            &mut skipped_items,
        );
        total_bytes = data_sum;

        let (eff_threads, ram_note) = tune_threads(
            opts.threads,
            opts.explicit_threads,
            opts.max_priority,
            opts.level,
            tar_stream_sum,
        );

        println!(
            "\n{} {} -> {}\n  Config: level {}, {}/{} threads, priority: {}, {} item",
            "Mengompres folder:".cyan().bold(),
            input.display(),
            out_path.display(),
            opts.level,
            eff_threads,
            opts.total_threads,
            opts.priority_label.green(),
            entries.len()
        );
        if let Some(note) = ram_note {
            println!("  {} {}", "[INFO]".cyan(), note);
        }

        let (temp_out, out_file) = TempOutput::create(out_path.clone(), opts.force)?;
        let encoder = build_mt_encoder(
            BufWriter::with_capacity(IO_BUF_SIZE, out_file),
            opts.level,
            eff_threads,
        )?;

        let pb = make_progress_bar(tar_stream_sum, "packing .tar.xz...");
        let pw = ProgressWriter {
            inner: encoder,
            pb: pb.clone(),
        };
        let mut tar_builder = tar::Builder::new(pw);
        write_tar_entries(&mut tar_builder, entries, &mut skipped_items)?;

        let pw = tar_builder.into_inner()?;
        let encoder = pw.inner;
        pb.set_message("finishing LZMA2 stream...");
        let mut bw = encoder.finish()?;
        bw.flush()?;
        drop(bw);
        temp_out.commit(opts.force)?;
        pb.finish_with_message("selesai!");
    }

    let final_size = fs::metadata(&out_path)?.len();
    let summary = CompressSummary {
        output_path: out_path,
        original_bytes: total_bytes,
        compressed_bytes: final_size,
        elapsed_secs: start.elapsed().as_secs_f64(),
        skipped_items,
    };

    print_single_summary(&summary);

    if opts.delete_source {
        if skipped_items > 0 {
            eprintln!(
                "{} Sumber TIDAK dihapus karena ada {} item yang gagal diarsipkan: {}",
                "[--delete-source DIBATALKAN]".red().bold(),
                skipped_items,
                input.display()
            );
        } else if final_size == 0 {
            eprintln!(
                "{} Sumber TIDAK dihapus karena file arsip berukuran 0 byte.",
                "[--delete-source DIBATALKAN]".red().bold()
            );
        } else {
            println!(
                "{} Menghapus sumber: {}",
                "[--delete-source]".yellow().bold(),
                input.display()
            );
            if input.is_dir() {
                fs::remove_dir_all(input)?;
            } else {
                fs::remove_file(input)?;
            }
            println!("  Sumber berhasil dihapus.");
        }
    }

    Ok(summary)
}

/// Bundle multiple folders and/or files into ONE single .tar.xz archive.
pub fn compress_bundle(
    inputs: &[PathBuf],
    output: Option<&Path>,
    opts: &CompressOptions<'_>,
) -> Result<CompressSummary> {
    for inp in inputs {
        if !inp.exists() {
            anyhow::bail!("Path tidak ditemukan: {}", inp.display());
        }
    }

    let out_path = match output {
        Some(p) if looks_like_dir_path(p) => p.join("bundle.tar.xz"),
        Some(p) => p.to_path_buf(),
        None => PathBuf::from("bundle.tar.xz"),
    };

    for inp in inputs {
        ensure_output_safe_from_input(inp, &out_path)?;
    }

    let start = Instant::now();
    let mut entries: Vec<ArchiveEntry> = Vec::new();
    let mut used_roots: HashSet<String> = HashSet::new();
    let mut total_bytes = 0u64;
    let mut tar_stream_sum = 1024u64;
    let mut skipped_items = 0usize;

    for inp in inputs {
        let base_name = resolve_display_name(inp);
        let mut unique_root = base_name.clone();
        let mut idx = 2usize;
        while used_roots.contains(&unique_root.to_ascii_lowercase()) {
            unique_root = format!("{}_{}", base_name, idx);
            idx += 1;
        }
        used_roots.insert(unique_root.to_ascii_lowercase());
        let root_pb = PathBuf::from(&unique_root);

        if inp.is_file() {
            let len = inp.metadata().map(|m| m.len()).unwrap_or(0);
            total_bytes += len;
            let kind = EntryKind::File(len);
            tar_stream_sum += tar_entry_stream_bytes(&root_pb, &kind);
            entries.push(ArchiveEntry {
                full_path: inp.clone(),
                tar_rel: root_pb,
                kind,
            });
        } else {
            collect_dir_entries(
                inp,
                &root_pb,
                &mut entries,
                &mut total_bytes,
                &mut tar_stream_sum,
                &mut skipped_items,
            );
        }
    }

    let (eff_threads, ram_note) = tune_threads(
        opts.threads,
        opts.explicit_threads,
        opts.max_priority,
        opts.level,
        tar_stream_sum,
    );

    println!(
        "\n{} {} target -> {}\n  Config: level {}, {}/{} threads, priority: {}, {} item",
        "Menggabung (Bundle) .tar.xz:".cyan().bold(),
        inputs.len(),
        out_path.display(),
        opts.level,
        eff_threads,
        opts.total_threads,
        opts.priority_label.green(),
        entries.len()
    );
    if let Some(note) = ram_note {
        println!("  {} {}", "[INFO]".cyan(), note);
    }

    let (temp_out, out_file) = TempOutput::create(out_path.clone(), opts.force)?;
    let encoder = build_mt_encoder(
        BufWriter::with_capacity(IO_BUF_SIZE, out_file),
        opts.level,
        eff_threads,
    )?;

    let pb = make_progress_bar(tar_stream_sum, "bundling .tar.xz...");
    let pw = ProgressWriter {
        inner: encoder,
        pb: pb.clone(),
    };
    let mut tar_builder = tar::Builder::new(pw);
    write_tar_entries(&mut tar_builder, entries, &mut skipped_items)?;

    let pw = tar_builder.into_inner()?;
    let encoder = pw.inner;
    pb.set_message("finishing LZMA2 stream...");
    let mut bw = encoder.finish()?;
    bw.flush()?;
    drop(bw);
    temp_out.commit(opts.force)?;
    pb.finish_with_message("selesai!");

    let final_size = fs::metadata(&out_path)?.len();
    let summary = CompressSummary {
        output_path: out_path,
        original_bytes: total_bytes,
        compressed_bytes: final_size,
        elapsed_secs: start.elapsed().as_secs_f64(),
        skipped_items,
    };

    print_single_summary(&summary);

    if opts.delete_source {
        if skipped_items > 0 {
            eprintln!(
                "{} Sumber TIDAK dihapus karena ada {} item yang gagal diarsipkan.",
                "[--delete-source DIBATALKAN]".red().bold(),
                skipped_items
            );
        } else if final_size == 0 {
            eprintln!(
                "{} Sumber TIDAK dihapus karena file arsip berukuran 0 byte.",
                "[--delete-source DIBATALKAN]".red().bold()
            );
        } else {
            for inp in inputs {
                println!(
                    "{} Menghapus sumber: {}",
                    "[--delete-source]".yellow().bold(),
                    inp.display()
                );
                if inp.is_dir() {
                    fs::remove_dir_all(inp)?;
                } else {
                    fs::remove_file(inp)?;
                }
            }
            println!("  Semua sumber berhasil dihapus.");
        }
    }

    Ok(summary)
}

pub(crate) fn safe_join(dest: &Path, entry_path: &Path) -> Option<PathBuf> {
    let mut clean = PathBuf::new();
    for comp in entry_path.components() {
        match comp {
            Component::Normal(c) => clean.push(c),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if clean.as_os_str().is_empty() {
        return None;
    }
    Some(dest.join(clean))
}

/// Ensure a symlink or hardlink target cannot escape `dest`.
pub(crate) fn is_safe_link_target(
    dest: &Path,
    entry_rel_path: &Path,
    target: &Path,
    is_hardlink: bool,
) -> bool {
    let mut stack: Vec<std::ffi::OsString> = Vec::new();
    if !is_hardlink {
        if let Some(parent) = entry_rel_path.parent() {
            for comp in parent.components() {
                match comp {
                    Component::Normal(c) => stack.push(c.to_os_string()),
                    Component::CurDir => {}
                    _ => return false,
                }
            }
        }
    } else {
        let _ = dest;
    }

    for comp in target.components() {
        match comp {
            Component::Normal(c) => stack.push(c.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

pub fn extract(archive: &Path, dest: Option<&Path>, dest_is_dir: bool, force: bool) -> Result<()> {
    if !archive.is_file() {
        anyhow::bail!("File arsip tidak ditemukan: {}", archive.display());
    }

    let name = archive
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let lower = name.to_ascii_lowercase();
    let total_bytes = archive.metadata()?.len();
    let start = Instant::now();

    let is_tar_xz = lower.ends_with(".tar.xz") || lower.ends_with(".txz");

    if is_tar_xz {
        let target_dir = dest
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| archive.parent().unwrap_or_else(|| Path::new(".")).to_path_buf());
        if target_dir.exists() && target_dir.is_file() {
            anyhow::bail!(
                "Tujuan ekstraksi '{}' adalah file, bukan folder.",
                target_dir.display()
            );
        }
        ensure_dir_exists(&target_dir)?;
        let canon_target = fs::canonicalize(&target_dir)?;

        println!(
            "{} {} -> {}",
            "Mengekstrak .tar.xz:".cyan().bold(),
            archive.display(),
            target_dir.display()
        );

        let pb = make_progress_bar(total_bytes, "extracting...");
        let pr = ProgressReader {
            inner: File::open(archive)?,
            pb: pb.clone(),
        };
        let decoder = XzDecoder::new_multi_decoder(BufReader::with_capacity(IO_BUF_SIZE, pr));
        let mut tar_arc = tar::Archive::new(decoder);

        let mut count = 0usize;
        let mut warned = 0usize;
        let mut extracted_files: HashSet<PathBuf> = HashSet::new();

        for entry_res in tar_arc.entries()? {
            let mut entry = entry_res?;
            let path = entry.path()?.into_owned();
            let Some(out_path) = safe_join(&target_dir, &path) else {
                eprintln!(
                    "{} Melewati path tidak aman dalam arsip: {}",
                    "[WARN]".yellow().bold(),
                    path.display()
                );
                warned += 1;
                continue;
            };

            let entry_type = entry.header().entry_type();

            if entry_type.is_symlink() || entry_type.is_hard_link() {
                let is_hard = entry_type.is_hard_link();
                let link_target = entry.link_name()?.map(|p| p.into_owned());
                match link_target {
                    Some(ref target) if is_safe_link_target(&target_dir, &path, target, is_hard) => {
                        if let Some(parent) = out_path.parent() {
                            ensure_dir_exists(parent)?;
                            if let Ok(canon_parent) = fs::canonicalize(parent)
                                && !canon_parent.starts_with(&canon_target)
                            {
                                eprintln!(
                                    "{} Melewati link di luar direktori tujuan: {}",
                                    "[WARN]".yellow().bold(),
                                    path.display()
                                );
                                warned += 1;
                                continue;
                            }
                        }
                        if out_path.exists() && force {
                            clear_readonly_if_needed(&out_path);
                            let _ = fs::remove_file(&out_path);
                        }
                        if let Err(e) = entry.unpack(&out_path) {
                            eprintln!(
                                "{} Gagal membuat link {} (-> {}): {}",
                                "[WARN]".yellow().bold(),
                                path.display(),
                                target.display(),
                                e
                            );
                            warned += 1;
                        } else {
                            count += 1;
                        }
                    }
                    _ => {
                        eprintln!(
                            "{} Melewati link berbahaya dalam arsip: {}",
                            "[WARN]".yellow().bold(),
                            path.display()
                        );
                        warned += 1;
                    }
                }
                continue;
            }

            if let Some(parent) = out_path.parent() {
                ensure_dir_exists(parent)?;
                let canon_parent = fs::canonicalize(parent)?;
                if !canon_parent.starts_with(&canon_target) {
                    eprintln!(
                        "{} Melewati entri yang keluar dari direktori tujuan: {}",
                        "[WARN]".yellow().bold(),
                        path.display()
                    );
                    warned += 1;
                    continue;
                }
            }

            if entry_type.is_dir() {
                ensure_dir_exists(&out_path)?;
            } else {
                if out_path.exists() && !out_path.is_dir() && !extracted_files.contains(&out_path) {
                    if !force {
                        anyhow::bail!(
                            "File sudah ada: {} (gunakan -f / --force untuk menimpa)",
                            out_path.display()
                        );
                    }
                    clear_readonly_if_needed(&out_path);
                    let _ = fs::remove_file(&out_path);
                }
                entry.unpack(&out_path)?;
                extracted_files.insert(out_path);
                count += 1;
            }
        }

        // Drain the rest of the XZ stream to verify the trailer/CRC checksum!
        let mut decoder = tar_arc.into_inner();
        io::copy(&mut decoder, &mut io::sink())
            .context("Verifikasi integritas akhir stream XZ gagal (arsip mungkin korup)")?;

        pb.finish_with_message("selesai!");
        println!(
            "{} {} item diekstrak dalam {:.1}s -> {}",
            "SELESAI:".green().bold(),
            count,
            start.elapsed().as_secs_f64(),
            target_dir.display()
        );
        if warned > 0 {
            println!(
                "  {} {} item dilewati/bermasalah saat ekstraksi.",
                "[WARN]".yellow().bold(),
                warned
            );
        }
    } else if lower.ends_with(".xz") {
        let stripped = &name[..name.len().saturating_sub(3)];
        let safe_name = if stripped.is_empty() {
            "extracted"
        } else {
            stripped
        };
        let out_file_path = match dest {
            Some(d) if dest_is_dir || looks_like_dir_path(d) => d.join(safe_name),
            Some(d) => d.to_path_buf(),
            None => archive
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .join(safe_name),
        };

        println!(
            "{} {} -> {}",
            "Mengekstrak .xz:".cyan().bold(),
            archive.display(),
            out_file_path.display()
        );

        let (temp_out, out_file) = TempOutput::create(out_file_path.clone(), force)?;
        let pb = make_progress_bar(total_bytes, "decompressing...");
        let pr = ProgressReader {
            inner: File::open(archive)?,
            pb: pb.clone(),
        };
        let mut decoder = XzDecoder::new_multi_decoder(BufReader::with_capacity(IO_BUF_SIZE, pr));
        let mut out = BufWriter::with_capacity(IO_BUF_SIZE, out_file);
        let written = io::copy(&mut decoder, &mut out)
            .context("Gagal mendekompresi stream XZ (arsip mungkin korup)")?;
        out.flush()?;
        drop(out);
        temp_out.commit(force)?;

        pb.finish_with_message("selesai!");
        println!(
            "{} {} diekstrak dalam {:.1}s -> {}",
            "SELESAI:".green().bold(),
            fmt_size(written as f64),
            start.elapsed().as_secs_f64(),
            out_file_path.display()
        );
    } else {
        anyhow::bail!("Format tidak dikenali (hanya mendukung .tar.xz, .txz, atau .xz)");
    }

    Ok(())
}

/// Verify integrity of a .tar.xz, .txz, or .xz archive without writing files to disk.
pub fn verify(archive: &Path) -> Result<()> {
    if !archive.is_file() {
        anyhow::bail!("File arsip tidak ditemukan: {}", archive.display());
    }

    let name = archive
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let lower = name.to_ascii_lowercase();
    let total_bytes = archive.metadata()?.len();
    let start = Instant::now();

    let is_tar_xz = lower.ends_with(".tar.xz") || lower.ends_with(".txz");
    if !is_tar_xz && !lower.ends_with(".xz") {
        anyhow::bail!("Format tidak dikenali (hanya mendukung .tar.xz, .txz, atau .xz)");
    }

    println!(
        "{} {}",
        "Memverifikasi integritas:".cyan().bold(),
        archive.display()
    );

    let pb = make_progress_bar(total_bytes, "verifying...");
    let pr = ProgressReader {
        inner: File::open(archive)?,
        pb: pb.clone(),
    };
    let decoder = XzDecoder::new_multi_decoder(BufReader::with_capacity(IO_BUF_SIZE, pr));

    if is_tar_xz {
        let mut tar_arc = tar::Archive::new(decoder);
        let mut entries = 0usize;
        let mut unpacked_bytes = 0u64;
        for entry_res in tar_arc.entries()? {
            let mut entry = entry_res.context("Header tar rusak")?;
            let n = io::copy(&mut entry, &mut io::sink())
                .context("Data tar/XZ rusak saat membaca entri")?;
            unpacked_bytes += n;
            entries += 1;
        }
        let mut decoder = tar_arc.into_inner();
        io::copy(&mut decoder, &mut io::sink())
            .context("Checksum akhir stream XZ gagal (arsip korup)")?;

        pb.finish_with_message("valid!");
        println!(
            "{} {} valid ({} entri, {} data) dalam {:.1}s",
            "[OK]".green().bold(),
            archive.display(),
            entries,
            fmt_size(unpacked_bytes as f64),
            start.elapsed().as_secs_f64()
        );
    } else {
        let mut decoder = decoder;
        let unpacked_bytes = io::copy(&mut decoder, &mut io::sink())
            .context("Verifikasi stream XZ gagal (arsip korup)")?;

        pb.finish_with_message("valid!");
        println!(
            "{} {} valid ({} data) dalam {:.1}s",
            "[OK]".green().bold(),
            archive.display(),
            fmt_size(unpacked_bytes as f64),
            start.elapsed().as_secs_f64()
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_join_blocks_traversal_and_absolute_paths() {
        let dest = Path::new("C:\\out");
        assert_eq!(
            safe_join(dest, Path::new("foo/bar.txt")),
            Some(dest.join("foo").join("bar.txt"))
        );
        assert_eq!(
            safe_join(dest, Path::new("./foo/./bar.txt")),
            Some(dest.join("foo").join("bar.txt"))
        );
        assert!(safe_join(dest, Path::new("../evil.txt")).is_none());
        assert!(safe_join(dest, Path::new("foo/../../evil.txt")).is_none());
        assert!(safe_join(dest, Path::new("/etc/passwd")).is_none());
        assert!(safe_join(dest, Path::new(".")).is_none());
    }

    #[test]
    fn link_target_validation_blocks_escape() {
        let dest = Path::new("C:\\out");
        assert!(is_safe_link_target(
            dest,
            Path::new("a/b/link"),
            Path::new("../file.txt"),
            false
        ));
        assert!(!is_safe_link_target(
            dest,
            Path::new("a/link"),
            Path::new("../../outside.txt"),
            false
        ));
        assert!(!is_safe_link_target(
            dest,
            Path::new("a/link"),
            Path::new("/etc/passwd"),
            false
        ));
        assert!(is_safe_link_target(
            dest,
            Path::new("a/hard"),
            Path::new("b/target.txt"),
            true
        ));
        assert!(!is_safe_link_target(
            dest,
            Path::new("a/hard"),
            Path::new("../outside.txt"),
            true
        ));
    }

    #[test]
    fn temp_output_cleans_up_on_drop_without_commit() {
        let dir = std::env::temp_dir().join(format!("xzpack_tmp_guard_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let final_path = dir.join("result.xz");

        let temp_path = {
            let (guard, mut f) = TempOutput::create(final_path.clone(), false).unwrap();
            f.write_all(b"partial").unwrap();
            let tp = guard.temp_path.clone();
            assert!(tp.exists());
            tp
        };

        assert!(!temp_path.exists());
        assert!(!final_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn looks_like_dir_and_archive_detection() {
        assert!(looks_like_dir_path(Path::new("out/sub/")));
        assert!(looks_like_dir_path(Path::new("out\\sub\\")));
        assert!(looks_like_archive_path(Path::new("backup.tar.xz")));
        assert!(looks_like_archive_path(Path::new("BACKUP.TXZ")));
        assert!(looks_like_archive_path(Path::new("file.xz")));
        assert!(!looks_like_archive_path(Path::new("Archives")));
    }

    #[test]
    fn ensure_dir_exists_handles_dot_and_existing_root() {
        ensure_dir_exists(Path::new("")).unwrap();
        ensure_dir_exists(Path::new(".")).unwrap();
        #[cfg(windows)]
        {
            if Path::new("C:\\").is_dir() {
                ensure_dir_exists(Path::new("C:\\")).unwrap();
            }
        }
    }
}
