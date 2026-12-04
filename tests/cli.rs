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
