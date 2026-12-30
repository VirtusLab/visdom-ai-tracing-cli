//! Work inside a hook that must be over by a deadline.

use std::time::{Duration, Instant};

/// Why [`within`] has no result.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Late {
    /// The budget was already spent: the future was never polled.
    Spent,
    /// The future started but did not finish in time.
    TimedOut,
}

/// Run `fut` for at most `cap`, and not past `deadline`. A spent budget does
/// not start `fut` at all: `tokio::time::timeout` polls its future before its
/// timer, so a zero budget would still start (and may even finish) it.
pub(crate) async fn within<T>(
    deadline: Instant,
    cap: Duration,
    fut: impl std::future::Future<Output = T>,
) -> Result<T, Late> {
    let budget = cap.min(deadline.saturating_duration_since(Instant::now()));
    if budget.is_zero() {
        return Err(Late::Spent);
    }
    tokio::time::timeout(budget, fut)
        .await
        .map_err(|_| Late::TimedOut)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP: Duration = Duration::from_secs(5);

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    #[tokio::test]
    async fn within_a_spent_deadline_never_polls_the_future() {
        let polled = std::cell::Cell::new(false);
        let spent = Instant::now() - Duration::from_millis(1);

        let got = within(spent, CAP, async { polled.set(true) }).await;

        assert_eq!(got, Err(Late::Spent));
        assert!(!polled.get(), "a spent deadline must not start the future");
    }

    #[tokio::test]
    async fn within_a_zero_cap_never_polls_the_future() {
        let polled = std::cell::Cell::new(false);

        let got = within(later(), Duration::ZERO, async { polled.set(true) }).await;

        assert_eq!(got, Err(Late::Spent));
        assert!(!polled.get());
    }

    #[tokio::test]
    async fn within_the_budget_hands_back_the_result() {
        assert_eq!(within(later(), CAP, async { 7 }).await, Ok(7));
    }

    #[tokio::test]
    async fn within_gives_up_on_a_future_that_outlives_the_cap() {
        // The deadline is 10 s away, so the 20 ms cap is the whole budget and
        // no scheduling pause before `within` can spend it.
        let got = within(
            later(),
            Duration::from_millis(20),
            std::future::pending::<()>(),
        )
        .await;

        assert_eq!(got, Err(Late::TimedOut));
    }

    #[tokio::test]
    async fn within_gives_up_on_a_future_that_outlives_the_deadline() {
        // Half a second of headroom: only a pause that long between here and
        // `within` would turn this into `Spent`.
        let soon = Instant::now() + Duration::from_millis(500);

        let got = within(soon, CAP, std::future::pending::<()>()).await;

        assert_eq!(got, Err(Late::TimedOut));
    }
}
