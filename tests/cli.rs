//! Tests for the `zstd_rs` binary (`cargo test --features cli --test cli`).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Run the binary with `input` on stdin, writing to `out`. Returns whether it succeeded.
fn run(args: &[&str], input: &[u8], out: &Path) -> bool {
    let mut child = Command::new(env!("CARGO_BIN_EXE_zstd_rs"))
        .args(args)
        .arg("-")
        .arg(out)
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // The child may exit without reading its input.
    let _ = child.stdin.take().unwrap().write_all(input);
    child.wait().unwrap().success()
}

/// A fresh directory containing `out` with known contents.
fn setup(name: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("zstd_rs_cli_{name}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let out = dir.join("out");
    fs::write(&out, b"precious").unwrap();
    (dir, out)
}

#[test]
fn failed_commands_leave_an_existing_destination_untouched() {
    let (dir, out) = setup("failed");
    let data: Vec<u8> = (0..600_000u32)
        .flat_map(|i| i.wrapping_mul(i).to_le_bytes())
        .collect();
    let mut corrupt = zstd_rs::compress(&data, 1).unwrap();
    corrupt.truncate(corrupt.len() - 10);

    assert!(!run(&["compress", "0"], b"hello", &out));
    assert_eq!(fs::read(&out).unwrap(), b"precious", "invalid level");
    assert!(!run(&["decompress"], b"not zstd data", &out));
    assert_eq!(fs::read(&out).unwrap(), b"precious", "invalid magic");
    assert!(!run(&["decompress"], &corrupt, &out));
    assert!(fs::read(&out).unwrap() == b"precious", "truncated frame");

    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "leftover files");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn successful_commands_replace_the_destination() {
    let (dir, out) = setup("ok");
    let data = b"hello hello hello ".repeat(1000);
    assert!(run(&["compress", "3"], &data, &out));
    let frame = fs::read(&out).unwrap();
    assert!(run(&["decompress"], &frame, &out));
    assert!(fs::read(&out).unwrap() == data);
    // A new file, and one in the current directory given without a directory part, also work.
    assert!(run(&["compress", "3"], &data, &dir.join("new")));
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        // Links and permissions survive, and devices are written to directly.
        fs::set_permissions(&out, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("link");
        symlink("out", &link).unwrap();
        assert!(run(&["compress", "3"], &data, &link));
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read(&out).unwrap(), frame);
        assert_eq!(
            fs::metadata(&out).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(run(&["compress", "3"], &data, Path::new("/dev/null")));
        fs::set_permissions(&out, fs::Permissions::from_mode(0o400)).unwrap();
        // Permission bits do not stop a privileged user (such as root in a container).
        if fs::OpenOptions::new().write(true).open(&out).is_err() {
            assert!(!run(&["compress", "3"], b"new data", &out));
            assert_eq!(fs::read(&out).unwrap(), frame);
        }
    }
    fs::remove_dir_all(&dir).unwrap();
}

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_zstd_rs"))
}

#[test]
fn help_exits_successfully_and_errors_do_not() {
    for flag in ["--help", "-h"] {
        let out = bin().arg(flag).output().unwrap();
        assert!(out.status.success(), "{flag}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("Usage:"));
    }
    let out = bin().arg("--bogus").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Usage:"));
    assert!(!bin().output().unwrap().status.success());
}

/// A write that fails partway through must not leave a damaged destination behind.
#[cfg(unix)]
#[test]
fn file_to_file_write_failure_leaves_the_destination_untouched() {
    let (dir, out) = setup("file_write_failure");
    let input = dir.join("in.zst");
    let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 253) as u8).collect();
    fs::write(&input, zstd_rs::compress(&data, 3).unwrap()).unwrap();

    // Limit files to 1 block, and turn the resulting SIGXFSZ into an EFBIG write error.
    let status = Command::new("sh")
        .arg("-c")
        .arg(r#"ulimit -f 1 && trap '' XFSZ && exec "$0" decompress "$1" "$2""#)
        .arg(env!("CARGO_BIN_EXE_zstd_rs"))
        .arg(&input)
        .arg(&out)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success());
    assert_eq!(fs::read(&out).unwrap(), b"precious");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2, "leftover files");
    fs::remove_dir_all(&dir).unwrap();
}

/// With profiling, `-` still means stdin and stdout, and the summary does not mix into the data.
#[cfg(feature = "profiling")]
#[test]
fn profiled_runs_accept_stdin_and_stdout() {
    let (dir, _) = setup("profiled_stdio");
    let data = b"profile me ".repeat(5000);
    let run = |args: &[&str], input: &[u8]| {
        let mut child = bin()
            .arg("--profile-cpu")
            .arg(dir.join("p.svg"))
            .args(args)
            .current_dir(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(input);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{args:?}");
        out.stdout
    };
    let frame = run(&["compress", "3", "-", "-"], &data);
    assert_eq!(zstd_rs::decompress(&frame).unwrap(), data);
    assert_eq!(run(&["decompress", "-", "-"], &frame), data);
    assert!(!dir.join("-").exists());
    fs::remove_dir_all(&dir).unwrap();
}
