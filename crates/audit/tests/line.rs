//! The stored form of a head.

use geekofio_audit::{Head, HeadLineError};

const HASH: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

fn head(count: u64) -> Head {
    let mut hash = [0; 32];
    for (value, byte) in (0..).zip(&mut hash) {
        *byte = value;
    }
    Head { count, hash }
}

#[test]
fn the_line_is_pinned() {
    let line = format!("geekofio-audit-head v1 42 {HASH}\n");
    assert_eq!(head(42).to_line(), line);
    assert_eq!(Head::from_line(&line), Ok(head(42)));
}

#[test]
fn every_count_reads_back() {
    for count in [0, 1, 9, 10, u64::from(u32::MAX), u64::MAX - 1, u64::MAX] {
        for hash in [[0; 32], head(1).hash, [0xff; 32]] {
            let head = Head { count, hash };
            assert_eq!(Head::from_line(&head.to_line()), Ok(head), "{count}");
        }
    }
}

#[test]
fn only_the_writers_own_spelling_is_read() {
    let good = format!("geekofio-audit-head v1 42 {HASH}\n");
    assert_eq!(Head::from_line(&good), Ok(head(42)));
    let upper = HASH.to_uppercase();
    let short = &HASH[..62];
    let odd = &HASH[..63];
    let signed = format!("+f{}", &HASH[2..]);
    let wide = format!("é{}", &HASH[2..]);
    let line = |count: &str, hash: &str| format!("geekofio-audit-head v1 {count} {hash}\n");
    for bad in [
        String::new(),
        "\n".to_owned(),
        line("042", HASH),
        line("+42", HASH),
        line("-1", HASH),
        line("", HASH),
        line("4 2", HASH),
        line("0x2a", HASH),
        line("18446744073709551616", HASH),
        line("42", &upper),
        line("42", ""),
        line("42", short),
        line("42", odd),
        line("42", &format!("{HASH}00")),
        line("42", &signed),
        line("42", &wide),
        line("42", &"g".repeat(64)),
        good.trim_end().to_owned(),
        good.replace('\n', "\r\n"),
        good.replace('\n', " \n"),
        good.replace(" 42 ", "  42 "),
        good.replace(" 42 ", "\t42 "),
        good.replace(" v1 ", " v2 "),
        good.replace(" v1 ", " v01 "),
        good.replace("geekofio-", "Geekofio-"),
        format!(" {good}"),
        format!("\u{feff}{good}"),
        format!("{good}\n"),
        format!("{good}{good}"),
        format!("{good}x"),
        format!("{good}\0"),
    ] {
        assert_eq!(Head::from_line(&bad), Err(HeadLineError), "{bad:?}");
    }
}
