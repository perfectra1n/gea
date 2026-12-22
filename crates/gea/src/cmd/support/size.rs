//! Byte sizes, in and out.
//!
//! Sizes — package files, blob limits — are `int64` bytes on the wire and nobody types
//! `10737418240`. This module is the two directions of that: [`human`] for reading and [`parse`]
//! for writing.
//!
//! # `-1` is unlimited
//!
//! Gitea spells "no limit" as `-1`, and a rule with limit `-1` is the normal way to *exempt*
//! a group from a default. Rendering that as `-1 B` — or, worse, as `18.4 EiB` after an unsigned
//! cast — is the single most confusing thing this module could do, so [`human`] special-cases it
//! and [`parse`] accepts both `-1` and the word `unlimited`.
//!
//! # Binary units, labelled as such
//!
//! `1 KiB` is 1024 bytes and `1 kB` is 1000. Gitea's web UI shows binary units, so that is
//! what [`human`] prints — and it prints `KiB`, not `KB`, because a size labelled ambiguously is
//! how a 7% error creeps into a capacity plan. [`parse`] accepts either spelling and treats a
//! bare `K`/`M`/`G` as binary, which is what someone typing `--limit 10G` at a shell means.

use crate::cmd::support::usage;
use gitea_core::error::Result;

/// "no limit", as Gitea spells it.
pub const UNLIMITED: i64 = -1;

/// The binary units above bytes, smallest first; unit `i` is `1024^(i + 1)` bytes.
const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];

/// More decimal places than this in a typed size is not a size anyone means, and keeps the
/// arithmetic below inside `u128`.
const MAX_DECIMALS: usize = 20;

/// The count of a smaller unit [`human`] prints, exactly, rather than approximate in a larger
/// one: four digits at most (`1025 B`, `1023 KiB`), where `734213 B` or `500000 KiB` would not
/// be read at a glance.
const EXACT_UP_TO: u128 = 10_000;

/// The bytes in unit `i` of [`UNITS`].
fn unit_bytes(i: usize) -> u128 {
    1u128 << (10 * (i + 1))
}

/// A byte count for a human: `1.5 GiB`, `912 B`, `unlimited`, `~10.4 GiB`.
///
/// Exact when it can be, and readable: a whole number of the largest unit that fits, or a whole
/// number of tenths of it, or a whole number of a smaller unit (bytes included) of four digits
/// at most ([`EXACT_UP_TO`]), prints as such and [`parse`] reads it back to the same bytes.
/// Anything else is rounded to a tenth of the largest unit that fits and marked `~`, because `10 GiB` for 10.4 GiB reads back 400 MiB smaller; [`parse`] refuses
/// the mark rather than take an approximation for the real size. Integer arithmetic
/// throughout, so no size is off by what a float could not hold.
pub fn human(bytes: i64) -> String {
    if bytes == UNLIMITED {
        return "unlimited".to_owned();
    }
    // Any other negative is not something Gitea documents. Printing it rather than clamping
    // keeps the surprise visible instead of turning it into a plausible-looking number.
    let Ok(b) = u128::try_from(bytes) else {
        return format!("{bytes} B");
    };
    if b < 1024 {
        return format!("{bytes} B");
    }
    let mut i = (0..UNITS.len()).rev().find(|&i| b >= unit_bytes(i)).unwrap_or(0);
    loop {
        let unit = unit_bytes(i);
        if b % unit == 0 {
            return format!("{} {}", b / unit, UNITS[i]);
        }
        if b * 10 % unit == 0 {
            let tenths = b * 10 / unit;
            return format!("{}.{} {}", tenths / 10, tenths % 10, UNITS[i]);
        }
        // Exact in a smaller unit, while that count stays readable, before approximate here.
        if let Some(j) =
            (0..i).rev().find(|&j| b % unit_bytes(j) == 0 && b / unit_bytes(j) < EXACT_UP_TO)
        {
            return format!("{} {}", b / unit_bytes(j), UNITS[j]);
        }
        // And bytes, the smallest unit of all, which every size is a whole number of.
        if b < EXACT_UP_TO {
            return format!("{bytes} B");
        }
        let tenths = (b * 20 + unit) / (2 * unit);
        // `1048575` rounds to 1024.0 KiB, which is a mebibyte and is said as one.
        if tenths >= 10_240 && i + 1 < UNITS.len() {
            i += 1;
            continue;
        }
        return format!("~{}.{} {}", tenths / 10, tenths % 10, UNITS[i]);
    }
}

/// A size a user typed: `10GiB`, `500 MB`, `1024`, `-1`, `unlimited`.
///
/// A bare number is bytes, matching the API. That is safe here in a way it is not for durations:
/// the API's unit *is* bytes and there is no plausible second reading. Read exactly, in
/// integers: a fraction of a unit rounds to the nearest byte, and a size `i64` cannot hold, or a
/// non-zero one that rounds to no bytes at all, is refused rather than clamped or zeroed.
pub fn parse(input: &str) -> Result<i64> {
    let text = input.trim();
    let lower = text.to_ascii_lowercase();
    if matches!(lower.as_str(), "unlimited" | "none" | "-1" | "inf" | "infinite") {
        return Ok(UNLIMITED);
    }
    if text.starts_with('~') {
        return Err(usage(format!(
            "{input:?} starts with `~`, which marks a size as approximate; write the exact size, \
             in bytes (1048576) or a unit (512MiB, 10G)"
        )));
    }
    let digits = text.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(text.len());
    let number = &text[..digits];
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if whole.is_empty() && fraction.is_empty()
        || fraction.contains('.')
        || fraction.len() > MAX_DECIMALS
    {
        return Err(bad(input));
    }
    let suffix = text[digits..].trim().to_ascii_lowercase();
    let unit: u128 = match suffix.as_str() {
        "" | "b" => 1,
        // `kb` is accepted as binary rather than decimal on purpose: someone typing `--limit
        // 10GB` at a shell means the same thing they mean by `10G`, and a 7% surprise in a quota
        // is worse than a pedantic unit.
        "k" | "kb" | "kib" => unit_bytes(0),
        "m" | "mb" | "mib" => unit_bytes(1),
        "g" | "gb" | "gib" => unit_bytes(2),
        "t" | "tb" | "tib" => unit_bytes(3),
        "p" | "pb" | "pib" => unit_bytes(4),
        _ => return Err(bad(input)),
    };
    // Digits only, so a whole part that does not parse is one too large for `u128`.
    let whole: u128 =
        if whole.is_empty() { 0 } else { whole.parse().map_err(|_| too_large(input))? };
    let (numerator, scale) = if fraction.is_empty() {
        (0, 1)
    } else {
        (fraction.parse::<u128>().map_err(|_| bad(input))?, 10u128.pow(fraction.len() as u32))
    };
    // Half a byte rounds up; `numerator < scale <= 10^20` and `unit <= 2^50`, so no overflow.
    let part = (numerator * unit * 2 + scale) / (2 * scale);
    let bytes = whole.checked_mul(unit).and_then(|w| w.checked_add(part));
    let bytes = bytes.and_then(|b| i64::try_from(b).ok()).ok_or_else(|| too_large(input))?;
    if bytes == 0 && (whole > 0 || numerator > 0) {
        return Err(usage(format!(
            "{input:?} is less than one byte; write a size of at least 1, or 0 for none"
        )));
    }
    Ok(bytes)
}

fn too_large(input: &str) -> gitea_core::Error {
    usage(format!("{input:?} is larger than the largest size Gitea can store, 8 EiB"))
}

fn bad(input: &str) -> gitea_core::Error {
    usage(format!(
        "{input:?} is not a size; write bytes (1048576) or a unit (512MiB, 10G, 1.5TiB), or \
         `unlimited` / -1 for no limit"
    ))
}

/// `used / limit` as a percentage, or `None` when there is no limit to be a fraction of.
pub fn percent(used: i64, limit: i64) -> Option<f64> {
    if limit <= 0 {
        return None;
    }
    Some(used as f64 / limit as f64 * 100.0)
}

/// A short usage bar, for the terminal view: `[####------]  42%`.
pub fn bar(used: i64, limit: i64, width: usize) -> String {
    match percent(used, limit) {
        None => "unlimited".to_owned(),
        Some(pct) => {
            let filled = ((pct / 100.0) * width as f64).round().clamp(0.0, width as f64) as usize;
            format!(
                "[{}{}] {pct:>3.0}%",
                "#".repeat(filled),
                "-".repeat(width.saturating_sub(filled))
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents — the one the task singles out: rendering Gitea's `-1` as a size.
    /// Cast to unsigned it becomes 16 EiB, which looks like a real, generous quota; printed
    /// literally it is `-1 B`, which looks like a bug. Neither tells the truth.
    #[test]
    fn minus_one_is_unlimited_not_a_size() {
        assert_eq!(human(UNLIMITED), "unlimited");
        assert_eq!(parse("-1").unwrap(), UNLIMITED);
        assert_eq!(parse("unlimited").unwrap(), UNLIMITED);
        assert_eq!(parse("none").unwrap(), UNLIMITED);
        assert_eq!(percent(1_000, UNLIMITED), None);
        assert_eq!(bar(1_000, UNLIMITED, 10), "unlimited");
    }

    #[test]
    fn sizes_render_in_binary_units_labelled_as_binary() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(912), "912 B");
        assert_eq!(human(1_024), "1 KiB");
        assert_eq!(human(1_536), "1.5 KiB");
        // Exact in a smaller unit before approximate in the larger one.
        assert_eq!(human(1_049_600), "1025 KiB");
        // Bytes are a unit too: 1025 of them are exactly that.
        assert_eq!(human(1_025), "1025 B");
        assert_eq!(human(1_047_552), "1023 KiB");
        // Exact only while the count is four digits at most; beyond, approximate and readable.
        assert_eq!(human(734_213), "~717.0 KiB");
        assert_eq!(human(512_000_000), "~488.3 MiB");
        assert_eq!(parse("1025 KiB").unwrap(), 1_049_600);
        assert_eq!(human(10 * 1_024), "10 KiB");
        assert_eq!(human(1_610_612_736), "1.5 GiB");
        // KiB rather than KB, because a mislabelled unit is a 2.4% error per level and nobody
        // notices until a capacity plan is 7% wrong.
        assert!(!human(1_024).contains("KB"));
    }

    #[test]
    fn units_are_accepted_in_every_spelling_someone_types() {
        assert_eq!(parse("1024").unwrap(), 1_024);
        assert_eq!(parse("1KiB").unwrap(), 1_024);
        assert_eq!(parse("1kb").unwrap(), 1_024);
        assert_eq!(parse("1K").unwrap(), 1_024);
        assert_eq!(parse("512MiB").unwrap(), 536_870_912);
        assert_eq!(parse("10G").unwrap(), 10_737_418_240);
        assert_eq!(parse("1.5TiB").unwrap(), 1_649_267_441_664);
        assert_eq!(parse(" 500 MB ").unwrap(), 524_288_000);
    }

    #[test]
    fn malformed_sizes_are_usage_errors_that_name_the_forms() {
        for input in ["", "big", "10 quatloos", "-5G", "1.2.3M"] {
            let e = parse(input).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{input:?}");
            assert!(e.to_string().contains("unlimited"), "{input:?}: {e}");
        }
    }

    /// Bug this prevents: every formatted size failing to parse back, which would make
    /// `gea quota rules list --json limit` unusable as input to `gea quota rules edit`.
    #[test]
    fn round_numbers_round_trip_through_both_directions() {
        for bytes in [0i64, 1_024, 536_870_912, 10_737_418_240] {
            let text = human(bytes);
            assert_eq!(parse(&text).unwrap(), bytes, "{text:?}");
        }
    }

    /// Bug this prevents: a whole number of bytes going through `f64`, which has 53 bits, so
    /// a large exact size came back as a neighbour; a size past `i64` clamped to the maximum
    /// instead of being refused; and a tiny non-zero size rounding to zero bytes.
    #[test]
    fn sizes_parse_exactly_and_refuse_what_they_cannot_hold() {
        assert_eq!(parse("9007199254740993").unwrap(), 9_007_199_254_740_993);
        assert_eq!(parse("9223372036854775807").unwrap(), i64::MAX);
        assert_eq!(parse("8191P").unwrap(), 8_191 * (1 << 50));
        assert_eq!(parse("0.5K").unwrap(), 512);
        assert_eq!(parse("10.4G").unwrap(), 11_166_914_970);
        for input in ["8192P", "9223372036854775808", "0.0001K", "1e3", ".", "~10.4 GiB"] {
            let e = parse(input).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{input:?}");
        }
        let e = parse("9".repeat(60).as_str()).unwrap_err().to_string();
        assert!(e.contains("larger than the largest size"), "{e}");
        for approximate in ["~10.4 GiB", "~5", "~"] {
            let e = parse(approximate).unwrap_err().to_string();
            assert!(e.contains("approximate") && !e.contains("as gea prints"), "{e}");
        }
        assert_eq!(parse("0").unwrap(), 0);
        assert_eq!(parse("0.0K").unwrap(), 0);
    }

    /// Bug this prevents: `10.4 GiB` printed as `10 GiB`, which reads back 400 MiB smaller,
    /// and 1048575 bytes printed as `1024 KiB`. An exact size prints exactly and parses back to
    /// itself; one that is not is marked `~`, and parsing refuses it rather than guess.
    #[test]
    fn a_printed_size_is_exact_or_says_it_is_not() {
        assert_eq!(human(11_166_914_970), "~10.4 GiB");
        assert_eq!(human(1_048_575), "~1.0 MiB");
        assert_eq!(human(1_048_577), "~1.0 MiB");
        assert_eq!(human(10 * 1_024), "10 KiB");
        assert_eq!(human(1_536), "1.5 KiB");
        assert_eq!(human(i64::MAX), "~8192.0 PiB");
        // A property over many sizes: exact ones round-trip; approximate ones are within half a
        // tenth of their unit, and never shown at 1024 of a unit.
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for i in 0..20_000u32 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let bytes = i64::try_from(x >> (1 + i % 63)).unwrap();
            let text = human(bytes);
            match text.strip_prefix('~') {
                None => assert_eq!(parse(&text).unwrap(), bytes, "{bytes} printed {text:?}"),
                Some(approx) => {
                    let (number, unit) = approx.split_once(' ').unwrap();
                    let shown = parse(approx).unwrap_or(i64::MAX);
                    let tenth = parse(&format!("0.1 {unit}")).unwrap();
                    assert!(
                        shown.abs_diff(bytes) <= tenth.unsigned_abs() / 2 + 1,
                        "{bytes}: {text}"
                    );
                    assert!(unit == "PiB" || !number.starts_with("1024"), "{bytes}: {text}");
                    assert!(parse(&text).is_err(), "{text:?} must not parse");
                }
            }
        }
    }

    #[test]
    fn the_bar_fills_in_proportion_and_never_overflows() {
        assert_eq!(bar(0, 100, 10), "[----------]   0%");
        assert_eq!(bar(50, 100, 10), "[#####-----]  50%");
        assert_eq!(bar(100, 100, 10), "[##########] 100%");
        // Over quota is the state someone runs this command *in*, so it must render rather than
        // panic on a filled count larger than the width.
        assert_eq!(bar(250, 100, 10), "[##########] 250%");
    }
}
