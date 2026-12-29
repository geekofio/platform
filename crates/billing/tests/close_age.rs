//! A reservation the steward may close is far older than any call still in flight.

use geekofio_model::Config;
use geekofio_store::reservation::MIN_CLOSE_AGE;

#[test]
fn the_minimum_age_outlasts_the_longest_call_many_times_over() {
    let config = Config::new("o", "f", "s", "w", "r", "/roots.pem", Vec::new(), 1);
    // Every attempt may run to the timeout, and each wait between two may be as long.
    let longest = config.request_timeout * (2 * config.max_retries + 1);

    assert!(MIN_CLOSE_AGE >= 6 * longest, "{longest:?}");
}
