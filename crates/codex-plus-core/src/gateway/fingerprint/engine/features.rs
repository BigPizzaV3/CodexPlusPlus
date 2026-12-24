// Adapted from Ikaleio/dubias (lmfpd v0.4.0, MIT License) — offline feature parsing.
//! Number parsing and the feature blocks (`fingerprint-core.js`, `positional.ts`).

const VALUE_MAX: u32 = 355;
pub(crate) use super::numeric::{hellinger_feature, ordered_block_feature, positional_features};

/// The value of an ASCII digit run, or `None` when it is outside 1..=355.
fn value(digits: &str) -> Option<u32> {
    let digits = digits.trim_start_matches('0');
    if digits.len() > 3 {
        return None;
    }
    let value = digits.bytes().fold(0, |value, digit| value * 10 + u32::from(digit - b'0'));
    (1..=VALUE_MAX).contains(&value).then_some(value)
}

/// Byte ranges of the ASCII digit runs in `text`.
fn digit_runs(text: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    let bytes = text.as_bytes();
    let mut i = 0;
    std::iter::from_fn(move || {
        while i < bytes.len() && !bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == bytes.len() {
            return None;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        Some((start, i))
    })
}

/// The numbers 1 to 355 of the longest run in a reply; Unicode letters between numbers split runs.
pub(in super::super) fn parse_numbers(text: &str) -> Vec<u32> {
    let mut best = Vec::new();
    let mut current = Vec::new();
    let mut previous_end = 0;
    for (start, end) in digit_runs(text) {
        if !current.is_empty() && text[previous_end..start].chars().any(char::is_alphabetic) {
            if current.len() > best.len() {
                best = std::mem::take(&mut current);
            } else {
                current.clear();
            }
        }
        if let Some(value) = value(&text[start..end]) {
            current.push(value);
        }
        previous_end = end;
    }
    if current.len() > best.len() { current } else { best }
}

/// Matches of `-?[0-9]+` whose value is below 1 or above 355.
pub(super) fn raw_out_of_range_count(text: &str) -> usize {
    let bytes = text.as_bytes();
    digit_runs(text)
        .filter(|&(start, end)| (start > 0 && bytes[start - 1] == b'-') || value(&text[start..end]).is_none())
        .count()
}

pub(super) fn minimum_numbers(expected: u64) -> u64 {
    80.max((expected as f64 * 0.55).ceil() as u64)
}

/// The part of an answer that enters the fingerprint: its first `expected` valid numbers.
pub(super) fn requested_numbers(numbers: &[u32], expected: u64) -> &[u32] {
    if expected > 0 && numbers.len() as u64 > expected { &numbers[..expected as usize] } else { numbers }
}
