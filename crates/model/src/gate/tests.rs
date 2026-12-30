use std::sync::Weak;
use std::time::Duration;

use tokio::time::advance;

use super::{Gate, send_by};

// Only here does the clock stand still between the start of an attempt and the check's answer.
#[tokio::test(start_paused = true)]
async fn a_yes_with_exactly_a_tenth_of_the_time_left_lets_the_request_go() {
    const TIMEOUT: Duration = Duration::from_secs(60);
    for (over, goes) in [(Duration::ZERO, true), (Duration::from_nanos(1), false)] {
        let spent = TIMEOUT - TIMEOUT / 10 + over;
        let by = send_by(TIMEOUT);
        let check = move || async move {
            advance(spent).await;
            Ok(())
        };
        let gate = Gate::new(check, Weak::new());
        assert_eq!(gate.pass(by).await, goes, "{over:?} past");
    }
}
