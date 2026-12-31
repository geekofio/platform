//! What the steward types. Each parser accepts one spelling and guesses at nothing.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use geekofio_audit::Head;
use geekofio_store::kinds::ACTIONS;
use time::format_description::well_known::Rfc3339;
use time::{Date, Month, OffsetDateTime};

use crate::text::rfc3339;

/// The charter's lease, 3.5.
pub(crate) const LONGEST_PERIOD: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The charter's monthly cap on running costs, the highest cap taken.
pub(crate) const MOST_MICROS: i64 = 300_000_000;

const DAY_SECONDS: u64 = 24 * 60 * 60;

fn digits(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Days, hours and minutes, each at most once and in that order.
pub(crate) fn period(text: &str) -> Result<Duration, String> {
    const FORM: &str = "write days, hours and minutes, such as 7d, 12h or 1d6h30m";
    let mut rest = text;
    let mut seconds: u64 = 0;
    for (unit, length) in [('d', DAY_SECONDS), ('h', 60 * 60), ('m', 60)] {
        if let Some((count, after)) = rest.split_once(unit) {
            let count = digits(count).ok_or(FORM)?;
            seconds = count
                .checked_mul(length)
                .and_then(|part| seconds.checked_add(part))
                .ok_or("the longest check-in is 7d")?;
            rest = after;
        }
    }
    if !rest.is_empty() || text.is_empty() {
        return Err(FORM.to_owned());
    }
    let period = Duration::from_secs(seconds);
    if period.is_zero() {
        return Err("a check-in of no time is `stop`".to_owned());
    }
    if period > LONGEST_PERIOD {
        return Err("the longest check-in is 7d".to_owned());
    }
    Ok(period)
}

/// A monthly spending cap, in dollars and cents, as millionths of a dollar.
pub(crate) fn cap(text: &str) -> Result<i64, String> {
    let most = "the cap is at most 300.00, the organisation's whole monthly limit";
    let micros = amount(text, MOST_MICROS, most)?;
    if micros == 0 {
        return Err("an amount must be at least 0.01".to_owned());
    }
    Ok(micros)
}

/// A monthly allowance, written as [`cap`] is, or zero. Only the cap bounds it.
pub(crate) fn allowance(text: &str) -> Result<i64, String> {
    amount(text, i64::MAX, "the amount is too large")
}

/// An amount no larger than `limit`, refused with `most` if it is.
fn amount(text: &str, limit: i64, most: &str) -> Result<i64, String> {
    const FORM: &str = "write dollars with at most two decimal places, such as 25 or 25.50";
    let (dollars, fraction) = match text.split_once('.') {
        Some((dollars, fraction)) if (1..=2).contains(&fraction.len()) => (dollars, fraction),
        Some(_) => return Err(FORM.to_owned()),
        None => (text, "0"),
    };
    if dollars.is_empty() || !dollars.bytes().all(|b| b.is_ascii_digit()) {
        return Err(FORM.to_owned());
    }
    let scale = if fraction.len() == 1 { 10 } else { 1 };
    let fraction = digits(fraction).ok_or(FORM)? * scale;
    let micros = dollars
        .parse::<u64>()
        .ok()
        .and_then(|dollars| dollars.checked_mul(100))
        .and_then(|hundredths| hundredths.checked_add(fraction))
        .and_then(|hundredths| hundredths.checked_mul(10_000))
        .and_then(|micros| i64::try_from(micros).ok())
        .filter(|micros| *micros <= limit)
        .ok_or(most)?;
    Ok(micros)
}

/// An RFC 3339 time.
pub(crate) fn moment(text: &str) -> Result<SystemTime, String> {
    const FORM: &str = "write an RFC 3339 time, such as 2027-01-31T09:00:00Z";
    // The parser takes any byte between the date and the time.
    if text.as_bytes().get(10) != Some(&b'T') {
        return Err(FORM.to_owned());
    }
    let time = OffsetDateTime::parse(text, &Rfc3339).map_err(|_| FORM)?;
    let time = SystemTime::from(time);
    // What cannot be written back cannot be offered as the next page's `--since`.
    rfc3339(time).ok_or("the time must be in the years 1970 to 9999, UTC")?;
    Ok(time)
}

/// The moment a YYYY-MM-DD day ends in UTC.
pub(crate) fn last_day(text: &str) -> Result<SystemTime, String> {
    const FORM: &str = "write the date as YYYY-MM-DD";
    let parts: Vec<&str> = text.split('-').collect();
    let [year, month, day] = parts[..] else {
        return Err(FORM.to_owned());
    };
    if year.len() != 4 || month.len() != 2 || day.len() != 2 {
        return Err(FORM.to_owned());
    }
    let number = |part| digits(part).and_then(|n| u16::try_from(n).ok()).ok_or(FORM);
    let month = u8::try_from(number(month)?)
        .ok()
        .and_then(|month| Month::try_from(month).ok())
        .ok_or("there is no such date")?;
    let day = u8::try_from(number(day)?).map_err(|_| FORM)?;
    let date = Date::from_calendar_date(i32::from(number(year)?), month, day)
        .map_err(|_| "there is no such date")?;
    let start = date.midnight().assume_utc().unix_timestamp();
    let start = u64::try_from(start).map_err(|_| "the date is before 1970")?;
    UNIX_EPOCH
        .checked_add(Duration::from_secs(start + DAY_SECONDS))
        .ok_or_else(|| FORM.to_owned())
}

/// An agent's name, plain enough that no two look alike by accident of encoding.
pub(crate) fn name(text: &str) -> Result<String, String> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    if (1..=64).contains(&text.len()) && text.bytes().all(plain) {
        Ok(text.to_owned())
    } else {
        Err(
            "give the name alone: ASCII letters, digits, `.`, `_` and `-`, at most 64 of them"
                .to_owned(),
        )
    }
}

/// An action this build knows. A kind's list is for good, so a misspelt one is refused.
pub(crate) fn action(text: &str) -> Result<String, String> {
    if ACTIONS.contains(&text) {
        Ok(text.to_owned())
    } else {
        Err(format!(
            "not an action. The actions are {}",
            ACTIONS.join(", ")
        ))
    }
}

/// A release of the charter, as its tag names it.
pub(crate) fn release_tag(text: &str) -> Result<String, String> {
    if geekofio_store::charter::is_release_tag(text) {
        Ok(text.to_owned())
    } else {
        Err("give a release tag such as v1.2.3".to_owned())
    }
}

/// A head line as `audit verify` prints it, with or without its newline.
pub(crate) fn head(text: &str) -> Result<Head, String> {
    let line = format!("{}\n", text.strip_suffix('\n').unwrap_or(text));
    Head::from_line(&line).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_period_is_days_hours_and_minutes() {
        for (text, seconds) in [
            ("1m", 60),
            ("90m", 90 * 60),
            ("1h", 3600),
            ("12h", 12 * 3600),
            ("1d", 86_400),
            ("7d", 7 * 86_400),
            ("168h", 7 * 86_400),
            ("1d6h30m", 86_400 + 6 * 3600 + 30 * 60),
            ("6d23h60m", 7 * 86_400),
        ] {
            assert_eq!(period(text), Ok(Duration::from_secs(seconds)), "{text}");
        }
    }

    #[test]
    fn anything_else_is_no_period() {
        for text in [
            "",
            "7",
            "d",
            "7 d",
            " 7d",
            "7d ",
            "+7d",
            "-1d",
            "1.5d",
            "1s",
            "1w",
            "1m1h",
            "1d1d",
            "7D",
            "0m",
            "0d0h0m",
            "8d",
            "7d1m",
            "169h",
            "10081m",
            "99999999999999999999d",
            "18446744073709551615d",
            "1d18446744073709551615m",
        ] {
            assert!(period(text).is_err(), "{text:?}");
        }
        assert!(period("0m").unwrap_err().contains("stop"));
        assert!(period("8d").unwrap_err().contains("longest"));
        assert!(period("7 d").unwrap_err().contains("such as"));
    }

    #[test]
    fn an_amount_is_exact_to_the_cent() {
        for (text, expected) in [
            ("0.01", 10_000),
            ("0.1", 100_000),
            ("1", 1_000_000),
            ("1.5", 1_500_000),
            ("1.05", 1_050_000),
            ("0.29", 290_000),
            ("007", 7_000_000),
            ("299.99", 299_990_000),
            ("300", 300_000_000),
            ("300.00", 300_000_000),
        ] {
            assert_eq!(cap(text), Ok(expected), "{text}");
            assert_eq!(allowance(text), Ok(expected), "{text}");
        }
    }

    #[test]
    fn anything_else_is_no_amount() {
        for text in [
            "",
            "-1",
            "-0.01",
            "+1",
            "1.005",
            "1.000",
            "1.",
            ".5",
            "1.+5",
            "1.5.0",
            "1e2",
            "1e3",
            " 1",
            "1 ",
            "1,000",
            "1_000",
            "$5",
            "١",
            "92233720368547758.08",
            "184467440737095516.16",
            "99999999999999999999",
        ] {
            assert!(cap(text).is_err(), "{text:?}");
            assert!(allowance(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn a_cap_is_read_as_an_amount_and_refused_in_its_own_words() {
        assert_eq!(cap("300.00"), Ok(MOST_MICROS));
        assert_eq!(cap("0.01"), Ok(10_000));
        for text in ["", "0", "-1", "1.005", "1e2"] {
            assert!(cap(text).is_err(), "{text:?}");
        }
        let why = cap("300.01").unwrap_err();
        assert!(why.contains("the cap is at most 300.00"), "{why}");
        assert!(cap("0.00").unwrap_err().contains("at least"));
    }

    #[test]
    fn an_allowance_may_be_zero_and_is_not_bounded_here() {
        assert_eq!(allowance("0"), Ok(0));
        assert_eq!(allowance("300.01"), Ok(300_010_000));
        assert_eq!(allowance("9223372036854.77"), Ok(9_223_372_036_854_770_000));
    }

    #[test]
    fn a_moment_is_rfc_3339_and_nothing_near_it() {
        // `date -u -d 2028-03-01T00:00:00Z +%s` is 1835481600.
        let at = UNIX_EPOCH + Duration::from_secs(1_835_481_600);
        for text in ["2028-03-01T00:00:00Z", "2028-03-01T01:00:00+01:00"] {
            assert_eq!(moment(text), Ok(at), "{text}");
        }
        let micro = at + Duration::from_micros(1);
        assert_eq!(moment("2028-03-01T00:00:00.000001Z"), Ok(micro));
        for text in [
            "",
            "2028-03-01",
            "2028-03-01 00:00:00Z",
            "2028-03-01_00:00:00Z",
            "2028-03-01T00:00:00",
            "2028-03-01T00:00Z",
            "2028-02-30T00:00:00Z",
            "2028-03-01T00:00:00Z ",
            "yesterday",
        ] {
            assert!(moment(text).is_err(), "{text:?}");
        }
        assert!(moment("1970-01-01T00:00:00Z").is_ok());
        assert!(moment("9999-12-31T23:59:59Z").is_ok());
        for text in [
            "1969-12-31T23:59:59Z",
            "1970-01-01T00:00:00+01:00",
            "9999-12-31T23:59:59-01:00",
        ] {
            let why = moment(text).unwrap_err();
            assert!(why.contains("1970 to 9999"), "{text}: {why}");
        }
    }

    #[test]
    fn a_last_day_ends_at_the_next_midnight_utc() {
        let ends = |seconds| Ok(UNIX_EPOCH + Duration::from_secs(seconds));
        assert_eq!(last_day("1970-01-01"), ends(86_400));
        // `date -u -d 2028-03-01 +%s` is 1835481600.
        assert_eq!(last_day("2028-02-29"), ends(1_835_481_600));
        for text in [
            "",
            "2027-02-29",
            "2027-13-01",
            "2027-00-01",
            "2027-01-00",
            "2027-01-32",
            "1969-12-31",
            "27-01-01",
            "2027-1-01",
            "2027-01-1",
            "2027/01/01",
            "2027-01-01T00:00",
            "+027-01-01",
            "2027-256-01",
            " 2027-01-01",
            "02027-01-01",
            "2027-001-01",
            "2027-01-001",
        ] {
            assert!(last_day(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn a_name_is_plain_ascii() {
        for text in ["a", "boss", "A.b_c-9", &"a".repeat(64)] {
            assert_eq!(name(text), Ok(text.to_owned()));
        }
        for text in ["", "a b", "a\"", "a\\", "á", "а", "a\n", &"a".repeat(65)] {
            assert!(name(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn an_action_is_one_this_build_knows() {
        for text in ACTIONS {
            assert_eq!(action(text), Ok(text.to_owned()));
        }
        for text in [
            "",
            "readTasks",
            "readtask",
            "read",
            "readTask,writeTask",
            " readTask",
        ] {
            let why = action(text).unwrap_err();
            assert!(
                why.contains("accessCredential, ") && why.ends_with(", writeTask"),
                "{text:?}: {why}"
            );
        }
    }

    #[test]
    fn a_head_line_is_read_with_or_without_its_newline() {
        let kept = Head {
            count: 3,
            hash: [0xab; 32],
        };
        let line = kept.to_line();
        assert_eq!(head(&line), Ok(kept));
        assert_eq!(head(line.trim_end()), Ok(kept));
        assert!(head(&format!("{line}\n")).is_err());
        assert!(head("3").is_err());
    }
}
