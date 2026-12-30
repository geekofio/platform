use std::time::Duration;

use geekofio_timing::{LONGEST_CALL, MIN_CLOSE_AGE};

#[test]
fn a_call_takes_an_hour_at_most_and_a_close_waits_six() {
    assert_eq!(LONGEST_CALL, Duration::from_secs(60 * 60));
    assert_eq!(MIN_CLOSE_AGE, Duration::from_secs(6 * 60 * 60));
    assert_eq!(MIN_CLOSE_AGE, 6 * LONGEST_CALL);
}
