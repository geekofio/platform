//! What one run prints.

use std::fmt;

use crate::failure::Failure;
use crate::text::say;

// With the label column this stays under 80, so a terminal that wide never wraps a line.
const WIDTH: usize = 64;
/// The columns a label and its bar take.
const LABEL: usize = 14;
/// The narrowest terminal a request is shown on.
const NARROWEST: u16 = 40;

pub(crate) struct Report {
    pub(crate) text: String,
    /// What goes to standard error beside a command that did not fail.
    pub(crate) notes: String,
    /// The terminal's width, or none when the output is not a terminal.
    columns: Option<u16>,
}

impl fmt::Write for Report {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.text.push_str(text);
        Ok(())
    }
}

impl Report {
    pub(crate) fn new(columns: Option<u16>) -> Self {
        Self {
            text: String::new(),
            notes: String::new(),
            columns,
        }
    }

    /// A committed write is not reported as a failure, or a script would run it again.
    pub(crate) fn unconfirmed(&mut self, failure: Failure) {
        let (_, why) = failure.report();
        say!(
            self.notes,
            "THE WRITE WAS MADE. Only confirming it failed, so do not run this again: {}",
            why.trim_end()
        );
    }

    /// The characters of a value on one line, few enough that the terminal never wraps it.
    pub(crate) fn width(&self) -> usize {
        self.columns.map_or(WIDTH, |columns| {
            usize::from(columns).saturating_sub(LABEL).clamp(1, WIDTH)
        })
    }

    pub(crate) fn can_show_a_request(&self) -> Result<(), Failure> {
        match self.columns {
            Some(columns) if columns < NARROWEST => Err(Failure::Refused(format!(
                "the terminal is narrower than {NARROWEST} columns: widen it to see requests"
            ))),
            _ => Ok(()),
        }
    }

    /// Writes an escaped value beside its label, wrapped, each line behind a `| `. With a
    /// limit, says how much it left out and returns true.
    pub(crate) fn field(&mut self, label: &str, value: &str, limit: Option<usize>) -> bool {
        let width = self.width();
        let (mut rest, left_out) = match limit.and_then(|limit| value.split_at_checked(limit)) {
            Some((shown, rest)) => (shown, rest.len()),
            None => (value, 0),
        };
        let mut label = label;
        loop {
            let (line, after) = rest.split_at_checked(width).unwrap_or((rest, ""));
            say!(self, "  {label:<10}| {line}");
            label = "";
            rest = after;
            if rest.is_empty() {
                break;
            }
        }
        if left_out > 0 {
            say!(self, "  {label:<10}[cut: {left_out} more characters]");
        }
        left_out > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(value: &str, limit: Option<usize>) -> (bool, String) {
        let mut report = Report::new(None);
        let cut = report.field("name", value, limit);
        (cut, report.text)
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
    fn a_narrow_terminal_gets_shorter_lines() {
        for (columns, width) in [
            (None, 64),
            (Some(200), 64),
            (Some(78), 64),
            (Some(77), 63),
            (Some(40), 26),
            (Some(10), 1),
        ] {
            assert_eq!(Report::new(columns).width(), width, "{columns:?}");
        }
        assert!(Report::new(Some(39)).can_show_a_request().is_err());
        assert!(Report::new(Some(40)).can_show_a_request().is_ok());
        assert!(Report::new(None).can_show_a_request().is_ok());
    }
}
