mod archiver;
mod estimator;

use anyhow::Result;
use archiver::CompressOptions;
use clap::{Parser, Subcommand};
use colored::*;
use estimator::fmt_size;
use std::collections::HashSet;
use std::io::{self, Write};
use std::path::PathBuf;

const MAIN_AFTER_HELP: &str = "\
CONTOH PENGGUNAAN:
  1. Estimasi (otomatis akurat & 1 ringkasan gabungan jika banyak folder):
     xzpack est \"D:\\Folder1\"
     xzpack est \"Folder1\" \"Folder2\" \"Folder3\"
     xzpack est \"Folder1\" \"Folder2\" --detail          # tampilkan box detail per folder
     xzpack est \"D:\\Project\" -l 9                     # estimasi sesuai level 9 (sampling auto)
     xzpack est \"D:\\Project\" -s 64                    # override manual budget sampling 64 MB

  2. Kompres 1 File / Folder:
     xzpack c \"D:\\Project\"                           # -> D:\\Project.tar.xz (level 6, anti-lag)
     xzpack c \"D:\\Project\" -l 9 -y -o \"D:\\Out.tar.xz\"
     xzpack c \"D:\\data.sql\" -f                       # -f/--force: timpa jika output sudah ada

  3. Kompres Banyak Folder (Mode Batch — 1 arsip per folder):
     xzpack c \"Folder1\" \"Folder2\" \"Folder3\"
     xzpack c \"Folder1\" \"Folder2\" -o \"D:\\Archives\" --skip-unworthy -y

  4. Kompres Banyak Folder (Mode Bundle — gabung jadi 1 file .tar.xz):
     xzpack c \"Folder1\" \"Folder2\" -b -o \"D:\\Archives\\Gabungan.tar.xz\"

  5. Ekstrak & Verifikasi Integritas:
     xzpack x \"Arsip.tar.xz\"                          # ekstrak ke folder yang sama
     xzpack x \"A.tar.xz\" \"B.tar.xz\" -o \"D:\\Tujuan\" -f
     xzpack verify \"Arsip.tar.xz\"                     # cek integritas CRC tanpa ekstrak (alias: t)

OPSI PENTING (COMPRESS):
  -l, --level <0-9>   0 = tercepat | 6 = seimbang (default) | 9 = paling kecil
  -t, --threads <N>   Override jumlah thread (default: auto N-2 & RAM-safe)
  -b, --bundle        Gabungkan banyak target ke 1 file .tar.xz tunggal
  -o, --output <PATH> File output (single/bundle) atau folder tujuan (batch)
  -f, --force         Timpa file tujuan jika sudah ada
  -y, --yes           Lewati prompt konfirmasi
      --skip-unworthy Lewati otomatis target dengan estimasi hemat < 15%
      --no-estimate   Langsung kompres tanpa tahap estimasi
      --max-priority  Pakai prioritas Normal & 100% semua core CPU
      --delete-source Hapus sumber otomatis setelah arsip sukses 100%

Jalankan 'xzpack <command> --help' untuk detail lengkap tiap perintah.";

const ESTIMATE_AFTER_HELP: &str = "\
CONTOH:
  xzpack est \"D:\\Project\"                              # sampling auto (100% <=16MB, hingga 64MB)
  xzpack est \"Folder1\" \"Folder2\" \"Folder3\"            # paralel & otomatis jadi 1 info gabungan
  xzpack est \"Folder1\" \"Folder2\" --detail             # tampilkan detail tiap folder
  xzpack est \"D:\\BigData\" -l 9                       # estimasi akurat langsung di level 9
  xzpack est \"D:\\BigData\" -s 64                      # override manual sampling 64 MB";

const COMPRESS_AFTER_HELP: &str = "\
CONTOH:
  xzpack c \"D:\\Project\"                              # buat D:\\Project.tar.xz
  xzpack c \"D:\\Project\" -l 9 -y -o \"D:\\Out.tar.xz\"   # level 9, tanpa konfirmasi
  xzpack c \"F1\" \"F2\" -o \"D:\\Archives\" --skip-unworthy -y
  xzpack c \"F1\" \"F2\" --bundle -o \"D:\\Gabungan.tar.xz\"
  xzpack c \"D:\\Big\" --no-estimate -t 12 --delete-source";

const EXTRACT_AFTER_HELP: &str = "\
CONTOH:
  xzpack x \"Backup.tar.xz\"                            # ekstrak di folder yang sama
  xzpack x \"Backup.tar.xz\" -o \"D:\\Tujuan\"             # ekstrak ke folder tertentu
  xzpack x \"A.tar.xz\" \"B.txt.xz\" -o \"D:\\Tujuan\" -f   # multi-arsip + timpa jika ada";

const VERIFY_AFTER_HELP: &str = "\
CONTOH:
  xzpack verify \"Backup.tar.xz\"
  xzpack t \"A.tar.xz\" \"B.tar.xz\" \"file.sql.xz\"";

#[derive(Parser)]
#[command(
    name = "xzpack",
    version,
    about = "CLI Rust anti-lag & multi-folder untuk estimasi, kompresi (.xz / .tar.xz), ekstraksi, dan verifikasi arsip XZ",
    after_help = MAIN_AFTER_HELP
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Estimasi rasio kompresi .xz secara nyata sebelum mengompres (otomatis 1 ringkasan jika banyak folder)
    #[command(visible_alias = "est", after_help = ESTIMATE_AFTER_HELP)]
    Estimate {
        /// Satu atau lebih folder/file target
        #[arg(required = true)]
        paths: Vec<PathBuf>,

        /// Budget sampling manual dalam MB per target (default: auto 100% <=16MB hingga 64MB)
        #[arg(short, long, value_parser = clap::value_parser!(u32).range(1..=1024))]
        sample_mb: Option<u32>,

        /// Level estimasi 0-9 (default: 6; langsung diukur sesuai level target)
        #[arg(short, long, default_value_t = 6, value_parser = clap::value_parser!(u32).range(0..=9))]
        level: u32,

        /// Tampilkan laporan detail terpisah untuk setiap folder/file (default: 1 info gabungan)
        #[arg(short, long)]
        detail: bool,
    },

    /// Estimasi lalu kompres satu atau banyak folder/file (.tar.xz / .xz) secara multi-thread & anti-lag
    #[command(visible_alias = "c", after_help = COMPRESS_AFTER_HELP)]
    Compress {
        /// Satu atau lebih file/folder yang mau dikompres
        #[arg(required = true)]
        paths: Vec<PathBuf>,

        /// Lokasi output: file (.tar.xz/.xz) untuk 1 target atau --bundle, atau folder tujuan untuk batch banyak target
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Gabungkan semua folder/file ke dalam SATU file .tar.xz tunggal
        #[arg(short, long)]
        bundle: bool,

        /// Level kompresi XZ 0-9 (default: 6; 9 = paling kecil)
        #[arg(short, long, default_value_t = 6, value_parser = clap::value_parser!(u32).range(0..=9))]
        level: u32,

        /// Jumlah thread CPU (default: auto N-2 & RAM-safe agar maksimal tanpa bikin Windows lag)
        #[arg(short, long, value_parser = clap::value_parser!(u32).range(1..=256))]
        threads: Option<u32>,

        /// Paksa prioritas Normal & pakai 100% semua core (bisa terasa agak berat saat multitasking)
        #[arg(long)]
        max_priority: bool,

        /// Otomatis lewati folder/file yang estimasi hematnya < 15%
        #[arg(long, conflicts_with = "no_estimate")]
        skip_unworthy: bool,

        /// Lewati konfirmasi dan langsung kompres
        #[arg(short, long)]
        yes: bool,

        /// Lewati tahap estimasi sebelum kompresi
        #[arg(long)]
        no_estimate: bool,

        /// Hapus file/folder sumber otomatis SETELAH kompresi berhasil 100%
        #[arg(long)]
        delete_source: bool,

        /// Timpa file output jika sudah ada
        #[arg(short, long)]
        force: bool,
    },

    /// Ekstrak satu atau lebih file .tar.xz, .txz, atau .xz
    #[command(visible_alias = "x", after_help = EXTRACT_AFTER_HELP)]
    Extract {
        /// Satu atau lebih file arsip .tar.xz / .xz
        #[arg(required = true)]
        archives: Vec<PathBuf>,

        /// Folder/file tujuan (opsional, default: di folder yang sama)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Timpa file tujuan jika sudah ada
        #[arg(short, long)]
        force: bool,
    },

    /// Verifikasi integritas satu atau lebih file .tar.xz, .txz, atau .xz tanpa mengekstrak
    #[command(visible_aliases = ["t", "test"], after_help = VERIFY_AFTER_HELP)]
    Verify {
        /// Satu atau lebih file arsip .tar.xz / .txz / .xz
        #[arg(required = true)]
        archives: Vec<PathBuf>,
    },
}

fn ask_confirm(prompt: &str, default_yes: bool) -> bool {
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    print!("{} {} ", prompt.bold(), hint.yellow());
    let _ = io::stdout().flush();
    let mut input = String::new();
    if io::stdin().read_line(&mut input).is_err() {
        return false;
    }
    let ans = input.trim().to_ascii_lowercase();
    if ans.is_empty() {
        default_yes
    } else {
        ans == "y" || ans == "yes" || ans == "ya"
    }
}

fn normalize_collision_key(path: &std::path::Path) -> String {
    let s = path.to_string_lossy();
    #[cfg(windows)]
    {
        s.replace('/', "\\").to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

fn main() -> Result<()> {
    #[cfg(windows)]
    let _ = colored::control::set_virtual_terminal(true);

    let cli = Cli::parse();

    match cli.command {
        Commands::Estimate {
            paths,
            sample_mb,
            level,
            detail,
        } => {
            let _ = archiver::apply_anti_lag_priority(false);
            let (reports, err_count) =
                estimator::estimate_many(&paths, sample_mb.map(|v| v as usize), level, false)?;
            let empty_skipped = HashSet::new();

            if reports.len() == 1 {
                estimator::print_report(&reports[0]);
            } else if detail {
                for r in &reports {
                    estimator::print_report(r);
                }
                if !reports.is_empty() {
                    println!();
                    estimator::print_combined_report(&reports, &empty_skipped, None);
                }
            } else if !reports.is_empty() {
                estimator::print_combined_report(&reports, &empty_skipped, None);
                println!(
                    "{}",
                    "Tip: tambah --detail (-d) untuk melihat laporan lengkap tiap folder."
                        .dimmed()
                );
            }

            if err_count > 0 {
                anyhow::bail!("{} target gagal diestimasi.", err_count);
            }
        }

        Commands::Compress {
            paths,
            output,
            bundle,
            level,
            threads,
            max_priority,
            skip_unworthy,
            yes,
            no_estimate,
            delete_source,
            force,
        } => {
            let multi_input = paths.len() > 1;
            let output_is_dir = (multi_input && !bundle)
                || output
                    .as_deref()
                    .is_some_and(archiver::looks_like_dir_path);

            // Validate output early before spending time on estimation
            if multi_input
                && !bundle
                && let Some(out_dir) = &output
            {
                if out_dir.exists() && out_dir.is_file() {
                    anyhow::bail!(
                        "Untuk banyak target tanpa --bundle, -o harus berupa folder tujuan (atau tambah --bundle untuk gabung jadi 1 arsip)."
                    );
                }
                if !out_dir.exists() && archiver::looks_like_archive_path(out_dir) {
                    anyhow::bail!(
                        "Output '{}' terlihat seperti nama file arsip. Tambah --bundle untuk menggabungkan banyak target jadi 1 file, atau berikan path folder tujuan.",
                        out_dir.display()
                    );
                }
            }

            let priority_label = archiver::apply_anti_lag_priority(max_priority);
            let (rec_threads, total_threads) = archiver::recommended_threads(max_priority);
            let explicit_threads = threads.is_some();
            let num_threads = threads.unwrap_or(rec_threads).max(1);

            let opts = CompressOptions {
                level,
                threads: num_threads,
                explicit_threads,
                total_threads,
                max_priority,
                priority_label,
                delete_source,
                force,
            };

            let mut selected_paths: Vec<PathBuf> = Vec::new();

            if !no_estimate {
                let (reports, _) = estimator::estimate_many(&paths, None, level, true)?;

                let mut grand_orig = 0u64;
                let mut grand_est = 0.0f64;
                let mut unworthy_count = 0usize;
                let mut skipped_indices: HashSet<usize> = HashSet::new();

                for (idx, report) in reports.iter().enumerate() {
                    if skip_unworthy && report.est_savings_pct < 15.0 {
                        skipped_indices.insert(idx);
                        continue;
                    }
                    if report.est_savings_pct < 15.0 {
                        unworthy_count += 1;
                    }
                    grand_orig += report.total_size;
                    grand_est += report.est_xz_size;
                    selected_paths.push(report.target.clone());
                }

                if reports.len() == 1 {
                    estimator::print_report(&reports[0]);
                    if skipped_indices.contains(&0) {
                        println!(
                            "{} Melewati {} (hemat hanya {:.1}% < 15%)",
                            "[SKIP]".yellow().bold(),
                            reports[0].target.display(),
                            reports[0].est_savings_pct
                        );
                    }
                } else {
                    let mode = if bundle {
                        "1 file .tar.xz gabungan / --bundle"
                    } else {
                        "batch / 1 arsip per target"
                    };
                    estimator::print_combined_report(&reports, &skipped_indices, Some(mode));
                }

                if selected_paths.is_empty() {
                    println!(
                        "{}",
                        "Tidak ada target yang dipilih untuk dikompres.".yellow()
                    );
                    return Ok(());
                }

                if !yes {
                    let overall_pct = if grand_orig > 0 {
                        ((grand_orig as f64 - grand_est).max(0.0) / grand_orig as f64) * 100.0
                    } else {
                        0.0
                    };
                    let proceed = if unworthy_count > 0 && overall_pct < 15.0 {
                        ask_confirm(
                            "Peringatan: estimasi hemat < 15%. Tetap lanjut kompres ke .xz?",
                            false,
                        )
                    } else {
                        ask_confirm("Lanjut kompres sekarang?", true)
                    };
                    if !proceed {
                        println!("{}", "Kompresi dibatalkan.".yellow());
                        return Ok(());
                    }
                }
            } else {
                selected_paths = paths;
            }

            if bundle {
                archiver::compress_bundle(&selected_paths, output.as_deref(), &opts)?;
            } else if selected_paths.len() == 1 {
                if output_is_dir && let Some(out_dir) = &output {
                    archiver::ensure_dir_exists(out_dir)?;
                }
                archiver::compress_single(
                    &selected_paths[0],
                    output.as_deref(),
                    output_is_dir,
                    &opts,
                )?;
            } else {
                // Batch mode: check output collisions upfront before compressing
                if let Some(out_dir) = &output {
                    archiver::ensure_dir_exists(out_dir)?;
                }
                let mut seen_outputs: HashSet<String> = HashSet::new();
                for p in &selected_paths {
                    let planned =
                        archiver::resolve_single_output_path(p, output.as_deref(), output_is_dir);
                    let key = normalize_collision_key(&planned);
                    if !seen_outputs.insert(key) {
                        anyhow::bail!(
                            "Konflik nama file output di batch mode: '{}' dipakai oleh lebih dari satu target (pakai --bundle atau pisahkan folder output).",
                            planned.display()
                        );
                    }
                }

                let mut total_orig = 0u64;
                let mut total_comp = 0u64;
                let mut total_secs = 0.0f64;
                let mut done = 0usize;
                let mut failed = 0usize;

                for (i, p) in selected_paths.iter().enumerate() {
                    println!(
                        "\n{}",
                        format!(
                            "[{}/{}] Memproses: {}",
                            i + 1,
                            selected_paths.len(),
                            p.display()
                        )
                        .bright_magenta()
                        .bold()
                    );
                    match archiver::compress_single(p, output.as_deref(), output_is_dir, &opts) {
                        Ok(sum) => {
                            total_orig += sum.original_bytes;
                            total_comp += sum.compressed_bytes;
                            total_secs += sum.elapsed_secs;
                            done += 1;
                        }
                        Err(e) => {
                            failed += 1;
                            eprintln!("{} {}: {}", "[ERROR]".red().bold(), p.display(), e);
                        }
                    }
                }

                let total_saved = total_orig.saturating_sub(total_comp);
                let total_pct = if total_orig > 0 {
                    (total_saved as f64 / total_orig as f64) * 100.0
                } else {
                    0.0
                };
                println!("\n{}", "========================================".green());
                println!(
                    "{} {} berhasil, {} gagal dalam {:.1}s",
                    "BATCH SELESAI:".green().bold(),
                    done,
                    failed,
                    total_secs
                );
                if done > 0 {
                    println!(
                        "  Total Asli: {} -> Terkompres: {} | Hemat: {} ({:.1}%)",
                        fmt_size(total_orig as f64),
                        fmt_size(total_comp as f64).bright_cyan().bold(),
                        fmt_size(total_saved as f64).green().bold(),
                        total_pct
                    );
                }
                println!("{}", "========================================".green());

                if failed > 0 {
                    anyhow::bail!("{} target gagal dikompres dalam batch.", failed);
                }
            }
        }

        Commands::Extract {
            archives,
            output,
            force,
        } => {
            let _ = archiver::apply_anti_lag_priority(false);
            let multi_archive = archives.len() > 1;
            let dest_is_dir =
                multi_archive || output.as_deref().is_some_and(archiver::looks_like_dir_path);

            if multi_archive && let Some(out_dir) = &output {
                if out_dir.exists() && out_dir.is_file() {
                    anyhow::bail!(
                        "Untuk mengekstrak banyak arsip sekaligus, -o harus berupa folder tujuan."
                    );
                }
                archiver::ensure_dir_exists(out_dir)?;
            }

            let mut failed = 0usize;
            for arc in &archives {
                if let Err(e) = archiver::extract(arc, output.as_deref(), dest_is_dir, force) {
                    failed += 1;
                    eprintln!("{} {}: {}", "[ERROR]".red().bold(), arc.display(), e);
                }
            }
            if failed > 0 {
                anyhow::bail!("{} arsip gagal diekstrak.", failed);
            }
        }

        Commands::Verify { archives } => {
            let _ = archiver::apply_anti_lag_priority(false);
            let mut failed = 0usize;
            for arc in &archives {
                if let Err(e) = archiver::verify(arc) {
                    failed += 1;
                    eprintln!("{} {}: {}", "[GAGAL]".red().bold(), arc.display(), e);
                }
            }
            if failed > 0 {
                anyhow::bail!("{} arsip gagal verifikasi integritas.", failed);
            }
        }
    }

    Ok(())
}
