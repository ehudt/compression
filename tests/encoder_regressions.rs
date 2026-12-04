#![cfg(feature = "std")]
//! Regression tests for encoder bugs found by the pre-release audit (`docs/pre-release-audit.md`).

use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};

use zstd_rs::encoder::lz77::{
    Event, MatchConfig, MatchFinder, ParseSink, parse, parse_ranges, parse_ranges_with_rep,
};
use zstd_rs::fse::write_distribution_table;
use zstd_rs::huffman::{HuffmanTable, write_huffman_header};
use zstd_rs::tables::sequences::{
    LITERALS_LENGTH_DEFAULT_ACCURACY, LITERALS_LENGTH_DEFAULT_NORM, MATCH_LENGTH_DEFAULT_ACCURACY,
    MATCH_LENGTH_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY, OFFSET_DEFAULT_NORM,
};
use zstd_rs::{CompressOptions, Compressor, Dictionary, Encoder, decompress, decompress_with_dict};

/// Deterministic xorshift generator, so every failure reproduces from its seed.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    fn next(&mut self) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 33) as usize
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

// ── C1: streaming with the binary-tree match finders (levels 13-22) ──────────

#[test]
fn flushed_streams_round_trip_at_binary_tree_levels() {
    let mut failures = Vec::new();
    for level in 13..=22 {
        for seed in [4, 13, 40, 50, 66, 71] {
            let mut rng = Rng::new(seed);
            let data: Vec<u8> = (0..6000).map(|_| b'0' + (rng.next() % 2) as u8).collect();
            let options = CompressOptions::new().level(level).window_log(17);
            let mut encoder = Encoder::with_options(Vec::new(), options).unwrap();
            for record in data.chunks(20) {
                encoder.write_all(record).unwrap();
                encoder.flush().unwrap();
            }
            let frame = encoder.finish().unwrap();
            if decompress(&frame).ok().as_deref() != Some(&data[..]) {
                failures.push((level, seed));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "corrupt (level, seed) pairs: {failures:?}"
    );
}

#[test]
fn unflushed_streams_round_trip_at_optimal_levels() {
    let mut failures = Vec::new();
    for (level, seed) in [(17, 12), (19, 1), (22, 12)] {
        // Two short phrases in random order: long ties across the 128 KiB block boundary.
        let mut rng = Rng::new(seed);
        let phrases: Vec<Vec<u8>> = (0..2)
            .map(|_| {
                let len = 2 + rng.next() % 4;
                (0..len).map(|_| b'0' + (rng.next() % 3) as u8).collect()
            })
            .collect();
        let mut data = Vec::new();
        while data.len() < 300_000 {
            data.extend_from_slice(&phrases[rng.next() % 2]);
        }
        let mut encoder = Encoder::new(Vec::new(), level).unwrap();
        encoder.write_all(&data).unwrap();
        let frame = encoder.finish().unwrap();
        if decompress(&frame).ok().as_deref() != Some(&data[..]) {
            failures.push((level, seed));
        }
    }
    assert!(
        failures.is_empty(),
        "corrupt (level, seed) pairs: {failures:?}"
    );
}

// ── H1: debug builds must report bad encoder output, not repair it ───────────

#[cfg(debug_assertions)]
#[test]
fn debug_builds_panic_on_sequences_that_do_not_reconstruct_the_input() {
    use zstd_rs::encoder::block::{EncoderFseTables, encode_block};

    // Build the binary tree over one buffer, then encode a different one with it. The stale tree
    // is not sorted for the new bytes, so the finder reports matches that do not exist.
    let panicked = (1..200).any(|seed| {
        let mut rng = Rng::new(seed);
        let mut text =
            |len: usize| -> Vec<u8> { (0..len).map(|_| b'0' + (rng.next() % 2) as u8).collect() };
        let (first, second) = (text(4000), text(4000));
        let mut finder = MatchFinder::new_for_size(&MatchConfig::for_level(13), 4000);
        for pos in 0..2000 {
            finder.find_match(&first, pos);
        }
        catch_unwind(AssertUnwindSafe(|| {
            let fse = EncoderFseTables::default();
            encode_block(
                &second,
                2000,
                4000,
                &mut finder,
                [1, 4, 8],
                true,
                &fse,
                None,
            )
            .is_ok()
        }))
        .is_err()
    });
    assert!(panicked, "invalid sequences were silently replaced");
}

// ── H2: safe functions must not read out of bounds ───────────────────────────

/// One level per match-finding strategy, including both row widths.
const STRATEGY_LEVELS: [i32; 10] = [-3, 1, 3, 5, 6, 8, 10, 13, 16, 19];

struct NullSink;

impl ParseSink for NullSink {
    fn literals(&mut self, _: usize, _: usize) {}
    fn matched(&mut self, _: usize, _: usize, _: usize) {}
}

fn sample_text() -> Vec<u8> {
    (0..5000u32).map(|i| ((i % 97) * 3) as u8).collect()
}

/// `for_level(level)` plus a variant that takes the generic (`min_match != 5`) code paths.
fn configs(level: i32) -> [MatchConfig; 2] {
    let cfg = MatchConfig::for_level(level);
    let mut generic = cfg.clone();
    generic.min_match = 4;
    [cfg, generic]
}

#[test]
fn find_match_and_skip_accept_any_position() {
    let data = sample_text();
    for level in STRATEGY_LEVELS {
        for cfg in configs(level) {
            let mut finder = MatchFinder::new_for_size(&cfg, data.len());
            for back in 0..12 {
                for pos in [
                    usize::MAX - back,
                    data.len() + back,
                    data.len() - back.min(3),
                ] {
                    assert!(finder.find_match(&data, pos).is_none());
                    finder.skip(&data, pos, 50);
                    finder.skip(&data, pos, usize::MAX);
                }
            }
            assert!(finder.find_match(&[], 0).is_none());
        }
    }
}

#[test]
fn parse_ranges_rejects_invalid_ranges() {
    let data = sample_text();
    let len = data.len();
    for level in STRATEGY_LEVELS {
        for (start, end) in [
            (usize::MAX - 3, len),
            (usize::MAX - 8, len),
            (len, len - 1),
            (0, len + 1),
            (0, usize::MAX),
        ] {
            for ldm in [false, true] {
                let mut finder = MatchFinder::new_for_size(&MatchConfig::for_level(level), len);
                finder.set_ldm(ldm, len);
                let result = catch_unwind(AssertUnwindSafe(|| {
                    parse_ranges(&data, start, end, &mut finder, NullSink);
                }));
                let panic = result.expect_err("invalid range must be rejected");
                let message = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .unwrap_or_default();
                assert!(
                    message.contains("invalid block range"),
                    "level {level}, {start}..{end}: {message}"
                );
            }
        }
    }
}

#[test]
fn parse_ranges_with_rep_and_load_dict_prefix_accept_any_value() {
    let data = sample_text();
    for level in STRATEGY_LEVELS {
        for cfg in configs(level) {
            for rep in [[0, 0, 0], [4000, 9000, usize::MAX], [usize::MAX; 3]] {
                let mut finder = MatchFinder::new_for_size(&cfg, data.len());
                finder.load_dict_prefix(&data, usize::MAX);
                parse_ranges_with_rep(&data, 10, data.len(), &mut finder, rep, NullSink);
                finder.shift_positions(usize::MAX);
                // Reusing the finder with a shorter buffer must stay in bounds too.
                parse_ranges_with_rep(&data[..40], 0, 40, &mut finder, rep, NullSink);
            }
        }
    }
}

type ConfigEdit = fn(&mut MatchConfig);

#[test]
fn hostile_match_configs_still_parse_correctly() {
    let data = sample_text();
    let edits: [(&str, ConfigEdit); 12] = [
        ("hash_log 0", |c| c.hash_log = 0),
        ("chain_log 0", |c| c.chain_log = 0),
        ("both logs 1", |c| (c.hash_log, c.chain_log) = (1, 1)),
        ("huge table logs", |c| {
            (c.hash_log, c.chain_log) = (usize::MAX, usize::MAX)
        }),
        ("search_log 0", |c| c.search_log = 0),
        ("huge search_log", |c| c.search_log = usize::MAX),
        ("window_log 0", |c| c.window_log = 0),
        ("huge window_log", |c| c.window_log = usize::MAX),
        ("min_match 0", |c| c.min_match = 0),
        ("huge min_match", |c| c.min_match = usize::MAX),
        ("max_match 0", |c| c.max_match = 0),
        ("huge lengths", |c| {
            (c.target_length, c.max_match) = (usize::MAX, usize::MAX)
        }),
    ];
    for level in STRATEGY_LEVELS {
        for (name, edit) in edits {
            for mut cfg in configs(level) {
                edit(&mut cfg);
                let mut out = Vec::new();
                for event in parse(&data, &cfg) {
                    match event {
                        Event::Literals(start, end) => out.extend_from_slice(&data[start..end]),
                        Event::Match { offset, length, .. } => {
                            for _ in 0..length {
                                out.push(out[out.len() - offset]);
                            }
                        }
                    }
                }
                assert!(out == data, "level {level}, {name}: parse is wrong");
            }
        }
    }
}

// ── M4: dictionary repeat offsets larger than the window ─────────────────────

fn formatted_dict(rep: [u32; 3], content: &[u8]) -> Dictionary {
    // The literals table only has to be valid, so describe a small alphabet.
    let mut freqs = [0u32; 256];
    (freqs[b' ' as usize], freqs[b'e' as usize]) = (1, 1);
    let huffman = HuffmanTable::from_frequencies(&freqs).unwrap();
    let mut out = 0xEC30_A437u32.to_le_bytes().to_vec();
    out.extend_from_slice(&7u32.to_le_bytes());
    out.extend_from_slice(&write_huffman_header(&huffman).unwrap());
    for (norm, accuracy) in [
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
        out.extend_from_slice(&write_distribution_table(norm, accuracy).unwrap());
    }
    for r in rep {
        out.extend_from_slice(&r.to_le_bytes());
    }
    out.extend_from_slice(content);
    Dictionary::from_formatted(&out).unwrap()
}

#[test]
fn dictionary_repeat_offsets_beyond_the_window_are_not_used() {
    let mut rng = Rng::new(1);
    let content = rng.bytes(20_000);
    let mut failures = Vec::new();

    // One-shot: the only repetition is at distance 5000, outside the 1 KiB window.
    let far = formatted_dict([5000; 3], &content);
    let mut data = rng.bytes(6000);
    data.extend_from_within(1000..4000);
    // Streaming with a flush: distance 1500, still inside the encoder's retained history.
    let near = formatted_dict([1500; 3], &content);
    let mut stream_data = rng.bytes(1600);
    stream_data.extend_from_within(100..400);

    for level in (-5..=22).filter(|&l| l != 0) {
        let options = CompressOptions::new().level(level).window_log(10);
        let frame = Compressor::new()
            .compress_with_options(&data, &options.clone().dictionary(far.clone()))
            .unwrap();
        if decompress_with_dict(&frame, &far).ok().as_deref() != Some(&data[..]) {
            failures.push((level, "one-shot"));
        }

        let options = options.dictionary(near.clone());
        let mut encoder = Encoder::with_options(Vec::new(), options).unwrap();
        encoder.write_all(&stream_data[..1000]).unwrap();
        encoder.flush().unwrap();
        encoder.write_all(&stream_data[1000..]).unwrap();
        let frame = encoder.finish().unwrap();
        if decompress_with_dict(&frame, &near).ok().as_deref() != Some(&stream_data[..]) {
            failures.push((level, "streaming"));
        }
    }
    assert!(failures.is_empty(), "corrupt: {failures:?}");
}
