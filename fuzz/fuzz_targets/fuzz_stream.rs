#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use std::io::{self, Read, Write};
use zstd_rs::{
    CompressOptions, Decoder, DecompressOptions, Encoder, StreamDecoder, decompress,
};

const MAX_ROUNDTRIP_LEN: usize = 196_608;
const MAX_DECODE_OUTPUT: usize = 4 * 1024 * 1024;

#[derive(Debug, Arbitrary)]
struct StreamFuzzInput {
    mode: u8,
    raw_level: u8,
    window_log_off: u8,
    checksum: bool,
    ldm: bool,
    write_chunk: u16,
    read_chunk: u16,
    flush_every: u8,
    payload: Vec<u8>,
}

struct ChunkReader<'a> {
    data: &'a [u8],
    pos: usize,
    chunk: usize,
}

impl<'a> Read for ChunkReader<'a> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let rem = self.data.len() - self.pos;
        if rem == 0 {
            return Ok(0);
        }
        let n = rem.min(self.chunk).min(buf.len());
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn pick_level(raw: u8) -> i32 {
    let idx = (raw % 24) as i32;
    if idx < 5 {
        -(idx + 1) // -5..=-1
    } else {
        idx - 4 // 1..=19
    }
}

fuzz_target!(|input: StreamFuzzInput| {
    let read_chunk = (input.read_chunk as usize % 4096).max(1);

    if input.mode & 1 == 0 {
        // Untrusted chunked decode must never panic, OOM, or trigger UB.
        let mut dec = StreamDecoder::with_options(
            DecompressOptions::new()
                .max_window_log(20)
                .max_output_size(MAX_DECODE_OUTPUT),
        );
        let mut out_buf = [0u8; 512];
        let mut failed = false;
        for chunk in input.payload.chunks(read_chunk) {
            let mut pos = 0;
            while pos < chunk.len() || dec.pending_output_len() > 0 {
                match dec.decompress_chunk(&chunk[pos..], &mut out_buf) {
                    Ok(p) => {
                        pos += p.bytes_read;
                        if p.bytes_read == 0 && p.bytes_written == 0 {
                            break;
                        }
                    }
                    Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
            if failed {
                break;
            }
        }
        if !failed {
            let _ = dec.finish();
        }
        return;
    }

    // Round-trip streaming encode/decode with arbitrary chunking, flushes, window_log, and LDM.
    let slice = if input.payload.len() > MAX_ROUNDTRIP_LEN {
        &input.payload[..MAX_ROUNDTRIP_LEN]
    } else {
        &input.payload
    };
    let level = pick_level(input.raw_level);
    let window_log = 10 + (input.window_log_off as usize % 8); // 10..=17 (1 KiB..128 KiB)
    let write_chunk = (input.write_chunk as usize % 8192).max(1);
    let flush_every = (input.flush_every as usize % 8) + 1;

    let opts = CompressOptions::new()
        .level(level)
        .window_log(window_log)
        .content_checksum(input.checksum)
        .long_distance_matching(input.ldm);

    let mut enc = Encoder::with_options(Vec::new(), opts).expect("valid options");
    for (i, part) in slice.chunks(write_chunk).enumerate() {
        enc.write_all(part).expect("stream write must succeed");
        if input.flush_every != 0 && (i + 1) % flush_every == 0 {
            enc.flush().expect("stream flush must succeed");
        }
    }
    let compressed = enc.finish().expect("stream finish must succeed");

    let mut dec = Decoder::new(ChunkReader {
        data: &compressed,
        pos: 0,
        chunk: read_chunk,
    });
    let mut decoded = Vec::new();
    dec.read_to_end(&mut decoded)
        .expect("streaming decode must succeed");
    assert_eq!(decoded, slice, "streaming round-trip mismatch at level {level}");

    let oneshot = decompress(&compressed).expect("oneshot decompress must succeed");
    assert_eq!(oneshot, slice, "oneshot decode mismatch at level {level}");
});
