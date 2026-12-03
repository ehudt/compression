//! Apples-to-apples in-process benchmark comparing pure-Rust `zstd_rs` against C `libzstd`
//! (via `zstd-safe`) on the Silesia corpus (or any directory of files).
//!
//! Both codecs run strictly in-process on pre-loaded memory buffers with reusable contexts
//! (`Compressor`/`Decompressor` vs `CCtx`/`DCtx`), content checksums enabled, and zero CLI
//! subprocess or disk I/O overhead.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zstd_rs::{CompressOptions, Compressor, Decompressor};
use zstd_safe::{CCtx, CParameter, DCtx};

struct CorpusFile {
    name: String,
    data: Vec<u8>,
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

fn load_corpus(dir: &Path) -> Vec<CorpusFile> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read corpus dir {}: {e}", dir.display()))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file())
        .collect();
    entries.sort();

    let mut files = Vec::new();
    for path in entries {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if name.starts_with('.') || name.ends_with(".zip") || name.ends_with(".zst") {
            continue;
        }
        let data =
            fs::read(&path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        if !data.is_empty() {
            files.push(CorpusFile { name, data });
        }
    }
    assert!(
        !files.is_empty(),
        "no corpus files found in {}",
        dir.display()
    );
    files
}

fn format_libzstd_version() -> String {
    let v = zstd_safe::version_number();
    let major = v / 10_000;
    let minor = (v / 100) % 100;
    let patch = v % 100;
    format!("{major}.{minor}.{patch}")
}

struct BenchResult {
    total_comp_bytes: usize,
    comp_mb_s: f64,
    decomp_mb_s: f64,
}

fn bench_zstd_rs(files: &[CorpusFile], level: i32, workers: usize, min_ms: u64) -> BenchResult {
    let total_raw: usize = files.iter().map(|f| f.data.len()).sum();
    let mut comp = Compressor::new();
    let mut decomp = Decompressor::new();
    let opts = CompressOptions::new()
        .level(level)
        .content_checksum(true)
        .workers(workers);

    let mut compressed_files: Vec<Vec<u8>> = files
        .iter()
        .map(|f| Vec::with_capacity(zstd_rs::compress_bound(f.data.len())))
        .collect();
    let mut decomp_buf =
        Vec::with_capacity(files.iter().map(|f| f.data.len()).max().unwrap_or(0) + 64);

    // Warmup + correctness verification
    for (f, out) in files.iter().zip(compressed_files.iter_mut()) {
        comp.compress_with_options_into(&f.data, &opts, out)
            .unwrap_or_else(|e| panic!("zstd_rs compress failed on {}: {e}", f.name));
        decomp
            .decompress_into(out, &mut decomp_buf)
            .unwrap_or_else(|e| panic!("zstd_rs decompress failed on {}: {e}", f.name));
        assert_eq!(
            decomp_buf.as_slice(),
            f.data.as_slice(),
            "zstd_rs round-trip mismatch on {}",
            f.name
        );
    }

    let total_comp_bytes: usize = compressed_files.iter().map(Vec::len).sum();
    let min_dur = Duration::from_millis(min_ms);

    // Measure compression
    let mut comp_iters = 0u64;
    let t0 = Instant::now();
    while comp_iters == 0 || t0.elapsed() < min_dur {
        for (f, out) in files.iter().zip(compressed_files.iter_mut()) {
            comp.compress_with_options_into(&f.data, &opts, out)
                .unwrap();
        }
        comp_iters += 1;
    }
    let comp_secs = t0.elapsed().as_secs_f64();
    let comp_mb_s = (total_raw as f64 * comp_iters as f64) / 1_000_000.0 / comp_secs;

    // Measure decompression (single-threaded, matching C libzstd DCtx)
    let mut decomp_iters = 0u64;
    let t1 = Instant::now();
    while decomp_iters == 0 || t1.elapsed() < min_dur {
        for c in &compressed_files {
            decomp.decompress_into(c, &mut decomp_buf).unwrap();
        }
        decomp_iters += 1;
    }
    let decomp_secs = t1.elapsed().as_secs_f64();
    let decomp_mb_s = (total_raw as f64 * decomp_iters as f64) / 1_000_000.0 / decomp_secs;

    BenchResult {
        total_comp_bytes,
        comp_mb_s,
        decomp_mb_s,
    }
}

fn bench_c_libzstd(files: &[CorpusFile], level: i32, workers: usize, min_ms: u64) -> BenchResult {
    let total_raw: usize = files.iter().map(|f| f.data.len()).sum();
    let mut cctx = CCtx::create();
    let mut dctx = DCtx::create();

    cctx.set_parameter(CParameter::CompressionLevel(level))
        .expect("set level");
    cctx.set_parameter(CParameter::ChecksumFlag(true))
        .expect("set checksum");
    if workers > 1 {
        cctx.set_parameter(CParameter::NbWorkers(workers as u32))
            .expect("set workers");
    }

    let mut compressed_files: Vec<Vec<u8>> = files
        .iter()
        .map(|f| vec![0u8; zstd_safe::compress_bound(f.data.len())])
        .collect();
    let mut compressed_lens: Vec<usize> = vec![0; files.len()];
    let mut decomp_buf = vec![0u8; files.iter().map(|f| f.data.len()).max().unwrap_or(0)];

    // Warmup + correctness verification
    for ((f, out), clen) in files
        .iter()
        .zip(compressed_files.iter_mut())
        .zip(compressed_lens.iter_mut())
    {
        let n = cctx
            .compress2(&mut out[..], &f.data)
            .unwrap_or_else(|e| panic!("libzstd compress2 failed on {}: {e}", f.name));
        *clen = n;
        let dn = dctx
            .decompress(&mut decomp_buf[..f.data.len()], &out[..n])
            .unwrap_or_else(|e| panic!("libzstd decompress failed on {}: {e}", f.name));
        assert_eq!(dn, f.data.len());
        assert_eq!(&decomp_buf[..dn], f.data.as_slice());
    }

    let total_comp_bytes: usize = compressed_lens.iter().sum();
    let min_dur = Duration::from_millis(min_ms);

    // Measure compression
    let mut comp_iters = 0u64;
    let t0 = Instant::now();
    while comp_iters == 0 || t0.elapsed() < min_dur {
        for (f, out) in files.iter().zip(compressed_files.iter_mut()) {
            cctx.compress2(&mut out[..], &f.data).unwrap();
        }
        comp_iters += 1;
    }
    let comp_secs = t0.elapsed().as_secs_f64();
    let comp_mb_s = (total_raw as f64 * comp_iters as f64) / 1_000_000.0 / comp_secs;

    // Measure decompression
    let mut decomp_iters = 0u64;
    let t1 = Instant::now();
    while decomp_iters == 0 || t1.elapsed() < min_dur {
        for ((f, out), &clen) in files
            .iter()
            .zip(compressed_files.iter())
            .zip(compressed_lens.iter())
        {
            dctx.decompress(&mut decomp_buf[..f.data.len()], &out[..clen])
                .unwrap();
        }
        decomp_iters += 1;
    }
    let decomp_secs = t1.elapsed().as_secs_f64();
    let decomp_mb_s = (total_raw as f64 * decomp_iters as f64) / 1_000_000.0 / decomp_secs;

    BenchResult {
        total_comp_bytes,
        comp_mb_s,
        decomp_mb_s,
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut corpus_dir = expand_tilde("~/silesia");
    let mut levels: Vec<i32> = vec![-3, -1, 1, 2, 3, 5, 9, 13, 16];
    let mut min_ms: u64 = 500;
    let mut mt_workers: usize = 0; // 0 = also run multi-threaded row with available_parallelism

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--corpus" => {
                i += 1;
                corpus_dir = expand_tilde(&args[i]);
            }
            "--levels" => {
                i += 1;
                levels = args[i]
                    .split(',')
                    .map(|s| s.trim().parse::<i32>().expect("invalid level"))
                    .collect();
            }
            "--min-ms" => {
                i += 1;
                min_ms = args[i].parse().expect("invalid --min-ms");
            }
            "--mt-workers" => {
                i += 1;
                mt_workers = args[i].parse().expect("invalid --mt-workers");
            }
            other => panic!("unknown arg: {other}"),
        }
        i += 1;
    }

    let files = load_corpus(&corpus_dir);
    let total_raw: usize = files.iter().map(|f| f.data.len()).sum();
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let eff_mt = if mt_workers == 0 { cpus } else { mt_workers };

    println!(
        "# In-Process Benchmark: zstd_rs vs C libzstd {}",
        format_libzstd_version()
    );
    println!(
        "Arch: {} / {} | CPUs: {} | Corpus: {} ({} files, {:.1} MiB) | min_ms: {} | checksum: on\n",
        env::consts::ARCH,
        env::consts::OS,
        cpus,
        corpus_dir.display(),
        files.len(),
        total_raw as f64 / (1024.0 * 1024.0),
        min_ms
    );

    println!(
        "| Level | `zstd_rs` ratio | C `libzstd` ratio | Ratio % | `zstd_rs` comp | C `libzstd` comp | Comp % | `zstd_rs` decomp | C `libzstd` decomp | Decomp % |"
    );
    println!(
        "| ----- | --------------: | ----------------: | ------: | -------------: | ---------------: | -----: | ---------------: | -----------------: | -------: |"
    );

    for &level in &levels {
        // Run sequentially (never concurrently!) to avoid CPU contention.
        let rs = bench_zstd_rs(&files, level, 1, min_ms);
        let cz = bench_c_libzstd(&files, level, 1, min_ms);
        let rs_ratio = total_raw as f64 / rs.total_comp_bytes as f64;
        let cz_ratio = total_raw as f64 / cz.total_comp_bytes as f64;
        let ratio_pct = 100.0 * rs_ratio / cz_ratio;
        let comp_pct = 100.0 * rs.comp_mb_s / cz.comp_mb_s;
        let decomp_pct = 100.0 * rs.decomp_mb_s / cz.decomp_mb_s;
        println!(
            "| `{level}` | `{rs_ratio:.3}` | `{cz_ratio:.3}` | `{ratio_pct:.1}%` | `{:.1} MB/s` | `{:.1} MB/s` | `{comp_pct:.1}%` | `{:.1} MB/s` | `{:.1} MB/s` | `{decomp_pct:.1}%` |",
            rs.comp_mb_s, cz.comp_mb_s, rs.decomp_mb_s, cz.decomp_mb_s
        );
    }

    if eff_mt > 1 {
        println!("\n### Multi-Threaded (`workers = {eff_mt}`)\n");
        println!(
            "| Level | `zstd_rs` ratio | C `libzstd` ratio | Ratio % | `zstd_rs` comp | C `libzstd` comp | Comp % | `zstd_rs` decomp | C `libzstd` decomp | Decomp % |"
        );
        println!(
            "| ----- | --------------: | ----------------: | ------: | -------------: | ---------------: | -----: | ---------------: | -----------------: | -------: |"
        );
        for &level in &[1, 3, 5] {
            let rs = bench_zstd_rs(&files, level, eff_mt, min_ms);
            let cz = bench_c_libzstd(&files, level, eff_mt, min_ms);
            let rs_ratio = total_raw as f64 / rs.total_comp_bytes as f64;
            let cz_ratio = total_raw as f64 / cz.total_comp_bytes as f64;
            let ratio_pct = 100.0 * rs_ratio / cz_ratio;
            let comp_pct = 100.0 * rs.comp_mb_s / cz.comp_mb_s;
            let decomp_pct = 100.0 * rs.decomp_mb_s / cz.decomp_mb_s;
            println!(
                "| `{level}` (`-T{eff_mt}`) | `{rs_ratio:.3}` | `{cz_ratio:.3}` | `{ratio_pct:.1}%` | `{:.1} MB/s` | `{:.1} MB/s` | `{comp_pct:.1}%` | `{:.1} MB/s` | `{:.1} MB/s` | `{decomp_pct:.1}%` |",
                rs.comp_mb_s, cz.comp_mb_s, rs.decomp_mb_s, cz.decomp_mb_s
            );
        }
    }
}
