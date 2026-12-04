//! Predefined FSE distribution tables for sequence coding.
//!
//! These are the default FSE tables used when zstd uses "predefined" mode
//! for literal lengths, match lengths, and offsets.
//!
//! Source: <https://github.com/facebook/zstd/blob/dev/doc/zstd_compression_format.md>

/// Default normalized probabilities for literal lengths (accuracy_log = 6).
pub const LITERALS_LENGTH_DEFAULT_NORM: [i16; 36] = [
    4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1,
    -1, -1, -1, -1,
];
pub const LITERALS_LENGTH_DEFAULT_ACCURACY: u8 = 6;

/// Default normalized probabilities for match lengths (accuracy_log = 6).
pub const MATCH_LENGTH_DEFAULT_NORM: [i16; 53] = [
    1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
];
pub const MATCH_LENGTH_DEFAULT_ACCURACY: u8 = 6;

/// Default normalized probabilities for offsets (accuracy_log = 5).
pub const OFFSET_DEFAULT_NORM: [i16; 29] = [
    1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
];
pub const OFFSET_DEFAULT_ACCURACY: u8 = 5;

/// Literal length code extra-bits table.
/// Index = literal length code; value = (base, extra_bits).
pub const LITERALS_LENGTH_EXTRA: [(u32, u8); 36] = [
    (0, 0),
    (1, 0),
    (2, 0),
    (3, 0),
    (4, 0),
    (5, 0),
    (6, 0),
    (7, 0),
    (8, 0),
    (9, 0),
    (10, 0),
    (11, 0),
    (12, 0),
    (13, 0),
    (14, 0),
    (15, 0),
    (16, 1),
    (18, 1),
    (20, 1),
    (22, 1),
    (24, 2),
    (28, 2),
    (32, 3),
    (40, 3),
    (48, 4),
    (64, 6),
    (128, 7),
    (256, 8),
    (512, 9),
    (1024, 10),
    (2048, 11),
    (4096, 12),
    (8192, 13),
    (16384, 14),
    (32768, 15),
    (65536, 16),
];

/// Match length code extra-bits table.
/// Index = match length code; value = (base, extra_bits).
pub const MATCH_LENGTH_EXTRA: [(u32, u8); 53] = [
    (3, 0),
    (4, 0),
    (5, 0),
    (6, 0),
    (7, 0),
    (8, 0),
    (9, 0),
    (10, 0),
    (11, 0),
    (12, 0),
    (13, 0),
    (14, 0),
    (15, 0),
    (16, 0),
    (17, 0),
    (18, 0),
    (19, 0),
    (20, 0),
    (21, 0),
    (22, 0),
    (23, 0),
    (24, 0),
    (25, 0),
    (26, 0),
    (27, 0),
    (28, 0),
    (29, 0),
    (30, 0),
    (31, 0),
    (32, 0),
    (33, 0),
    (34, 0),
    (35, 1),
    (37, 1),
    (39, 1),
    (41, 1),
    (43, 2),
    (47, 2),
    (51, 3),
    (59, 3),
    (67, 4),
    (83, 4),
    (99, 5),
    (131, 7),
    (259, 8),
    (515, 9),
    (1027, 10),
    (2051, 11),
    (4099, 12),
    (8195, 13),
    (16387, 14),
    (32771, 15),
    (65539, 16),
];

// Offset codes need no table: code `n` has base `1 << n` and `n` extra bits (RFC 8878 §3.1.1.3.2.1.1).

#[cfg(test)]
mod tests {
    use super::*;

    /// A normalized distribution covers exactly `1 << accuracy_log` table cells, and a
    /// "less than 1" probability (`-1`) takes one cell.
    fn cells(norm: &[i16]) -> i32 {
        norm.iter()
            .map(|&p| if p == -1 { 1 } else { p as i32 })
            .sum()
    }

    #[test]
    fn default_distributions_fill_their_tables() {
        assert_eq!(
            cells(&LITERALS_LENGTH_DEFAULT_NORM),
            1 << LITERALS_LENGTH_DEFAULT_ACCURACY
        );
        assert_eq!(
            cells(&MATCH_LENGTH_DEFAULT_NORM),
            1 << MATCH_LENGTH_DEFAULT_ACCURACY
        );
        assert_eq!(cells(&OFFSET_DEFAULT_NORM), 1 << OFFSET_DEFAULT_ACCURACY);
        for norm in [
            &LITERALS_LENGTH_DEFAULT_NORM[..],
            &MATCH_LENGTH_DEFAULT_NORM[..],
            &OFFSET_DEFAULT_NORM[..],
        ] {
            assert!(norm.iter().all(|&p| p == -1 || p > 0));
        }
    }

    /// Each code's range ends where the next one starts, so every length has exactly one code.
    fn assert_contiguous(table: &[(u32, u8)], first: u32, last_end: u32) {
        assert_eq!(table[0].0, first);
        for pair in table.windows(2) {
            let (base, bits) = pair[0];
            assert_eq!(base + (1 << bits), pair[1].0, "after base {base}");
        }
        let (base, bits) = table[table.len() - 1];
        assert_eq!(base + (1 << bits), last_end);
    }

    #[test]
    fn length_codes_cover_every_length_once() {
        // RFC 8878 §3.1.1.3.2.1.1: literal lengths start at 0, match lengths at 3.
        assert_contiguous(&LITERALS_LENGTH_EXTRA, 0, 131_072);
        assert_contiguous(&MATCH_LENGTH_EXTRA, 3, 131_075);
        assert_eq!(LITERALS_LENGTH_EXTRA[25], (64, 6));
        assert_eq!(MATCH_LENGTH_EXTRA[43], (131, 7));
    }
}
