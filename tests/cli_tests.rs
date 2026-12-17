use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(name: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "xzpack_it_{}_{}_{}",
            name,
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn xzpack_cmd() -> Command {
    Command::new(env!("CARGO_BIN_EXE_xzpack"))
}

fn pseudo_random_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        out.push((state >> 56) as u8);
    }
    out
}

#[test]
fn single_file_compress_verify_extract_and_overwrite_guard() {
    let ws = TempWorkspace::new("single_file");
    let src = ws.path("hello.txt");
    let payload = "Hello xzpack integration test!\n".repeat(4000);
    fs::write(&src, &payload).unwrap();

    let archive = ws.path("hello.txt.xz");
    let out = xzpack_cmd()
        .args(["c", "--no-estimate", "-l", "1", "-o"])
        .arg(&archive)
        .arg(&src)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "compress failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(archive.is_file());

    // Verify archive
    let out = xzpack_cmd().args(["verify"]).arg(&archive).output().unwrap();
    assert!(
        out.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Extract to nested non-existent directory
    let extracted = ws.path("nested/dir/hello_restored.txt");
    let out = xzpack_cmd()
        .args(["x", "-o"])
        .arg(&extracted)
        .arg(&archive)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "extract failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(&extracted).unwrap(), payload);

    // Extracting again without --force must fail
    let out = xzpack_cmd()
        .args(["x", "-o"])
        .arg(&extracted)
        .arg(&archive)
        .output()
        .unwrap();
    assert!(!out.status.success(), "expected overwrite refusal without -f");

    // Extracting again WITH --force must succeed
    let out = xzpack_cmd()
        .args(["x", "-f", "-o"])
        .arg(&extracted)
        .arg(&archive)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "extract -f failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn folder_with_empty_subdir_roundtrip_and_empty_folder() {
    let ws = TempWorkspace::new("folder_roundtrip");
    let folder = ws.path("my_project");
    fs::create_dir_all(folder.join("src")).unwrap();
    fs::create_dir_all(folder.join("empty_sub")).unwrap();
    fs::write(folder.join("src/main.rs"), "fn main() { println!(\"hi\"); }\n".repeat(200)).unwrap();

    let archive = ws.path("my_project.tar.xz");
    let out = xzpack_cmd()
        .args(["c", "--no-estimate", "-l", "1", "-o"])
        .arg(&archive)
        .arg(&folder)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let verify_out = xzpack_cmd().args(["t"]).arg(&archive).output().unwrap();
    assert!(verify_out.status.success());

    let extract_dir = ws.path("extracted");
    let ext_out = xzpack_cmd()
        .args(["x", "-o"])
        .arg(&extract_dir)
        .arg(&archive)
        .output()
        .unwrap();
    assert!(ext_out.status.success(), "{}", String::from_utf8_lossy(&ext_out.stderr));
    assert!(extract_dir.join("my_project/src/main.rs").is_file());
    assert!(extract_dir.join("my_project/empty_sub").is_dir());

    // Empty root folder should also roundtrip cleanly
    let empty_root = ws.path("empty_only");
    fs::create_dir_all(&empty_root).unwrap();
    let empty_arc = ws.path("empty_only.tar.xz");
    let out = xzpack_cmd()
        .args(["c", "--no-estimate", "-l", "1", "-o"])
        .arg(&empty_arc)
        .arg(&empty_root)
        .output()
        .unwrap();
    assert!(out.status.success());

    let empty_ext = ws.path("empty_ext");
    let out = xzpack_cmd()
        .args(["x", "-o"])
        .arg(&empty_ext)
        .arg(&empty_arc)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(empty_ext.join("empty_only").is_dir());
}

#[test]
fn batch_skip_unworthy_with_new_output_dir_keeps_dir_semantics() {
    let ws = TempWorkspace::new("batch_skip");
    let good = ws.path("good_logs");
    let bad = ws.path("bad_random");
    fs::create_dir_all(&good).unwrap();
    fs::create_dir_all(&bad).unwrap();

    fs::write(good.join("app.log"), "INFO repeated log line 1234567890\n".repeat(5000)).unwrap();
    fs::write(bad.join("blob.mp4"), pseudo_random_bytes(128 * 1024, 42)).unwrap();

    let out_dir = ws.path("new_archives_dir");
    assert!(!out_dir.exists());

    let out = xzpack_cmd()
        .args(["c", "-l", "1", "--skip-unworthy", "-y", "-o"])
        .arg(&out_dir)
        .arg(&good)
        .arg(&bad)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "batch skip failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // out_dir MUST be a directory containing good_logs.tar.xz, NOT a file named new_archives_dir!
    assert!(out_dir.is_dir());
    assert!(out_dir.join("good_logs.tar.xz").is_file());
    assert!(!out_dir.join("bad_random.tar.xz").exists());
}

#[test]
fn batch_rejects_archive_filename_without_bundle_and_detects_collisions() {
    let ws = TempWorkspace::new("batch_validate");
    let d1 = ws.path("a/data");
    let d2 = ws.path("b/data");
    fs::create_dir_all(&d1).unwrap();
    fs::create_dir_all(&d2).unwrap();
    fs::write(d1.join("f.txt"), "hello").unwrap();
    fs::write(d2.join("f.txt"), "world").unwrap();

    // Archive-like -o without --bundle must fail instead of creating a directory named out.tar.xz
    let bad_out = ws.path("combined.tar.xz");
    let out = xzpack_cmd()
        .args(["c", "--no-estimate", "-o"])
        .arg(&bad_out)
        .arg(&d1)
        .arg(&d2)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!bad_out.exists());

    // Duplicate folder names into same output directory must fail upfront
    let out_dir = ws.path("out_batch");
    let out = xzpack_cmd()
        .args(["c", "--no-estimate", "-o"])
        .arg(&out_dir)
        .arg(&d1)
        .arg(&d2)
        .output()
        .unwrap();
    assert!(!out.status.success());

    // With --bundle, duplicate basenames should be deduplicated (data & data_2) and succeed!
    let bundle_arc = ws.path("combined.tar.xz");
    let out = xzpack_cmd()
        .args(["c", "--no-estimate", "--bundle", "-l", "1", "-o"])
        .arg(&bundle_arc)
        .arg(&d1)
        .arg(&d2)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let ext = ws.path("bundle_ext");
    let out = xzpack_cmd()
        .args(["x", "-o"])
        .arg(&ext)
        .arg(&bundle_arc)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(fs::read_to_string(ext.join("data/f.txt")).unwrap(), "hello");
    assert_eq!(fs::read_to_string(ext.join("data_2/f.txt")).unwrap(), "world");
}

#[test]
fn multi_xz_extract_to_new_directory_extracts_both_files() {
    let ws = TempWorkspace::new("multi_xz_extract");
    let f1 = ws.path("one.txt");
    let f2 = ws.path("two.txt");
    fs::write(&f1, "file one contents").unwrap();
    fs::write(&f2, "file two contents").unwrap();

    let a1 = ws.path("one.txt.xz");
    let a2 = ws.path("two.txt.xz");
    assert!(xzpack_cmd().args(["c", "--no-estimate", "-l", "1"]).arg(&f1).status().unwrap().success());
    assert!(xzpack_cmd().args(["c", "--no-estimate", "-l", "1"]).arg(&f2).status().unwrap().success());

    let dest_dir = ws.path("new_extract_dir");
    let out = xzpack_cmd()
        .args(["x", "-o"])
        .arg(&dest_dir)
        .arg(&a1)
        .arg(&a2)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(dest_dir.is_dir());
    assert_eq!(fs::read_to_string(dest_dir.join("one.txt")).unwrap(), "file one contents");
    assert_eq!(fs::read_to_string(dest_dir.join("two.txt")).unwrap(), "file two contents");
}

#[test]
fn rejects_output_inside_input_directory() {
    let ws = TempWorkspace::new("self_archive");
    let dir = ws.path("src_dir");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("a.txt"), "data").unwrap();

    let inside_out = dir.join("out.tar.xz");
    let out = xzpack_cmd()
        .args(["c", "--no-estimate", "-o"])
        .arg(&inside_out)
        .arg(&dir)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!inside_out.exists());
}

#[test]
fn detects_corrupted_tar_xz_trailer_and_supports_multistream_xz() {
    let ws = TempWorkspace::new("corrupt_and_multistream");
    let dir = ws.path("data");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("note.txt"), "important data\n".repeat(500)).unwrap();

    let arc = ws.path("data.tar.xz");
    assert!(
        xzpack_cmd()
            .args(["c", "--no-estimate", "-l", "1", "-o"])
            .arg(&arc)
            .arg(&dir)
            .status()
            .unwrap()
            .success()
    );

    // Flip a byte near the end of the .tar.xz (in the XZ footer/checksum area)
    let mut bytes = fs::read(&arc).unwrap();
    let idx = bytes.len() - 4;
    bytes[idx] ^= 0xFF;
    let corrupt_arc = ws.path("corrupt.tar.xz");
    fs::write(&corrupt_arc, &bytes).unwrap();

    assert!(
        !xzpack_cmd().args(["verify"]).arg(&corrupt_arc).status().unwrap().success(),
        "verify must reject corrupted XZ trailer"
    );
    let ext_dir = ws.path("corrupt_ext");
    assert!(
        !xzpack_cmd()
            .args(["x", "-o"])
            .arg(&ext_dir)
            .arg(&corrupt_arc)
            .status()
            .unwrap()
            .success(),
        "extract must reject corrupted XZ trailer"
    );

    // Multi-stream concatenated .xz
    let p1 = ws.path("p1.txt");
    let p2 = ws.path("p2.txt");
    fs::write(&p1, "PART_ONE_").unwrap();
    fs::write(&p2, "PART_TWO").unwrap();
    assert!(xzpack_cmd().args(["c", "--no-estimate", "-l", "1"]).arg(&p1).status().unwrap().success());
    assert!(xzpack_cmd().args(["c", "--no-estimate", "-l", "1"]).arg(&p2).status().unwrap().success());

    let mut concat = fs::read(ws.path("p1.txt.xz")).unwrap();
    concat.extend_from_slice(&fs::read(ws.path("p2.txt.xz")).unwrap());
    let multi = ws.path("multi.txt.xz");
    fs::write(&multi, &concat).unwrap();

    assert!(xzpack_cmd().args(["verify"]).arg(&multi).status().unwrap().success());
    let multi_out = ws.path("multi.txt");
    assert!(
        xzpack_cmd()
            .args(["x", "-o"])
            .arg(&multi_out)
            .arg(&multi)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(fs::read_to_string(&multi_out).unwrap(), "PART_ONE_PART_TWO");
}

#[test]
fn cli_rejects_invalid_flags() {
    let ws = TempWorkspace::new("cli_flags");
    let dummy = ws.path("dummy.txt");
    fs::write(&dummy, "x").unwrap();

    // Level out of range
    assert!(!xzpack_cmd().args(["c", "-l", "99"]).arg(&dummy).status().unwrap().success());
    // Threads = 0
    assert!(!xzpack_cmd().args(["c", "-t", "0"]).arg(&dummy).status().unwrap().success());
    // Conflicting --skip-unworthy and --no-estimate
    assert!(
        !xzpack_cmd()
            .args(["c", "--skip-unworthy", "--no-estimate"])
            .arg(&dummy)
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn estimate_multiple_folders_prints_single_unified_info_and_detail_flag_works() {
    let ws = TempWorkspace::new("multi_est");
    let d1 = ws.path("Alpha");
    let d2 = ws.path("Beta");
    fs::create_dir_all(&d1).unwrap();
    fs::create_dir_all(&d2).unwrap();
    fs::write(d1.join("a.txt"), "compressible text data\n".repeat(1000)).unwrap();
    fs::write(d2.join("b.log"), "another log stream line\n".repeat(1000)).unwrap();

    // Default multi-folder estimate: ONE unified block (no per-folder "TARGET       :" boxes)
    let out = xzpack_cmd()
        .args(["est"])
        .arg(&d1)
        .arg(&d2)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ESTIMASI GABUNGAN"));
    assert!(stdout.contains("Rincian per Target:"));
    assert!(stdout.contains("Mode Sampling"));
    assert_eq!(stdout.matches("TARGET        :").count(), 0);

    // With --detail: prints per-folder detail boxes + combined report
    let out_detail = xzpack_cmd()
        .args(["est", "--detail"])
        .arg(&d1)
        .arg(&d2)
        .output()
        .unwrap();
    assert!(out_detail.status.success());
    let stdout_detail = String::from_utf8_lossy(&out_detail.stdout);
    assert_eq!(stdout_detail.matches("TARGET        :").count(), 2);
    assert!(stdout_detail.contains("ESTIMASI GABUNGAN"));
}

#[test]
fn auto_estimate_tracks_actual_tar_xz_compression_accurately() {
    let ws = TempWorkspace::new("est_accuracy");
    let mixed = ws.path("mixed_project");
    fs::create_dir_all(&mixed).unwrap();

    // Mix of highly compressible text + incompressible random data (~50/50 split, ~1 MB total)
    let text_block = "2026-12-17 INFO worker=3 processed_records=421 status=ok\n".repeat(9000);
    fs::write(mixed.join("server.log"), &text_block).unwrap();
    fs::write(mixed.join("media.mp4"), pseudo_random_bytes(512 * 1024, 99)).unwrap();

    let est_out = xzpack_cmd()
        .args(["est", "-l", "6"])
        .arg(&mixed)
        .output()
        .unwrap();
    assert!(est_out.status.success());
    let est_stdout = String::from_utf8_lossy(&est_out.stdout);
    assert!(est_stdout.contains("Auto 100% full scan (level 6)"));

    // Compress for real at level 6 and verify actual savings is within realistic range (~45-55%)
    let archive = ws.path("mixed_project.tar.xz");
    let comp_out = xzpack_cmd()
        .args(["c", "--no-estimate", "-l", "6", "-o"])
        .arg(&archive)
        .arg(&mixed)
        .output()
        .unwrap();
    assert!(comp_out.status.success());

    let orig_size = (text_block.len() + 512 * 1024) as f64;
    let actual_size = fs::metadata(&archive).unwrap().len() as f64;
    let actual_pct = ((orig_size - actual_size) / orig_size) * 100.0;
    assert!(actual_pct > 40.0 && actual_pct < 60.0);
}

#[test]
fn help_output_includes_rich_examples_and_options() {
    let out = xzpack_cmd().arg("--help").output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("CONTOH PENGGUNAAN:"));
    assert!(stdout.contains("--bundle"));
    assert!(stdout.contains("--skip-unworthy"));
    assert!(stdout.contains("verify"));
}
