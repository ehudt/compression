#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use std::io::Read;
use zstd_rs::fse::write_distribution_table;
use zstd_rs::huffman::{HuffmanTable, write_huffman_header};
use zstd_rs::tables::sequences::{
    LITERALS_LENGTH_DEFAULT_ACCURACY, LITERALS_LENGTH_DEFAULT_NORM, MATCH_LENGTH_DEFAULT_ACCURACY,
    MATCH_LENGTH_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY, OFFSET_DEFAULT_NORM,
};
use zstd_rs::{
    DICT_MAGIC, Decoder, DecompressOptions, Dictionary, compress_with_dict, decompress_with_dict,
    decompress_with_dict_and_limit,
};

const MAX_DICT_LEN: usize = 65_536;
const MAX_PAYLOAD_LEN: usize = 65_536;
const MAX_DECODE_OUTPUT: usize = 4 * 1024 * 1024;

#[derive(Debug, Arbitrary)]
struct DictFuzzInput {
    mode: u8,
    raw_level: u8,
    dict_id: u32,
    dict_bytes: Vec<u8>,
    payload: Vec<u8>,
}

fn pick_level(raw: u8) -> i32 {
    let idx = (raw % 24) as i32;
    if idx < 5 {
        -(idx + 1)
    } else {
        idx - 4
    }
}

fn build_formatted_dict(dict_id: u32, content: &[u8]) -> Option<Dictionary> {
    if content.len() < 8 {
        return None;
    }
    let mut freqs = [0u32; 256];
    for &b in content {
        freqs[b as usize] += 1;
    }
    freqs[b'A' as usize] = freqs[b'A' as usize].max(1);
    freqs[b'B' as usize] = freqs[b'B' as usize].max(1);

    let huff = HuffmanTable::from_frequencies(&freqs).ok()?;
    let huff_hdr = write_huffman_header(&huff)?;
    let of_hdr = write_distribution_table(&OFFSET_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY).ok()?;
    let ml_hdr =
        write_distribution_table(&MATCH_LENGTH_DEFAULT_NORM, MATCH_LENGTH_DEFAULT_ACCURACY).ok()?;
    let ll_hdr = write_distribution_table(
        &LITERALS_LENGTH_DEFAULT_NORM,
        LITERALS_LENGTH_DEFAULT_ACCURACY,
    )
    .ok()?;

    let mut raw = Vec::new();
    raw.extend_from_slice(&DICT_MAGIC.to_le_bytes());
    raw.extend_from_slice(&dict_id.max(1).to_le_bytes());
    raw.extend_from_slice(&huff_hdr);
    raw.extend_from_slice(&of_hdr);
    raw.extend_from_slice(&ml_hdr);
    raw.extend_from_slice(&ll_hdr);
    for r in [1u32, 4, 8] {
        raw.extend_from_slice(&r.to_le_bytes());
    }
    raw.extend_from_slice(content);
    Dictionary::from_formatted(&raw).ok()
}

fuzz_target!(|input: DictFuzzInput| {
    let dict_slice = if input.dict_bytes.len() > MAX_DICT_LEN {
        &input.dict_bytes[..MAX_DICT_LEN]
    } else {
        &input.dict_bytes
    };
    let payload = if input.payload.len() > MAX_PAYLOAD_LEN {
        &input.payload[..MAX_PAYLOAD_LEN]
    } else {
        &input.payload
    };

    match input.mode % 3 {
        0 => {
            // Untrusted dictionary parsing & untrusted frame decoding must never panic or OOM.
            let _ = Dictionary::from_formatted(dict_slice);
            if let Ok(dict) = Dictionary::parse(dict_slice) {
                let _ = decompress_with_dict_and_limit(payload, &dict, MAX_DECODE_OUTPUT);
            }
        }
        1 => {
            // Raw dictionary round-trip (one-shot + streaming).
            let dict = Dictionary::from_raw(dict_slice);
            let level = pick_level(input.raw_level);
            let compressed = compress_with_dict(payload, level, &dict).expect("raw dict compress");
            let decoded =
                decompress_with_dict(&compressed, &dict).expect("raw dict decompress");
            assert_eq!(decoded, payload);

            let mut dec = Decoder::with_options(
                &compressed[..],
                DecompressOptions::new().dictionary(dict),
            );
            let mut streamed = Vec::new();
            dec.read_to_end(&mut streamed)
                .expect("raw dict streaming decode");
            assert_eq!(streamed, payload);
        }
        _ => {
            // Formatted dictionary round-trip + arbitrary untrusted decode against it.
            let Some(dict) = build_formatted_dict(input.dict_id, dict_slice) else {
                return;
            };
            let level = pick_level(input.raw_level);
            let compressed =
                compress_with_dict(payload, level, &dict).expect("formatted dict compress");
            let decoded =
                decompress_with_dict(&compressed, &dict).expect("formatted dict decompress");
            assert_eq!(decoded, payload);

            // Also feed arbitrary untrusted payload bytes against this formatted dictionary.
            let _ = decompress_with_dict_and_limit(payload, &dict, MAX_DECODE_OUTPUT);
        }
    }
});
