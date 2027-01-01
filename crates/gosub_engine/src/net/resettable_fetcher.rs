use crate::net::fetcher::Fetcher;
use parking_lot::Mutex;
use std::sync::Arc;

/// A fetcher whose connections are dropped when the DNS configuration changes. A reset can fail
/// (sonar reads the trust store again for its new client); it is then tried again each time the
/// fetcher is asked for, until it works.
#[derive(Clone)]
pub(crate) struct ResettableFetcher {
    fetcher: Arc<Fetcher>,
    /// The last reset failed: the pool still has connections from before it.
    reset_due: Arc<Mutex<bool>>,
}

impl ResettableFetcher {
    pub(crate) fn new(fetcher: Fetcher) -> Self {
        Self {
            fetcher: Arc::new(fetcher),
            reset_due: Arc::default(),
        }
    }

    /// Drop every pooled connection, now or else before the next request.
    pub(crate) fn reset_connections(&self) -> anyhow::Result<()> {
        self.reset(&mut self.reset_due.lock())
    }

    /// The fetcher, for one request: it may reset the connections first.
    pub(crate) fn get(&self) -> Arc<Fetcher> {
        // Held during the reset, so a request made meanwhile waits for the new client.
        let mut due = self.reset_due.lock();
        if *due {
            if let Err(e) = self.reset(&mut due) {
                log::debug!("still could not drop the pooled connections: {e}");
            }
        }
        Arc::clone(&self.fetcher)
    }

    fn reset(&self, due: &mut bool) -> anyhow::Result<()> {
        let result = self.fetcher.reset_connections();
        *due = result.is_err();
        result
    }
}
