//! Command-line interface for zstd_rs.
//!
//! Usage:
//!   zstd_rs [--profile-cpu <output.svg>] [--profile-repeat <count>] [--profile-min-ms <ms>] [--profile-hz <hz>] compress [LEVEL] <input> <output>
//!   zstd_rs [--profile-cpu <output.svg>] [--profile-repeat <count>] [--profile-min-ms <ms>] [--profile-hz <hz>] decompress <input> <output>

use std::env;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::process;
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = env::args().collect();
    let program = args.first().map(String::as_str).unwrap_or("zstd_rs");
    let parsed = parse_args(&args).unwrap_or_else(|message| {
        eprintln!("{message}");
        print_usage_and_exit(program, 1);
    });

    match parsed.command.as_str() {
        "compress" | "c" => {
            let (level, in_path, out_path) = if parsed.positionals.len() == 3 {
                let l: i32 = parsed.positionals[0].parse().unwrap_or_else(|_| {
                    eprintln!("Invalid level: {}", parsed.positionals[0]);
                    process::exit(1);
                });
                (l, &parsed.positionals[1], &parsed.positionals[2])
            } else if parsed.positionals.len() == 2 {
                (3, &parsed.positionals[0], &parsed.positionals[1])
            } else {
                print_usage_and_exit(program, 1);
            };

            if (in_path == "-" || out_path == "-") && parsed.profile_output.is_none() {
                if let Err(e) = stream_compress(level, in_path, out_path) {
                    eprintln!("Compression error: {e}");
                    process::exit(1);
                }
                return;
            }

            let input = read_input(in_path);

            let compressed = run_command(&parsed, || {
                zstd_rs::compress(&input, level).map_err(|e| e.to_string())
            })
            .unwrap_or_else(|e| {
                eprintln!("Compression error: {e}");
                process::exit(1);
            });

            write_output(out_path, &compressed);

            report(
                out_path,
                format_args!(
                    "Compressed {} → {} bytes ({:.1}%)",
                    input.len(),
                    compressed.len(),
                    100.0 * compressed.len() as f64 / input.len().max(1) as f64
                ),
            );
        }

        "decompress" | "d" => {
            if parsed.positionals.len() != 2 {
                print_usage_and_exit(program, 1);
            }

            let in_path = &parsed.positionals[0];
            let out_path = &parsed.positionals[1];

            if (in_path == "-" || out_path == "-") && parsed.profile_output.is_none() {
                if let Err(e) = stream_decompress(in_path, out_path) {
                    eprintln!("Decompression error: {e}");
                    process::exit(1);
                }
                return;
            }

            let input = read_input(in_path);

            let decompressed = run_command(&parsed, || {
                zstd_rs::decompress(&input).map_err(|e| e.to_string())
            })
            .unwrap_or_else(|e| {
                eprintln!("Decompression error: {e}");
                process::exit(1);
            });

            write_output(out_path, &decompressed);

            report(
                out_path,
                format_args!(
                    "Decompressed {} → {} bytes",
                    input.len(),
                    decompressed.len()
                ),
            );
        }

        cmd => {
            eprintln!("Unknown command: {cmd}. Use 'compress' or 'decompress'.");
            process::exit(1);
        }
    }
}

/// Read all of `path` (`-` is stdin), or exit with an error.
fn read_input(path: &str) -> Vec<u8> {
    let result = if path == "-" {
        let mut buf = Vec::new();
        io::Read::read_to_end(&mut io::stdin().lock(), &mut buf).map(|_| buf)
    } else {
        fs::read(path)
    };
    result.unwrap_or_else(|e| {
        eprintln!("Cannot read {path}: {e}");
        process::exit(1);
    })
}

/// Write `data` to `path` (`-` is stdout) without disturbing an existing file on failure, or
/// exit with an error.
fn write_output(path: &str, data: &[u8]) {
    let result = Output::create(path).and_then(|mut output| {
        output.writer().write_all(data)?;
        output.commit()
    });
    if let Err(e) = result {
        eprintln!("Cannot write {path}: {e}");
        process::exit(1);
    }
}

/// Print a summary line, on stderr when stdout carries the output.
fn report(out_path: &str, message: std::fmt::Arguments<'_>) {
    if out_path == "-" {
        eprintln!("{message}");
    } else {
        println!("{message}");
    }
}

/// Output that leaves an existing destination untouched until [`commit`](Self::commit).
enum Output {
    Stdout(io::StdoutLock<'static>),
    /// Written in place: devices, pipes, or a directory where no temporary file can be created.
    Direct(BufWriter<File>),
    Staged {
        file: Option<BufWriter<File>>,
        temp: PathBuf,
        dest: PathBuf,
    },
}

impl Output {
    fn create(path: &str) -> io::Result<Self> {
        if path == "-" {
            return Ok(Self::Stdout(io::stdout().lock()));
        }
        // Resolve links, so that the file they point to is replaced and not the link.
        let dest = fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
        let existing = fs::metadata(&dest).ok();
        if existing.as_ref().is_none_or(fs::Metadata::is_file) {
            if existing.is_some() {
                // Renaming would also replace a write-protected file, so check for that first.
                File::options().write(true).open(&dest)?;
            }
            let mut name = dest.file_name().unwrap_or_default().to_os_string();
            name.push(format!(".tmp{}", process::id()));
            let temp = dest.with_file_name(name);
            if let Ok(file) = File::create_new(&temp) {
                let output = Self::Staged {
                    file: Some(BufWriter::new(file)),
                    temp,
                    dest,
                };
                if let (Some(meta), Self::Staged { temp, .. }) = (existing, &output) {
                    fs::set_permissions(temp, meta.permissions())?;
                }
                return Ok(output);
            }
        }
        Ok(Self::Direct(BufWriter::new(File::create(path)?)))
    }

    fn writer(&mut self) -> &mut dyn io::Write {
        match self {
            Self::Stdout(stdout) => stdout,
            Self::Direct(file) => file,
            Self::Staged { file, .. } => file.as_mut().expect("staged output already committed"),
        }
    }

    fn commit(mut self) -> io::Result<()> {
        match &mut self {
            Self::Stdout(stdout) => stdout.flush(),
            Self::Direct(file) => file.flush(),
            Self::Staged { file, temp, dest } => {
                if let Some(mut f) = file.take() {
                    f.flush()?;
                    // Close the temporary file handle before renaming (avoids sharing conflicts on Windows).
                    drop(f);
                }
                fs::rename(&*temp, &*dest)
            }
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        // After a successful commit the temporary file no longer exists.
        if let Self::Staged { file, temp, .. } = self {
            // Close the handle before unlinking on platforms that restrict deleting open files.
            file.take();
            let _ = fs::remove_file(temp);
        }
    }
}

fn stream_compress(level: i32, in_path: &str, out_path: &str) -> io::Result<()> {
    // Validate level before touching the destination file (even on the direct-write fallback).
    if !((-5..=-1).contains(&level) || (1..=22).contains(&level)) {
        return Err(zstd_rs::ZstdError::InvalidLevel(level).into());
    }
    let mut reader: Box<dyn io::Read> = if in_path == "-" {
        Box::new(io::stdin().lock())
    } else {
        Box::new(BufReader::new(File::open(in_path)?))
    };
    let mut output = Output::create(out_path)?;
    let mut encoder = zstd_rs::Encoder::new(output.writer(), level)?;
    io::copy(&mut reader, &mut encoder)?;
    encoder.finish()?;
    output.commit()
}

fn stream_decompress(in_path: &str, out_path: &str) -> io::Result<()> {
    let reader: Box<dyn io::Read> = if in_path == "-" {
        Box::new(io::stdin().lock())
    } else {
        Box::new(BufReader::new(File::open(in_path)?))
    };
    let mut output = Output::create(out_path)?;
    let mut decoder = zstd_rs::Decoder::new(reader);
    io::copy(&mut decoder, output.writer())?;
    output.commit()
}

#[derive(Debug)]
struct ParsedArgs {
    profile_output: Option<String>,
    profile_repeat: usize,
    profile_min_duration_ms: Option<u64>,
    profile_frequency_hz: i32,
    command: String,
    positionals: Vec<String>,
}

struct ProfileConfig {
    output_path: String,
    repeat: usize,
    min_duration: Duration,
    frequency_hz: i32,
}

fn parse_args(args: &[String]) -> Result<ParsedArgs, String> {
    let mut index = 1;
    let mut profile_output = None;
    let mut profile_repeat = 1usize;
    let mut profile_min_duration_ms = None;
    let mut profile_frequency_hz = zstd_rs::profiling::DEFAULT_PROFILE_FREQUENCY_HZ;
    let mut profile_frequency_explicit = false;

    while index < args.len() {
        match args[index].as_str() {
            "--profile-cpu" => {
                let Some(path) = args.get(index + 1) else {
                    return Err("--profile-cpu requires an output path".into());
                };
                profile_output = Some(path.clone());
                index += 2;
            }
            "--profile-repeat" => {
                let Some(count) = args.get(index + 1) else {
                    return Err("--profile-repeat requires an iteration count".into());
                };
                profile_repeat = count
                    .parse()
                    .ok()
                    .filter(|count| *count > 0)
                    .ok_or_else(|| "--profile-repeat must be a positive integer".to_string())?;
                index += 2;
            }
            "--profile-min-ms" => {
                let Some(ms) = args.get(index + 1) else {
                    return Err("--profile-min-ms requires a duration in milliseconds".into());
                };
                profile_min_duration_ms =
                    Some(ms.parse().ok().filter(|ms| *ms > 0).ok_or_else(|| {
                        "--profile-min-ms must be a positive integer".to_string()
                    })?);
                index += 2;
            }
            "--profile-hz" => {
                let Some(hz) = args.get(index + 1) else {
                    return Err("--profile-hz requires a sampling frequency".into());
                };
                profile_frequency_explicit = true;
                profile_frequency_hz = hz
                    .parse()
                    .ok()
                    .filter(|hz| *hz > 0)
                    .ok_or_else(|| "--profile-hz must be a positive integer".to_string())?;
                index += 2;
            }
            "--help" | "-h" => {
                print_usage_and_exit(args.first().map(String::as_str).unwrap_or("zstd_rs"), 0);
            }
            flag if flag.starts_with('-') => {
                return Err(format!("Unknown flag: {flag}"));
            }
            _ => break,
        }
    }

    let Some(command) = args.get(index) else {
        return Err("missing command".into());
    };

    if profile_min_duration_ms.is_some() && profile_output.is_none() {
        return Err("--profile-min-ms requires --profile-cpu".into());
    }

    if profile_frequency_explicit && profile_output.is_none() {
        return Err("--profile-hz requires --profile-cpu".into());
    }

    Ok(ParsedArgs {
        profile_output,
        profile_repeat,
        profile_min_duration_ms,
        profile_frequency_hz,
        command: command.clone(),
        positionals: args[index + 1..].to_vec(),
    })
}

fn run_command<T, F>(parsed: &ParsedArgs, mut run: F) -> Result<T, String>
where
    F: FnMut() -> Result<T, String>,
{
    if let Some(profile) = parsed.profile_config() {
        return run_profiled_command(&profile, &mut run);
    }

    repeat_command(parsed.profile_repeat, run)
}

fn repeat_command<T, E, F>(repeat: usize, mut run: F) -> Result<T, E>
where
    F: FnMut() -> Result<T, E>,
{
    let mut result = run()?;
    for _ in 1..repeat {
        result = run()?;
    }
    Ok(result)
}

fn run_profiled_command<T, F>(profile: &ProfileConfig, run: &mut F) -> Result<T, String>
where
    F: FnMut() -> Result<T, String>,
{
    let _warmup = run()?;
    let _session = zstd_rs::profiling::ProfileSession::from_output_path(
        &profile.output_path,
        profile.frequency_hz,
    )?;

    let started = Instant::now();
    let mut measured_iterations = 0usize;
    let mut result = run()?;
    measured_iterations += 1;

    while should_continue_profiled_runs(
        measured_iterations,
        profile.repeat,
        profile.min_duration,
        started.elapsed(),
    ) {
        result = run()?;
        measured_iterations += 1;
    }

    eprintln!(
        "profiled {measured_iterations} steady-state iteration(s) after 1 warmup iteration over {:.1} ms",
        started.elapsed().as_secs_f64() * 1000.0
    );

    Ok(result)
}

fn should_continue_profiled_runs(
    measured_iterations: usize,
    repeat: usize,
    min_duration: Duration,
    elapsed: Duration,
) -> bool {
    measured_iterations < repeat || elapsed < min_duration
}

impl ParsedArgs {
    fn profile_config(&self) -> Option<ProfileConfig> {
        self.profile_output
            .as_ref()
            .map(|output_path| ProfileConfig {
                output_path: output_path.clone(),
                repeat: self.profile_repeat,
                min_duration: self
                    .profile_min_duration_ms
                    .map(Duration::from_millis)
                    .unwrap_or(Duration::ZERO),
                frequency_hz: self.profile_frequency_hz,
            })
    }
}

/// Print usage and exit with `code`: on stdout for an explicit help request (`0`), else stderr.
fn print_usage_and_exit(program: &str, code: i32) -> ! {
    let usage = format!(
        "Usage:\n  {program} [--profile-cpu <output.svg>] [--profile-repeat <count>] [--profile-min-ms <ms>] [--profile-hz <hz>] compress [level] <input> <output>\n  {program} [--profile-cpu <output.svg>] [--profile-repeat <count>] [--profile-min-ms <ms>] [--profile-hz <hz>] decompress <input> <output>\n\n<input> and <output> may be `-` for stdin and stdout."
    );
    if code == 0 {
        println!("{usage}");
    } else {
        eprintln!("{usage}");
    }
    process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::{parse_args, should_continue_profiled_runs};
    use std::time::Duration;

    #[test]
    fn parse_args_accepts_profile_min_ms() {
        let args = vec![
            "zstd_rs".to_string(),
            "--profile-cpu".to_string(),
            "out.svg".to_string(),
            "--profile-repeat".to_string(),
            "200".to_string(),
            "--profile-min-ms".to_string(),
            "250".to_string(),
            "--profile-hz".to_string(),
            "1500".to_string(),
            "compress".to_string(),
            "3".to_string(),
            "input".to_string(),
            "output".to_string(),
        ];

        let parsed = parse_args(&args).expect("args should parse");
        assert_eq!(parsed.profile_output.as_deref(), Some("out.svg"));
        assert_eq!(parsed.profile_repeat, 200);
        assert_eq!(parsed.profile_min_duration_ms, Some(250));
        assert_eq!(parsed.profile_frequency_hz, 1500);
    }

    #[test]
    fn parse_args_rejects_profile_min_ms_without_profile_cpu() {
        let args = vec![
            "zstd_rs".to_string(),
            "--profile-min-ms".to_string(),
            "250".to_string(),
            "compress".to_string(),
            "input".to_string(),
            "output".to_string(),
        ];

        let error = parse_args(&args).expect_err("args should fail");
        assert_eq!(error, "--profile-min-ms requires --profile-cpu");
    }

    #[test]
    fn profile_loop_respects_repeat_and_duration_targets() {
        assert!(should_continue_profiled_runs(
            1,
            3,
            Duration::from_millis(0),
            Duration::from_millis(100)
        ));
        assert!(should_continue_profiled_runs(
            3,
            3,
            Duration::from_millis(50),
            Duration::from_millis(25)
        ));
        assert!(!should_continue_profiled_runs(
            3,
            3,
            Duration::from_millis(50),
            Duration::from_millis(50)
        ));
    }
}
