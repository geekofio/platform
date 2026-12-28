//! A head as one line of text, for keeping outside the database.

use std::fmt::Write;

use crate::Head;

const PREFIX: &str = "geekofio-audit-head v1 ";

/// The text is not a line that [`Head::to_line`] writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not a stored audit head")]
pub struct HeadLineError;

impl Head {
    /// `geekofio-audit-head v1 <count> <hash in lowercase hex>` and a newline.
    #[must_use]
    pub fn to_line(&self) -> String {
        let mut line = format!("{PREFIX}{} ", self.count);
        for byte in self.hash {
            // Writing to a String cannot fail.
            let _ = write!(line, "{byte:02x}");
        }
        line.push('\n');
        line
    }

    /// Accepts exactly what [`Head::to_line`] writes, byte for byte.
    pub fn from_line(line: &str) -> Result<Self, HeadLineError> {
        let (count, hex) = line
            .strip_prefix(PREFIX)
            .and_then(|rest| rest.split_once(' '))
            .ok_or(HeadLineError)?;
        let mut hash = [0; 32];
        for (byte, pair) in hash.iter_mut().zip(hex.as_bytes().chunks(2)) {
            *byte = std::str::from_utf8(pair)
                .ok()
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .ok_or(HeadLineError)?;
        }
        let head = Self {
            count: count.parse().map_err(|_| HeadLineError)?,
            hash,
        };
        // The parsers above allow signs, leading zeros and upper case; the writer has one spelling.
        if head.to_line() != line {
            return Err(HeadLineError);
        }
        Ok(head)
    }
}
