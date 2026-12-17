//! UTF-16 code-unit indexing helpers for parity with JavaScript string positions.
//!
//! `read_result`, `search_result`, and truncation cuts in the Node client count JavaScript
//! string indices (UTF-16 code units). Keeping the same unit in Rust guarantees that:
//! - a cut at `max_chars` never splits a surrogate pair (e.g. an emoji like `😀`),
//! - `read_result` at an offset inside a surrogate pair returns `Utf16Error::InsideCharacter`,
//! - a one-unit read starting on a surrogate pair returns the whole character and advances by 2,
//! - case-insensitive search on characters whose lowercase expands in length (e.g. `İ` -> `i\u{307}`)
//!   returns original UTF-16 offsets that work directly with `read_result`.

use std::fmt;

/// Error returned when a requested UTF-16 offset falls in the middle of a surrogate pair
/// (i.e. on the trailing UTF-16 code unit of a non-BMP scalar value).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Utf16Error {
    InsideCharacter { offset: usize },
}

impl fmt::Display for Utf16Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InsideCharacter { offset } => {
                write!(
                    f,
                    "offset {offset} is inside a character (middle of a surrogate pair)"
                )
            }
        }
    }
}

impl std::error::Error for Utf16Error {}

/// Total length of `text` measured in UTF-16 code units (identical to JS `String.prototype.length`).
pub fn utf16_len(text: &str) -> usize {
    if text.is_ascii() {
        return text.len();
    }
    text.chars().map(char::len_utf16).sum()
}

/// Converts a UTF-8 byte index on a char boundary into a UTF-16 code-unit offset.
#[cfg(test)]
pub fn byte_to_utf16_offset(text: &str, byte_offset: usize) -> usize {
    debug_assert!(text.is_char_boundary(byte_offset));
    utf16_len(&text[..byte_offset])
}

/// Converts a UTF-16 code-unit offset into a UTF-8 byte index.
///
/// - Offsets past the end clamp to `text.len()` (matching JS `slice` semantics).
/// - An offset landing on the trailing surrogate of a 2-unit character returns
///   `Err(Utf16Error::InsideCharacter)`.
pub fn utf16_to_byte_offset(text: &str, utf16_offset: usize) -> Result<usize, Utf16Error> {
    let prefix = utf16_offset.min(text.len());
    if text.as_bytes()[..prefix].is_ascii() {
        return Ok(prefix);
    }
    let mut units = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        if units == utf16_offset {
            return Ok(byte_idx);
        }
        let width = ch.len_utf16();
        if utf16_offset < units + width {
            return Err(Utf16Error::InsideCharacter {
                offset: utf16_offset,
            });
        }
        units += width;
    }
    Ok(text.len())
}

/// Result of slicing a string by UTF-16 offset and length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Utf16Slice<'a> {
    pub text: &'a str,
    pub start_utf16: usize,
    pub next_utf16: usize,
}

/// Cuts `text` to at most `max_units` UTF-16 code units without ever splitting a surrogate pair.
///
/// If a 2-unit character straddles `max_units`, it is excluded so the returned slice has
/// UTF-16 length `<= max_units` and ends on a clean scalar boundary.
pub fn truncate_utf16(text: &str, max_units: usize) -> Utf16Slice<'_> {
    let prefix = max_units.min(text.len());
    if text.as_bytes()[..prefix].is_ascii() {
        return Utf16Slice {
            text: &text[..prefix],
            start_utf16: 0,
            next_utf16: prefix,
        };
    }
    let mut units = 0usize;
    let mut end_byte = text.len();
    for (byte_idx, ch) in text.char_indices() {
        let width = ch.len_utf16();
        if units + width > max_units {
            end_byte = byte_idx;
            break;
        }
        units += width;
    }
    Utf16Slice {
        text: &text[..end_byte],
        start_utf16: 0,
        next_utf16: units,
    }
}

/// Reads up to `length_units` UTF-16 code units starting at `offset_units`.
///
/// Matches the Node client's `read_result` contract:
/// - Rejects `offset_units` if it lands inside a surrogate pair (`InsideCharacter`).
/// - If `length_units > 0` and the very first character at `offset_units` is a 2-unit character
///   with `length_units == 1`, includes that whole character so reading always makes forward
///   progress (e.g. `offset: 999, length: 1` on `😀` returns `"😀"` with `next_utf16: 1001`).
/// - Otherwise stops before any character that would cross `offset_units + length_units`.
pub fn slice_utf16(
    text: &str,
    offset_units: usize,
    length_units: usize,
) -> Result<Utf16Slice<'_>, Utf16Error> {
    let start_byte = utf16_to_byte_offset(text, offset_units)?;
    let tail = &text[start_byte..];
    if tail.is_empty() || length_units == 0 {
        return Ok(Utf16Slice {
            text: "",
            start_utf16: offset_units,
            next_utf16: offset_units,
        });
    }

    let prefix = length_units.min(tail.len());
    if tail.as_bytes()[..prefix].is_ascii() {
        return Ok(Utf16Slice {
            text: &tail[..prefix],
            start_utf16: offset_units,
            next_utf16: offset_units + prefix,
        });
    }
    let mut taken_units = 0usize;
    let mut end_byte = tail.len();
    for (byte_idx, ch) in tail.char_indices() {
        let width = ch.len_utf16();
        if taken_units > 0 && taken_units + width > length_units {
            end_byte = byte_idx;
            break;
        }
        taken_units += width;
        if taken_units >= length_units {
            end_byte = byte_idx + ch.len_utf8();
            break;
        }
    }

    Ok(Utf16Slice {
        text: &tail[..end_byte],
        start_utf16: offset_units,
        next_utf16: offset_units + taken_units,
    })
}

/// Finds all case-insensitive occurrences of `needle` in `haystack`, returning `(start, end)`
/// ranges measured in UTF-16 code units of the **original** `haystack`.
///
/// Safe for characters whose lowercase representation expands in UTF-16 length (such as Turkish
/// `İ` U+0130 -> `i\u{307}`), because every lowered character maps back to its originating
/// UTF-16 boundary in `haystack`.
pub fn find_case_insensitive_utf16(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    let lowered_needle: String = needle.chars().flat_map(char::to_lowercase).collect();
    if lowered_needle.is_empty() {
        return Vec::new();
    }

    // ASCII byte offsets are already original UTF-16 offsets. Avoid
    // allocating a pair of machine words for every byte of a log.
    if haystack.is_ascii() {
        return haystack
            .to_ascii_lowercase()
            .match_indices(&lowered_needle)
            .map(|(start, matched)| (start, start + matched.len()))
            .collect();
    }

    // Build lowered haystack alongside a byte-to-original-UTF-16 start/end table.
    let mut lowered = String::with_capacity(haystack.len());
    // For each byte in `lowered`, record (orig_start_utf16, orig_end_utf16) of the source char.
    let mut byte_map: Vec<(usize, usize)> = Vec::with_capacity(haystack.len());
    let mut utf16_pos = 0usize;

    for ch in haystack.chars() {
        let width = ch.len_utf16();
        let orig_start = utf16_pos;
        let orig_end = utf16_pos + width;
        for lower_ch in ch.to_lowercase() {
            let start_len = lowered.len();
            lowered.push(lower_ch);
            let added = lowered.len() - start_len;
            for _ in 0..added {
                byte_map.push((orig_start, orig_end));
            }
        }
        utf16_pos = orig_end;
    }

    let mut matches = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = lowered[search_from..].find(&lowered_needle) {
        let match_start = search_from + rel;
        let match_end = match_start + lowered_needle.len();
        let orig_start = byte_map[match_start].0;
        let orig_end = byte_map[match_end - 1].1;
        matches.push((orig_start, orig_end));
        // Advance past the current match without overlapping.
        search_from = match_end;
    }
    matches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_offsets_clamp_and_preserve_non_overlapping_matches() {
        assert_eq!(find_case_insensitive_utf16("AaAAa", "aA"), [(0, 2), (2, 4)]);
        assert_eq!(find_case_insensitive_utf16("ok K", "K"), [(1, 2), (3, 4)]);
        assert_eq!(utf16_to_byte_offset("abcd", usize::MAX), Ok(4));
        assert_eq!(truncate_utf16("abcd", usize::MAX).next_utf16, 4);
        assert_eq!(slice_utf16("abcd", 2, usize::MAX).unwrap().text, "cd");
    }

    #[test]
    fn mixed_text_offsets_match_standard_utf16_encoding() {
        for text in ["", "abc", "alpha😀é", "école", "漢字 end", "a😀b😀c"] {
            let encoded: Vec<_> = text.encode_utf16().collect();
            assert_eq!(utf16_len(text), encoded.len());
            for limit in 0..=encoded.len() {
                let cut = truncate_utf16(text, limit);
                match String::from_utf16(&encoded[..limit]) {
                    Ok(expected) => {
                        assert_eq!(utf16_to_byte_offset(text, limit), Ok(expected.len()));
                        assert_eq!(cut.text, expected);
                        assert_eq!(cut.next_utf16, limit);
                    }
                    Err(_) => {
                        assert_eq!(
                            utf16_to_byte_offset(text, limit),
                            Err(Utf16Error::InsideCharacter { offset: limit })
                        );
                        assert_eq!(cut.next_utf16, limit - 1);
                    }
                }
            }
        }
    }

    #[test]
    fn emoji_boundary_cut_and_read_match_node_client_tests() {
        // Exact fixture from client/test-offline.js lines 433-446:
        // `'a'.repeat(999) + '😀' + 'b'.repeat(10)` cut at max_chars = 1000.
        let sample = format!("{}{}{}", "a".repeat(999), "😀", "b".repeat(10));
        assert_eq!(utf16_len(&sample), 999 + 2 + 10);

        let cut = truncate_utf16(&sample, 1000);
        assert_eq!(cut.text, "a".repeat(999));
        assert_eq!(cut.next_utf16, 999);

        // One-unit read starting on a surrogate pair still returns the whole emoji and advances by 2.
        let one_char = slice_utf16(&sample, 999, 1).expect("offset 999 is on char boundary");
        assert_eq!(one_char.text, "😀");
        assert_eq!(one_char.next_utf16, 1001);

        // Offset 1000 lands on the trailing surrogate -> rejected with "inside a character".
        let inside = slice_utf16(&sample, 1000, 10).unwrap_err();
        assert_eq!(inside, Utf16Error::InsideCharacter { offset: 1000 });
        assert!(inside.to_string().contains("inside a character"));

        // Offset 1001 cleanly reads the trailing 'b's.
        let rest = slice_utf16(&sample, 1001, 10).expect("offset 1001 is after emoji");
        assert_eq!(rest.text, "b".repeat(10));
        assert_eq!(rest.next_utf16, 1011);
    }

    #[test]
    fn case_insensitive_search_preserves_utf16_offsets_across_expanding_case_and_emojis() {
        // Exact fixture from client/test-offline.js lines 518-526:
        // `'İ'.repeat(40) + ' ' + '😀'.repeat(60) + 'needle ' + 'z'.repeat(1200)`
        let tricky = format!(
            "{} {}needle {}",
            "İ".repeat(40),
            "😀".repeat(60),
            "z".repeat(1200)
        );
        // 'İ' is 1 UTF-16 unit, ' ' is 1, '😀' is 2 -> expected start = 40 + 1 + 120 = 161.
        let found = find_case_insensitive_utf16(&tricky, "NEEDLE");
        assert_eq!(found, vec![(161, 167)]);

        // Re-reading with a context window that starts inside an emoji snaps cleanly when clamped
        // or starts on an even emoji boundary.
        let context_start = 161usize.saturating_sub(20); // 141 = 41 + 50*2 (clean emoji boundary)
        let reread = slice_utf16(&tricky, context_start, 60).expect("valid UTF-16 boundary");
        assert!(reread.text.contains("needle"));
        assert_eq!(
            byte_to_utf16_offset(&tricky, tricky.find("needle").unwrap()),
            161
        );
    }
}
