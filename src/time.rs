use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Time since the start of 1970, or zero if the clock is set to before that.
pub(crate) fn unix_time() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

pub(crate) fn unix_timestamp_seconds() -> u64 {
    unix_time().as_secs()
}
