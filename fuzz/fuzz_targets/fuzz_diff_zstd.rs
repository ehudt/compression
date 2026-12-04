#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use std::io::Write;
use std::process::{Command, Stdio};
use zstd_rs::{compress, decompress};

#[derive(Debug, Arbitrary)]
struct DiffInput {
    raw_level: u8,
    data: Vec<u8>,
}

fn zstd_cli(args: &[&str], input: &[u8]) -> Vec<u8> {
    let mut child = Command::new("zstd")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("this target needs the `zstd` CLI in PATH");
    let mut stdin = child.stdin.take().unwrap();
    let output = std::thread::scope(|scope| {
        // If `zstd` rejects the input it may stop reading early; the exit status reports that.
        scope.spawn(move || drop(stdin.write_all(input)));
        child.wait_with_output().unwrap()
    });
    assert!(output.status.success(), "zstd {args:?} failed");
    output.stdout
}

fuzz_target!(|input: DiffInput| {
    let level = (input.raw_level % 19) as i32 + 1;
    let slice = if input.data.len() > 131_072 {
        &input.data[..131_072]
    } else {
        &input.data
    };

    // Direction 1: our compress -> reference zstd -d
    let ours = compress(slice, level).expect("our compress must succeed");
    let ref_decoded = zstd_cli(&["-d", "--stdout", "-q"], &ours);
    assert_eq!(
        ref_decoded, slice,
        "ours -> zstd -d mismatch at level {level}"
    );

    // Direction 2: reference zstd -> our decompress
    let level_flag = format!("-{level}");
    let ref_compressed = zstd_cli(&[&level_flag, "--stdout", "-q"], slice);
    let our_decoded = decompress(&ref_compressed)
        .expect("our decompress must decode valid reference zstd frame");
    assert_eq!(
        our_decoded, slice,
        "zstd -> ours mismatch at level {level}"
    );
});
