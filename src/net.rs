//! The HTTP transport of every exchange of `cidr`: cidf's. No limit on how long a transfer takes, only on silence, and
//! a failed exchange is made again where that is safe. A program which talks to its own forge also waits for it
//! ([`of_forge`]).
use cidf::http::{Http, Retry, Transfer};
use std::sync::Arc;
use std::time::Duration;

/// The pause before an attempt, times the number of the one which failed.
pub const PAUSE: Duration = Duration::from_secs(20);

const AGENT: &str = concat!("cidr/", env!("CARGO_PKG_VERSION"));

fn retry(delay: Duration) -> Retry<Transfer> {
    Retry::new(Transfer::new(AGENT), delay)
}

/// The transport: a pause of `delay` times the attempt between attempts.
pub fn transport(delay: Duration) -> Arc<dyn Http> {
    Arc::new(retry(delay))
}

/// [`transport`] for the program's own forge at `url`, which is waited for while it does not answer.
pub fn of_forge(url: &str, delay: Duration) -> Arc<dyn Http> {
    Arc::new(retry(delay).while_away(url))
}
