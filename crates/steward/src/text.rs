//! What reaches the terminal. A string from the database is printed only through `escape` or
//! `printable`, and only after a `| ` that it cannot get ahead of.

use std::fmt::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use time::OffsetDateTime;

/// The most characters of one value shown unless all of it is asked for.
pub(crate) const SHOWN: usize = 512;
/// Appends a line to what will be printed, which cannot fail.
macro_rules! say {
    ($out:expr $(, $($arg:tt)*)?) => {{
        use std::fmt::Write as _;
        let _ = writeln!($out $(, $($arg)*)?);
    }};
}
pub(crate) use say;

/// Printable ASCII as it is, everything else as `\u{hex}`. For text that already writes its
/// own backslashes unambiguously.
pub(crate) fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            ' '..='~' => out.push(character),
            _ => drop(write!(out, "\\u{{{:x}}}", u32::from(character))),
        }
    }
    out
}

/// [`printable`], with each backslash doubled so that no two strings read the same. Letters
/// outside ASCII are escaped, so none passes for another, and so are the spaces at either end,
/// which would not be seen.
pub(crate) fn escape(text: &str) -> String {
    let inner = text.trim_matches(' ');
    let leading = text.len() - text.trim_start_matches(' ').len();
    let trailing = text.len() - leading - inner.len();
    format!(
        "{}{}{}",
        r"\u{20}".repeat(leading),
        printable(&inner.replace('\\', r"\\")),
        r"\u{20}".repeat(trailing)
    )
}

/// Millionths of a dollar as dollars, with at least the cents and no other trailing zero.
pub(crate) fn money(micros: i64) -> String {
    let sign = if micros < 0 { "-" } else { "" };
    let micros = micros.unsigned_abs();
    let mut text = format!("{sign}${}.{:06}", micros / 1_000_000, micros % 1_000_000);
    for _ in 0..4 {
        if !text.ends_with('0') {
            break;
        }
        text.pop();
    }
    text
}

fn calendar(time: SystemTime) -> Option<OffsetDateTime> {
    let since = time.duration_since(UNIX_EPOCH).ok()?;
    let seconds = i64::try_from(since.as_secs()).ok()?;
    OffsetDateTime::from_unix_timestamp(seconds).ok()
}

/// A time to the microsecond, as `--since` takes it back.
pub(crate) fn rfc3339(time: SystemTime) -> Option<String> {
    let micros = time.duration_since(UNIX_EPOCH).ok()?.subsec_micros();
    let time = calendar(time)?;
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{micros:06}Z",
        time.year(),
        u8::from(time.month()),
        time.day(),
        time.hour(),
        time.minute(),
        time.second()
    ))
}

pub(crate) fn utc(time: SystemTime) -> String {
    calendar(time).map_or_else(
        || "a time outside the years 1970 to 9999".to_owned(),
        |time| {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                time.year(),
                u8::from(time.month()),
                time.day(),
                time.hour(),
                time.minute(),
                time.second()
            )
        },
    )
}

/// Days, hours and minutes, rounded down.
pub(crate) fn span(period: Duration) -> String {
    let minutes = period.as_secs() / 60;
    format!(
        "{}d {}h {}m",
        minutes / (24 * 60),
        minutes / 60 % 24,
        minutes % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_printable_ascii_stands_for_itself() {
        assert_eq!(escape("a z~\""), "a z~\"");
        assert_eq!(escape("  a b "), r"\u{20}\u{20}a b\u{20}");
        assert_eq!(escape("  "), r"\u{20}\u{20}");
        assert_eq!(
            escape("\u{1f}\u{7f}\u{9b}\u{202e}\u{200b}\u{2028}é\n"),
            r"\u{1f}\u{7f}\u{9b}\u{202e}\u{200b}\u{2028}\u{e9}\u{a}"
        );
        assert_eq!(escape(r"\u{a}"), r"\\u{a}");
        assert_eq!(printable(r"\u{a}"), r"\u{a}");
    }

    #[test]
    fn money_times_and_spans_read_exactly() {
        for (micros, text) in [
            (0, "$0.00"),
            (1, "$0.000001"),
            (50_000, "$0.05"),
            (100_000, "$0.10"),
            (290_001, "$0.290001"),
            (1_000_500, "$1.0005"),
            (10_000_000, "$10.00"),
            (123_450_000, "$123.45"),
            (-1_010_000, "-$1.01"),
            (i64::MIN, "-$9223372036854.775808"),
        ] {
            assert_eq!(money(micros), text);
        }
        // `date -u -d @1835481599` is 2028-02-29 23:59:59.
        let time = UNIX_EPOCH + Duration::from_secs(1_835_481_599);
        assert_eq!(utc(time), "2028-02-29 23:59:59 UTC");
        let far = UNIX_EPOCH + Duration::from_secs(1 << 50);
        assert_eq!(utc(far), "a time outside the years 1970 to 9999");
        let part = time + Duration::from_micros(42);
        let written = rfc3339(part).unwrap();
        assert_eq!(written, "2028-02-29T23:59:59.000042Z");
        assert_eq!(rfc3339(far), None);
        assert_eq!(span(Duration::from_secs(90_061)), "1d 1h 1m");
        assert_eq!(span(Duration::from_secs(59)), "0d 0h 0m");
    }
}
