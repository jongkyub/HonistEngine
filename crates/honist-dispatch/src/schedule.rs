//! The retry schedule (`docs/requirements.md`, appendix line "Webhooks"): after a failed attempt
//! wait 0 s, then 5 s, 5 min, 30 min, 2 h, 5 h, 10 h, 14 h, 20 h, 24 h, then 24 h plus jitter
//! after every later attempt. There is no last attempt.

use std::time::Duration;

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;

/// The wait after each failed attempt: entry `n - 1` is the wait after attempt `n`.
const RETRY_WAITS: [Duration; 10] = [
    Duration::ZERO,
    Duration::from_secs(5),
    Duration::from_secs(5 * MINUTE),
    Duration::from_secs(30 * MINUTE),
    Duration::from_secs(2 * HOUR),
    Duration::from_secs(5 * HOUR),
    Duration::from_secs(10 * HOUR),
    Duration::from_secs(14 * HOUR),
    Duration::from_secs(20 * HOUR),
    Duration::from_secs(24 * HOUR),
];

/// The wait after every attempt past the table, before its jitter.
const DAILY_WAIT: Duration = Duration::from_secs(24 * HOUR);

/// The jitter added to `DAILY_WAIT` is at most this, so the daily retries of many messages that
/// failed together spread over an hour instead of reaching the app server in one burst.
const MAX_JITTER: Duration = Duration::from_secs(HOUR);

/// An app server that still fails after a wait this long is down, not restarting, so every
/// failed attempt after such a wait alerts the operator.
const DOWN_AFTER_WAIT: Duration = Duration::from_secs(30 * MINUTE);

/// The wait after failed attempt `attempts` (the first attempt is 1). `jitter` counts only past
/// the table, and only up to `MAX_JITTER`.
pub(crate) fn retry_wait(attempts: u32, jitter: Duration) -> Duration {
    let index = usize::try_from(attempts.saturating_sub(1)).unwrap_or(usize::MAX);
    match RETRY_WAITS.get(index) {
        Some(wait) => *wait,
        None => DAILY_WAIT + jitter.min(MAX_JITTER),
    }
}

/// Whether failed attempt `attempts` alerts the operator: every attempt that followed a wait of
/// `DOWN_AFTER_WAIT` or longer, which is attempt 5 onward.
pub(crate) fn alerts_on_failure(attempts: u32) -> bool {
    attempts >= 2 && retry_wait(attempts - 1, Duration::ZERO) >= DOWN_AFTER_WAIT
}

/// A jitter for `retry_wait` from the operating system's random source, whole microseconds,
/// because Postgres keeps an interval in microseconds. A failed random source gives no jitter.
pub(crate) fn draw_jitter() -> Duration {
    let range = u64::try_from(MAX_JITTER.as_micros()).unwrap_or(u64::MAX);
    Duration::from_micros(getrandom::u64().map_or(0, |random| random % range))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{alerts_on_failure, draw_jitter, retry_wait};

    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const MAX_JITTER: Duration = Duration::from_secs(HOUR);
    const JITTERS: [Duration; 3] = [
        Duration::ZERO,
        Duration::from_secs(17 * MINUTE),
        Duration::from_secs(HOUR - 1),
    ];

    /// The appendix's schedule, written out again here rather than read from the code.
    const EXPECTED: [(u32, u64); 10] = [
        (1, 0),
        (2, 5),
        (3, 5 * MINUTE),
        (4, 30 * MINUTE),
        (5, 2 * HOUR),
        (6, 5 * HOUR),
        (7, 10 * HOUR),
        (8, 14 * HOUR),
        (9, 20 * HOUR),
        (10, 24 * HOUR),
    ];

    #[test]
    fn every_step_of_the_table_waits_its_own_time_whatever_the_jitter() {
        for (attempts, seconds) in EXPECTED {
            for jitter in JITTERS {
                assert_eq!(
                    retry_wait(attempts, jitter),
                    Duration::from_secs(seconds),
                    "attempt {attempts}, jitter {jitter:?}"
                );
            }
        }
    }

    #[test]
    fn past_the_table_every_attempt_waits_a_day_plus_its_jitter_and_none_is_the_last() {
        for attempts in [11, 12, 13, 100, 10_000, u32::MAX - 1, u32::MAX] {
            for jitter in JITTERS {
                assert_eq!(
                    retry_wait(attempts, jitter),
                    Duration::from_secs(24 * HOUR) + jitter,
                    "attempt {attempts}"
                );
            }
            assert_eq!(
                retry_wait(attempts, MAX_JITTER * 2),
                Duration::from_secs(24 * HOUR) + MAX_JITTER,
                "attempt {attempts}: jitter above the bound"
            );
        }
    }

    #[test]
    fn the_operator_is_alerted_from_the_attempt_after_the_thirty_minute_wait() {
        for attempts in 1..=4 {
            assert!(!alerts_on_failure(attempts), "attempt {attempts}");
        }
        for attempts in [5, 6, 10, 11, 1_000, u32::MAX] {
            assert!(alerts_on_failure(attempts), "attempt {attempts}");
        }
    }

    /// Over `DRAWS` draws, some jitter falls in the first tenth of the hour and some in the last.
    /// Uniform draws miss one tenth with a chance of 0.9 to the power of `DRAWS`, about 2e-46.
    #[test]
    fn drawn_jitters_are_below_the_bound_in_whole_microseconds_and_spread_over_the_hour() {
        const DRAWS: usize = 1_000;
        const TENTH: Duration = Duration::from_secs(HOUR / 10);
        let draws: Vec<Duration> = (0..DRAWS).map(|_| draw_jitter()).collect();
        for jitter in &draws {
            assert!(*jitter < MAX_JITTER, "{jitter:?}");
            assert_eq!(jitter.subsec_nanos() % 1_000, 0, "{jitter:?}");
        }
        let mut distinct = draws.clone();
        distinct.sort();
        distinct.dedup();
        assert!(
            distinct.len() > draws.len() / 2,
            "{} distinct",
            distinct.len()
        );
        let (first, last) = (distinct[0], distinct[distinct.len() - 1]);
        assert!(first < TENTH, "the smallest jitter is {first:?}");
        assert!(last > MAX_JITTER - TENTH, "the largest jitter is {last:?}");
    }
}
