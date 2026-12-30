//! The bounds on time that two crates have to agree on.

#![forbid(unsafe_code)]

use std::time::Duration;

/// The longest a model call may be configured to take, every attempt and every wait between
/// them included. The model client refuses a configuration that could take longer.
pub const LONGEST_CALL: Duration = Duration::from_secs(60 * 60);

/// The youngest a model reservation may be closed by hand, far past any call still in flight.
/// The database holds it as a literal, so a change needs a new migration.
pub const MIN_CLOSE_AGE: Duration = LONGEST_CALL.saturating_mul(6);
