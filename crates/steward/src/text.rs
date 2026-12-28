//! What reaches the terminal. A string from the database is printed only through `escape` or
//! `printable`, and only after a `| ` that it cannot get ahead of.

use std::fmt::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use time::OffsetDateTime;

/// The most characters of one value shown unless all of it is asked for.
pub(crate) const SHOWN: usize = 512;
// With the label column this stays under 80, so a terminal that wide never wraps a line.
pub(crate) const WIDTH: usize = 64;

/// Appends a line to a `String`, which cannot fail.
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

/// Writes an escaped value beside its label, wrapped, each line behind a `| `. With a limit,
/// says how much it left out and returns true.
pub(crate) fn field(out: &mut String, label: &str, value: &str, limit: Option<usize>) -> bool {
    let (mut rest, left_out) = match limit.and_then(|limit| value.split_at_checked(limit)) {
        Some((shown, rest)) => (shown, rest.len()),
        None => (value, 0),
    };
    let mut label = label;
    loop {
        let (line, after) = rest.split_at_checked(WIDTH).unwrap_or((rest, ""));
        say!(out, "  {label:<10}| {line}");
        label = "";
        rest = after;
        if rest.is_empty() {
            break;
        }
    }
    if left_out > 0 {
        say!(out, "  {label:<10}[cut: {left_out} more characters]");
    }
    left_out > 0
}

/// Cents as dollars.
pub(crate) fn money(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let cents = cents.unsigned_abs();
    format!("{sign}${}.{:02}", cents / 100, cents % 100)
}

pub(crate) fn utc(time: SystemTime) -> String {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_secs()).ok())
        .and_then(|seconds| OffsetDateTime::from_unix_timestamp(seconds).ok())
        .map_or_else(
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

    fn shown(value: &str, limit: Option<usize>) -> (bool, String) {
        let mut out = String::new();
        let cut = field(&mut out, "name", value, limit);
        (cut, out)
    }

    #[test]
    fn a_value_wraps_behind_a_bar() {
        assert_eq!(shown("", None), (false, "  name      | \n".to_owned()));
        let line = "a".repeat(64);
        assert_eq!(
            shown(&line, None),
            (false, format!("  name      | {line}\n"))
        );
        let two = format!("  name      | {line}\n            | b\n");
        assert_eq!(shown(&format!("{line}b"), None), (false, two));
    }

    #[test]
    fn what_is_cut_is_counted() {
        assert_eq!(
            shown("abc", Some(3)),
            (false, "  name      | abc\n".to_owned())
        );
        assert_eq!(
            shown("abcde", Some(3)),
            (
                true,
                "  name      | abc\n            [cut: 2 more characters]\n".to_owned()
            )
        );
    }

    #[test]
    fn money_times_and_spans_read_exactly() {
        for (cents, text) in [
            (0, "$0.00"),
            (5, "$0.05"),
            (12_345, "$123.45"),
            (-101, "-$1.01"),
            (i64::MIN, "-$92233720368547758.08"),
        ] {
            assert_eq!(money(cents), text);
        }
        // `date -u -d @1835481599` is 2028-02-29 23:59:59.
        let time = UNIX_EPOCH + Duration::from_secs(1_835_481_599);
        assert_eq!(utc(time), "2028-02-29 23:59:59 UTC");
        let far = UNIX_EPOCH + Duration::from_secs(1 << 50);
        assert_eq!(utc(far), "a time outside the years 1970 to 9999");
        assert_eq!(span(Duration::from_secs(90_061)), "1d 1h 1m");
        assert_eq!(span(Duration::from_secs(59)), "0d 0h 0m");
    }
}
