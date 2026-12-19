//! A one-time latency hint for managed filesystem creation. Only the
//! service decides whether a region is available and which bucket to use.
use std::time::{Duration, Instant};

const WEST: &str = "storage.us-west2.rep.googleapis.com";
const CENTRAL: &str = "storage.us-central1.rep.googleapis.com";
const BUDGET: Duration = Duration::from_millis(650);

pub(super) fn preferred(endpoint: &str) -> Option<&'static str> {
    if endpoint != crate::DEFAULT_BASE_URL {
        return None;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let result = runtime.block_on(async {
        tokio::time::timeout(BUDGET, compare(measure(WEST), measure(CENTRAL)))
            .await
            .ok()?
    });
    // A blocked system resolver must not hold up creation after the deadline.
    runtime.shutdown_background();
    result
}

// Resolve outside the timed samples. Measure the regional TCP handshake
// without sending any application bytes, credentials or filesystem names.
async fn measure(host: &str) -> Option<Duration> {
    let address = tokio::net::lookup_host((host, 443)).await.ok()?.next()?;
    let mut samples = [Duration::ZERO; 3];
    for sample in &mut samples {
        let start = Instant::now();
        let _connection = tokio::net::TcpStream::connect(address).await.ok()?;
        *sample = start.elapsed();
    }
    samples.sort_unstable();
    Some(samples[1])
}

async fn compare(
    west: impl std::future::Future<Output = Option<Duration>>,
    central: impl std::future::Future<Output = Option<Duration>>,
) -> Option<&'static str> {
    let (west, central) = tokio::join!(west, central);
    let (west, central) = (west?, central?);
    // A near tie is too sensitive to jitter. Keep the service default.
    if west.abs_diff(central) < Duration::from_millis(10) {
        return None;
    }
    Some(if west < central {
        "us-west2"
    } else {
        "us-central1"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn placement_needs_a_clear_winner_and_two_successes() {
        let ms = |n| std::future::ready(Some(Duration::from_millis(n)));
        assert_eq!(compare(ms(52), ms(121)).await, Some("us-west2"));
        assert_eq!(compare(ms(93), ms(22)).await, Some("us-central1"));
        assert_eq!(compare(ms(31), ms(25)).await, None);
        assert_eq!(compare(ms(32), async { None }).await, None);
        assert_eq!(preferred("https://custom.invalid"), None);
    }

    #[test]
    #[ignore = "contacts Google Cloud regional endpoints"]
    fn live_placement() {
        let start = Instant::now();
        let choice = preferred(crate::DEFAULT_BASE_URL);
        eprintln!("choice={choice:?} elapsed={:?}", start.elapsed());
        // A filtered network or a tie legitimately has no preference.
        assert!(start.elapsed() < BUDGET + Duration::from_millis(500));
    }
}
