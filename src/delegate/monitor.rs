use std::time::Duration;

use tokio::time::{sleep, timeout};

use crate::cdp::{CdpClient, CdpError};
use crate::gemini_dom::{DomError, DomSelectors, PageProbe};

pub(super) const GRACE: Duration = Duration::from_secs(15);
pub(super) const INITIAL_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_TIMEOUT: Duration = Duration::from_millis(2500);
const BACKOFF: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
];

pub(super) struct Observation<T> {
    pub(super) value: T,
    pub(super) recovered: bool,
}

pub(super) fn observe_page<'a>(
    cdp: &'a mut CdpClient,
    selectors: &DomSelectors,
) -> impl std::future::Future<Output = Result<Observation<PageProbe>, DomError>> + Send + 'a {
    let selectors = selectors.clone();
    async move {
        Box::pin(observe_cdp_inner(cdp, selectors, false))
            .await
            .map(|obs| Observation {
                value: obs.value.0,
                recovered: obs.recovered,
            })
    }
}

pub(super) fn observe_reply<'a>(
    cdp: &'a mut CdpClient,
    selectors: &DomSelectors,
) -> impl std::future::Future<Output = Result<Observation<(PageProbe, String)>, DomError>> + Send + 'a
{
    let selectors = selectors.clone();
    async move { Box::pin(observe_cdp_inner(cdp, selectors, true)).await }
}

async fn observe_cdp_inner(
    cdp: &mut CdpClient,
    selectors: DomSelectors,
    include_reply: bool,
) -> Result<Observation<(PageProbe, String)>, DomError> {
    let is_transient =
        |err: &DomError| matches!(err, DomError::Cdp(err) if err.is_connection_fault());
    let timed_out = |limit: Duration| {
        DomError::Cdp(CdpError::Timeout {
            method: "Runtime.evaluate".into(),
            timeout_ms: limit.as_millis() as u64,
        })
    };
    let run = async {
        let mut result = timeout(INITIAL_TIMEOUT, async {
            if include_reply {
                selectors.probe_page_with_reply(cdp).await
            } else {
                selectors
                    .probe_page(cdp)
                    .await
                    .map(|probe| (probe, String::new()))
            }
        })
        .await
        .unwrap_or_else(|_| Err(timed_out(INITIAL_TIMEOUT)));
        let mut recovered = false;
        for (attempt, delay) in BACKOFF.into_iter().enumerate() {
            let Some(err) = result.as_ref().err().filter(|err| is_transient(err)) else {
                break;
            };
            tracing::warn!(
                attempt = attempt + 1,
                delay_ms = delay.as_millis() as u64,
                include_reply,
                error = %err,
                "transient CDP observation fault; scheduling reconnect retry"
            );
            sleep(delay).await;
            result = timeout(RETRY_TIMEOUT, async {
                cdp.reconnect_for_observation(RETRY_TIMEOUT).await?;
                if include_reply {
                    selectors.probe_page_with_reply(cdp).await
                } else {
                    selectors
                        .probe_page(cdp)
                        .await
                        .map(|probe| (probe, String::new()))
                }
            })
            .await
            .unwrap_or_else(|_| Err(timed_out(RETRY_TIMEOUT)));
            recovered = true;
        }
        if recovered && result.is_ok() {
            tracing::info!(include_reply, "CDP observation recovered after reconnect");
        }
        result.map(|value| Observation { value, recovered })
    };
    timeout(GRACE, run)
        .await
        .unwrap_or_else(|_| Err(timed_out(GRACE)))
}
