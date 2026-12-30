//! A reservation the steward may close is far older than any call still in flight, however the
//! model client is configured.

mod common;

use std::time::Duration;

use common::model::{Tokens, config};
use geekofio_model::Client;
use geekofio_store::reservation::MIN_CLOSE_AGE;

#[tokio::test]
async fn no_accepted_configuration_comes_near_the_minimum_age() {
    let timeouts = [1, 5, 60, 600, 720, 721, 1200, 3600, 3601, 21_600, 86_400];
    let retries = [0, 1, 2, 3, 5, 18, 359, 1800, u32::MAX];
    let mut accepted = 0;

    for timeout in timeouts.map(Duration::from_secs) {
        for retries in retries {
            let mut config = config();
            config.request_timeout = timeout;
            config.max_retries = retries;
            if Client::new(config, Tokens::default()).is_err() {
                continue;
            }
            accepted += 1;
            // Every attempt may run to the timeout, and each wait between two may be as long.
            let longest = timeout * (2 * retries + 1);
            assert!(MIN_CLOSE_AGE >= 6 * longest, "{timeout:?} {retries}");
        }
    }

    assert!(accepted > 10, "{accepted}");
}
