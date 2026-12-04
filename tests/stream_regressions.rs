//! Regression tests for streaming, frame, and dictionary-boundary bugs found by the pre-release audit.
#![cfg(feature = "std")]

use std::io::{self, ErrorKind, Read, Write};
use zstd_rs::{
    CompressOptions, Compressor, Decoder, DecompressOptions, Decompressor, Dictionary, Encoder,
    StreamDecoder, ZstdError, compress, decompress, decompress_with_dict,
};

fn random_bytes(len: usize) -> Vec<u8> {
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

// ── M2: long-distance matching with workers ─────────────────────────────────

/// A repeat more than 8 MiB back must still be found when `workers > 1`.
#[test]
fn long_distance_matches_survive_multiple_workers() {
    const DISTANCE: usize = 8 * 1024 * 1024 + 4096;
    const REPEAT: usize = 512 * 1024;
    let mut data = random_bytes(DISTANCE);
    data.extend_from_within(..REPEAT);

    let options = CompressOptions::new()
        .level(1)
        .long_distance_matching(true)
        .workers(4);
    let limit = DISTANCE + REPEAT / 4;

    let one_shot = Compressor::new()
        .compress_with_options(&data, &options)
        .unwrap();
    assert!(decompress(&one_shot).unwrap() == data);

    let mut encoder = Encoder::with_options(Vec::new(), options).unwrap();
    encoder.write_all(&data).unwrap();
    let streamed = encoder.finish().unwrap();
    assert!(decompress(&streamed).unwrap() == data);

    assert!(
        one_shot.len() < limit && streamed.len() < limit,
        "repeat not found: one-shot {} bytes, streamed {} bytes, expected under {limit}",
        one_shot.len(),
        streamed.len()
    );
}

// ── M3: Encoder must not lose or duplicate output when the writer fails ─────

/// Accepts at most `max_write` bytes per call and fails every `fail_every`-th call.
struct Flaky {
    out: Vec<u8>,
    calls: usize,
    fail_every: usize,
    max_write: usize,
    kind: ErrorKind,
}

impl Flaky {
    fn new(fail_every: usize, max_write: usize, kind: ErrorKind) -> Self {
        Self {
            out: Vec::new(),
            calls: 0,
            fail_every,
            max_write,
            kind,
        }
    }

    fn tick(&mut self) -> io::Result<()> {
        self.calls += 1;
        if self.calls.is_multiple_of(self.fail_every) {
            return Err(self.kind.into());
        }
        Ok(())
    }
}

impl Write for Flaky {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tick()?;
        let n = buf.len().min(self.max_write);
        self.out.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tick()
    }
}

/// Repeat `op` until it stops failing with `kind`.
fn retry<T>(kind: ErrorKind, mut op: impl FnMut() -> io::Result<T>) -> T {
    for _ in 0..100_000 {
        match op() {
            Ok(value) => return value,
            Err(err) => assert_eq!(err.kind(), kind),
        }
    }
    panic!("writer never recovered");
}

#[test]
fn encoder_write_and_flush_can_be_retried_after_writer_errors() {
    let data = random_bytes(400_000);
    for kind in [ErrorKind::WouldBlock, ErrorKind::Interrupted] {
        for workers in [1, 2] {
            for (fail_every, max_write) in [(2, usize::MAX), (3, 10_000), (5, 777)] {
                let options = CompressOptions::new().level(1).workers(workers);
                let writer = Flaky::new(fail_every, max_write, kind);
                let mut encoder = Encoder::with_options(writer, options).unwrap();
                let mut pos = 0;
                while pos < data.len() {
                    let end = (pos + 50_000).min(data.len());
                    pos += retry(kind, || encoder.write(&data[pos..end]));
                    if pos.is_multiple_of(150_000) {
                        retry(kind, || encoder.flush());
                    }
                }
                retry(kind, || encoder.flush());
                encoder.get_mut().fail_every = usize::MAX;
                let writer = encoder.finish().unwrap();
                assert!(
                    decompress(&writer.out).as_deref() == Ok(&data[..]),
                    "{kind:?}, {workers} workers, fail every {fail_every}, max write {max_write}"
                );
            }
        }
    }
}

#[test]
fn try_finish_can_be_retried_after_writer_errors() {
    let data = random_bytes(400_000);
    for workers in [1, 2] {
        let options = CompressOptions::new().level(1).workers(workers);
        let writer = Flaky::new(2, 10_000, ErrorKind::WouldBlock);
        let mut encoder = Encoder::with_options(writer, options).unwrap();
        let mut pos = 0;
        while pos < data.len() {
            pos += retry(ErrorKind::WouldBlock, || encoder.write(&data[pos..]));
        }
        retry(ErrorKind::WouldBlock, || encoder.try_finish());
        assert!(encoder.write(b"more").is_err());
        encoder.get_mut().fail_every = usize::MAX;
        let writer = encoder.finish().unwrap();
        assert!(decompress(&writer.out).as_deref() == Ok(&data[..]));
    }
}

#[test]
fn auto_finish_after_writer_error_produces_valid_frame() {
    struct Shared<'a>(&'a mut Flaky);
    impl Write for Shared<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }

    let data = random_bytes(300_000);
    let mut writer = Flaky::new(2, 20_000, ErrorKind::WouldBlock);
    {
        let mut encoder = Encoder::new(Shared(&mut writer), 1).unwrap().auto_finish();
        let mut pos = 0;
        while pos < data.len() {
            pos += retry(ErrorKind::WouldBlock, || encoder.write(&data[pos..]));
        }
        encoder.get_mut().0.fail_every = usize::MAX;
    }
    assert!(decompress(&writer.out).as_deref() == Ok(&data[..]));
}

// ── M6: limits set on a Decompressor ────────────────────────────────────────

#[test]
fn decompress_with_options_keeps_decompressor_limits() {
    let frame = compress(&vec![0u8; 1 << 20], 3).unwrap();
    let defaults = DecompressOptions::new();

    let mut limited = Decompressor::new().with_max_output_size(1024);
    assert_eq!(
        limited
            .decompress_with_options(&frame, &defaults)
            .map(|out| out.len()),
        Err(ZstdError::SizeLimit(1 << 20))
    );
    // A looser limit in the options does not lift it; a stricter one still applies.
    let loose = DecompressOptions::new().max_output_size(1 << 30);
    assert!(limited.decompress_with_options(&frame, &loose).is_err());
    let strict = DecompressOptions::new().max_output_size(10);
    let small = compress(&[1u8; 100], 3).unwrap();
    assert!(limited.decompress_with_options(&small, &strict).is_err());
    assert!(limited.decompress_with_options(&small, &defaults).is_ok());

    let mut narrow = Decompressor::new().with_max_window_log(10);
    assert!(matches!(
        narrow.decompress_with_options(&frame, &defaults),
        Err(ZstdError::WindowTooLarge(_))
    ));
}

/// Options may still raise the default window limit on a decompressor with no limit of its own.
#[test]
fn decompress_options_can_raise_the_default_window_limit() {
    let options = CompressOptions::new().level(1).window_log(28);
    let frame = Compressor::new()
        .compress_with_options(b"wide window", &options)
        .unwrap();
    let raised = DecompressOptions::new().max_window_log(28);
    let out = Decompressor::new().decompress_with_options(&frame, &raised);
    assert_eq!(out.as_deref(), Ok(&b"wide window"[..]));
}

// ── L1: output decoded before an error must be delivered ────────────────────

#[test]
fn decoded_bytes_are_delivered_before_a_later_error() {
    let data = random_bytes(26_000);
    let valid = compress(&data, 3).unwrap();
    let mut trailing_garbage = valid.clone();
    trailing_garbage.extend_from_slice(&[0; 8]);
    let mut bad_checksum = valid;
    *bad_checksum.last_mut().unwrap() ^= 1;

    for wire in [trailing_garbage, bad_checksum] {
        for buf_len in [1000, 16_384, 26_000, 100_000] {
            // io::Read adapter.
            let mut decoder = Decoder::new(&wire[..]);
            let mut buf = vec![0u8; buf_len];
            let mut out = Vec::new();
            let err = loop {
                match decoder.read(&mut buf) {
                    Ok(0) => panic!("error was swallowed"),
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                    Err(err) => break err,
                }
            };
            assert_eq!(err.kind(), ErrorKind::InvalidData);
            assert!(out == data, "got {} of {} bytes", out.len(), data.len());
            assert!(decoder.read(&mut buf).is_err(), "decoder recovered");

            // Low-level decoder.
            let mut stream = StreamDecoder::new();
            let (mut pos, mut out) = (0, Vec::new());
            let err = loop {
                match stream.decompress_chunk(&wire[pos..], &mut buf) {
                    Ok(p) => {
                        assert!(p.bytes_read + p.bytes_written > 0, "error was swallowed");
                        pos += p.bytes_read;
                        out.extend_from_slice(&buf[..p.bytes_written]);
                    }
                    Err(err) => break err,
                }
            };
            assert!(matches!(
                err,
                ZstdError::InvalidMagic(0) | ZstdError::ChecksumMismatch { .. }
            ));
            assert!(out == data, "got {} of {} bytes", out.len(), data.len());
        }
    }
}

/// A caller that stops after consuming all input must still get the error from `finish`.
#[test]
fn finish_reports_an_error_deferred_by_delivered_output() {
    let mut wire = compress(b"payload", 3).unwrap();
    wire.extend_from_slice(&[0; 4]);
    let mut stream = StreamDecoder::new();
    let mut buf = [0u8; 64];
    let progress = stream.decompress_chunk(&wire, &mut buf).unwrap();
    assert_eq!(&buf[..progress.bytes_written], b"payload");
    assert!(!stream.is_at_frame_boundary());
    assert_eq!(stream.finish(), Err(ZstdError::InvalidMagic(0)));
    assert!(stream.finish().is_err());
    assert!(stream.decompress_chunk(&[], &mut buf).is_err());
}

/// Calling `finish` while decoded output is still buffered must not discard it.
#[test]
fn finish_with_pending_output_keeps_the_output() {
    let data: Vec<u8> = (0..2000u32).map(|i| (i % 251) as u8).collect();
    let wire = compress(&data, 3).unwrap();
    let mut stream = StreamDecoder::new();
    let mut buf = [0u8; 100];
    let progress = stream.decompress_chunk(&wire, &mut buf).unwrap();
    assert_eq!(progress.bytes_written, 100);
    assert_eq!(stream.pending_output_len(), 1900);

    let err = stream.finish().unwrap_err();
    assert!(matches!(err, ZstdError::InvalidParameter(_)), "{err:?}");
    assert_eq!(io::Error::from(err).kind(), ErrorKind::InvalidInput);

    let mut out = buf.to_vec();
    let mut in_pos = progress.bytes_read;
    loop {
        let progress = stream.decompress_chunk(&wire[in_pos..], &mut buf).unwrap();
        in_pos += progress.bytes_read;
        out.extend_from_slice(&buf[..progress.bytes_written]);
        if progress.bytes_written == 0 {
            break;
        }
    }
    assert_eq!(in_pos, wire.len());
    assert_eq!(out, data);
    assert_eq!(stream.finish(), Ok(()));
}

/// The same holds when the input was truncated: draining first, then `finish` reports the EOF.
#[test]
fn finish_with_pending_output_of_a_truncated_frame_reports_eof_after_drain() {
    let data = random_bytes(300_000);
    let mut wire = compress(&data, 1).unwrap();
    wire.truncate(wire.len() - 10);
    let mut stream = StreamDecoder::new();
    let mut buf = [0u8; 100];
    let progress = stream.decompress_chunk(&wire, &mut buf).unwrap();
    assert!(stream.pending_output_len() > 0);
    assert!(matches!(
        stream.finish(),
        Err(ZstdError::InvalidParameter(_))
    ));
    let mut out = buf[..progress.bytes_written].to_vec();
    let mut in_pos = progress.bytes_read;
    loop {
        let progress = stream.decompress_chunk(&wire[in_pos..], &mut buf).unwrap();
        in_pos += progress.bytes_read;
        out.extend_from_slice(&buf[..progress.bytes_written]);
        if progress.bytes_written == 0 {
            break;
        }
    }
    assert_eq!(in_pos, wire.len());
    assert!(!out.is_empty() && out.len() < data.len());
    assert_eq!(out[..], data[..out.len()]);
    assert_eq!(stream.finish(), Err(ZstdError::UnexpectedEof));
}

// ── L2: use from a thread-local destructor ──────────────────────────────────

/// Runs in a child process, because the failure mode is an abort.
#[test]
fn codec_works_in_thread_local_destructors() {
    const CHILD: &str = "ZSTD_RS_TLS_DESTRUCTOR_CHILD";

    struct UseOnDrop;
    impl Drop for UseOnDrop {
        fn drop(&mut self) {
            let frame = compress(b"from a destructor", 3).unwrap();
            assert_eq!(decompress(&frame).unwrap(), b"from a destructor");
            println!("destructor ran");
        }
    }
    thread_local!(static GUARD: UseOnDrop = const { UseOnDrop });

    if std::env::var_os(CHILD).is_some() {
        // Register the guard before and after the library's own thread-locals.
        for guard_first in [true, false] {
            std::thread::spawn(move || {
                if guard_first {
                    GUARD.with(|_| ());
                }
                decompress(&compress(b"x", 3).unwrap()).unwrap();
                GUARD.with(|_| ());
            })
            .join()
            .unwrap();
        }
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "codec_works_in_thread_local_destructors",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "child failed: {}", output.status);
    assert_eq!(stdout.matches("destructor ran").count(), 2, "{stdout}");
}

// ── L3: dictionary reachable while output so far <= Window_Size ─────────────

#[test]
fn dictionary_is_reachable_up_to_and_including_window_size() {
    let dict = Dictionary::from_raw(b"0123456789ABCDEFGHIJ");

    // 1 KiB window, `n` raw bytes, then one 3-byte match starting 10 bytes before the frame.
    let frame = |n: usize| {
        let mut f = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x00];
        for block in vec![b'x'; n].chunks(1024) {
            f.extend_from_slice(&((block.len() as u32) << 3).to_le_bytes()[..3]);
            f.extend_from_slice(block);
        }
        let offset_value = (n + 10 + 3) as u32;
        let code = offset_value.ilog2() as u8;
        // No literals; one sequence; all tables RLE: LL code 0, offset code, ML code 0.
        let mut body = vec![0x00, 1, 0x54, 0, code, 0];
        body.extend_from_slice(&offset_value.to_le_bytes()[..(code as usize + 1).div_ceil(8)]);
        f.extend_from_slice(&(((body.len() as u32) << 3) | 5).to_le_bytes()[..3]);
        f.extend_from_slice(&body);
        f
    };

    for n in [1000, 1023, 1024, 1025, 1100] {
        let wire = frame(n);
        let one_shot = decompress_with_dict(&wire, &dict);
        let options = DecompressOptions::new().dictionary(dict.clone());
        let mut streamed = Vec::new();
        let result = Decoder::with_options(&wire[..], options).read_to_end(&mut streamed);
        if n <= 1024 {
            let mut expected = vec![b'x'; n];
            expected.extend_from_slice(b"ABC");
            assert_eq!(one_shot.as_deref(), Ok(&expected[..]), "one-shot, n = {n}");
            assert!(result.is_ok(), "streaming, n = {n}: {result:?}");
            assert!(streamed == expected, "streaming, n = {n}");
        } else {
            assert!(one_shot.is_err(), "one-shot accepted n = {n}");
            assert!(result.is_err(), "streaming accepted n = {n}");
        }
    }
}

/// A dictionary repeat offset must not be used once the frame has moved past the window.
#[test]
fn dictionary_repeat_offset_is_not_used_past_the_window() {
    use zstd_rs::fse::write_distribution_table;
    use zstd_rs::huffman::{HuffmanTable, write_huffman_header};
    use zstd_rs::tables::sequences::*;

    let content = random_bytes(2048);
    let huffman = HuffmanTable::from_frequencies(&[1u32; 64]).unwrap();
    let mut bytes = zstd_rs::dict::DICT_MAGIC.to_le_bytes().to_vec();
    bytes.extend_from_slice(&7u32.to_le_bytes());
    bytes.extend_from_slice(&write_huffman_header(&huffman).unwrap());
    for (norm, log) in [
        (&OFFSET_DEFAULT_NORM[..], OFFSET_DEFAULT_ACCURACY),
        (
            &MATCH_LENGTH_DEFAULT_NORM[..],
            MATCH_LENGTH_DEFAULT_ACCURACY,
        ),
        (
            &LITERALS_LENGTH_DEFAULT_NORM[..],
            LITERALS_LENGTH_DEFAULT_ACCURACY,
        ),
    ] {
        bytes.extend_from_slice(&write_distribution_table(norm, log).unwrap());
    }
    for offset in [2048u32, 4, 8] {
        bytes.extend_from_slice(&offset.to_le_bytes());
    }
    bytes.extend_from_slice(&content);
    let dict = Dictionary::from_formatted(&bytes).unwrap();

    let mut payload = vec![b'A'; 1024];
    payload.push(!content[1024]);
    payload.extend_from_slice(&content[1025..1300]);
    for level in (1..=22).chain(-5..=-1) {
        let options = CompressOptions::new()
            .level(level)
            .window_log(10)
            .dictionary(dict.clone());
        let frame = Compressor::new()
            .compress_with_options(&payload, &options)
            .unwrap();
        let decoded = decompress_with_dict(&frame, &dict);
        assert!(
            decoded.as_deref() == Ok(&payload[..]),
            "one-shot level {level}"
        );
        let mut encoder = Encoder::with_options(Vec::new(), options).unwrap();
        encoder.write_all(&payload).unwrap();
        let decoded = decompress_with_dict(&encoder.finish().unwrap(), &dict);
        assert!(
            decoded.as_deref() == Ok(&payload[..]),
            "streaming level {level}"
        );
    }
}
