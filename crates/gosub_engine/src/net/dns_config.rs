//! The DNS configuration the engine resolves by, and when it is read again.

use crate::engine::EngineContext;
use crate::net::dns_watch::DnsWatch;
use crate::net::proxy_vars::ProxyVars;
use std::path::PathBuf;
use std::sync::Arc;

/// The `dns.*` settings, with what the engine adds: whether a proxy is in use, and whether the
/// embedder answers the fallback question.
pub(crate) fn engine_dns_config(engine_ctx: &EngineContext, files: &gosub_dns::SystemFiles) -> gosub_dns::DnsConfig {
    engine_dns_config_with(engine_ctx, files, |name| std::env::var(name).ok())
}

/// [`engine_dns_config`] with `var` in place of the environment.
pub(crate) fn engine_dns_config_with(
    engine_ctx: &EngineContext,
    files: &gosub_dns::SystemFiles,
    var: impl Fn(&str) -> Option<String>,
) -> gosub_dns::DnsConfig {
    let mut config = crate::net::fetcher::dns_config_from(&engine_ctx.config_store, files);
    config.proxy = proxy_in_use(var);
    config.prompt = engine_ctx.dns_fallback.enabled();
    config
}

/// Whether the environment names a proxy for the engine's connections.
pub(crate) fn proxy_in_use(var: impl Fn(&str) -> Option<String>) -> bool {
    ProxyVars::read(var).names_one()
}

/// The proxies of `vars` for the resolver. The unit tests' servers are on this machine, not
/// behind its proxy.
pub(crate) fn dns_proxies(vars: &ProxyVars) -> Option<Arc<dyn gosub_dns::Proxies>> {
    vars.for_dns().filter(|_| cfg!(not(test)))
}

/// [`dns_proxies`] for a resolver that asks through the engine's prompt, which hears their
/// names.
pub(crate) fn prompted_proxies(engine_ctx: &EngineContext, vars: &ProxyVars) -> Option<Arc<dyn gosub_dns::Proxies>> {
    engine_ctx.dns_fallback.add_proxies(&vars.dns_proxy_hosts());
    dns_proxies(vars)
}

/// What a resolver in this process puts the fallback question through.
pub(crate) fn asker(engine_ctx: &EngineContext) -> Arc<dyn gosub_dns::AskFallback> {
    engine_ctx.dns_fallback.asker(engine_ctx.event_tx.clone())
}

/// How long the DNS configuration waits after a system file changed before it is read again:
/// a file is often written in more than one go.
const DNS_SETTLE: std::time::Duration = std::time::Duration::from_millis(200);

/// How long until a watch on the system files that could not be set is tried again, and
/// the files are read again with it.
const DNS_WATCH_RETRY: std::time::Duration = std::time::Duration::from_secs(30);

/// Sets `due` to `at`, unless it is due before that: a change waits from the first event,
/// and not for a retry further off.
fn sooner(due: &mut Option<tokio::time::Instant>, at: tokio::time::Instant) {
    *due = Some(due.map_or(at, |due| due.min(at)));
}

/// When the DNS configuration is read again: the watch on the system files it was read from,
/// and the time the next read is due.
pub(crate) struct DnsReload {
    watch: DnsWatch,
    due: Option<tokio::time::Instant>,
    /// Called on a change to a watched file.
    changed: Arc<dyn Fn() + Send + Sync>,
}

impl DnsReload {
    pub(crate) fn new(changed: impl Fn() + Send + Sync + 'static) -> DnsReload {
        DnsReload {
            watch: DnsWatch::default(),
            due: None,
            changed: Arc::new(changed),
        }
    }

    /// Watches `files`. The files were read before the watch was set: they are read again
    /// once it is, so a change in between is not missed. Also when a symlinked file points
    /// elsewhere now. A watch that could not be set is tried again later, with the files read
    /// again.
    pub(crate) fn rewatch(&mut self, files: &[PathBuf]) {
        let changed = Arc::clone(&self.changed);
        if self.watch.update(files, move || changed()) {
            let wait = if self.watch.failed() {
                DNS_WATCH_RETRY
            } else {
                DNS_SETTLE
            };
            sooner(&mut self.due, tokio::time::Instant::now() + wait);
        }
    }

    /// A watched file changed: read it once it settled.
    pub(crate) fn files_changed(&mut self) {
        sooner(&mut self.due, tokio::time::Instant::now() + DNS_SETTLE);
    }

    /// When the next read is due, if one is.
    pub(crate) fn due(&self) -> Option<tokio::time::Instant> {
        self.due
    }

    /// The read that was due is made now.
    pub(crate) fn taken(&mut self) {
        self.due = None;
    }
}

/// One command for a burst of settings changes, until the loop takes it.
#[derive(Default)]
pub(crate) struct OneQueued(parking_lot::Mutex<bool>);

impl OneQueued {
    /// Calls `send` unless a command is queued already. Under the lock: a caller that finds
    /// one queued returns only once it was sent, so a request it makes next queues behind it.
    pub(crate) fn send(&self, send: impl FnOnce()) {
        let mut queued = self.0.lock();
        if !*queued {
            *queued = true;
            send();
        }
    }

    /// The command was taken: the next change sends another.
    pub(crate) fn taken(&self) {
        *self.0.lock() = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A file change while a retry of the watch is due later is read after the settle, not
    /// at the retry; a second change does not push the read further out.
    #[test]
    fn a_change_is_read_before_a_later_retry() {
        let now = tokio::time::Instant::now();
        let mut due = Some(now + DNS_WATCH_RETRY);
        sooner(&mut due, now + DNS_SETTLE);
        assert_eq!(due, Some(now + DNS_SETTLE));
        sooner(&mut due, now + DNS_SETTLE * 2);
        assert_eq!(due, Some(now + DNS_SETTLE));
        let mut none = None;
        sooner(&mut none, now + DNS_SETTLE);
        assert_eq!(none, Some(now + DNS_SETTLE));
    }

    /// A second change made while the first one's command is not queued yet waits for it: a
    /// request it makes next cannot overtake the command.
    #[test]
    fn a_change_waits_for_the_command_queued_for_an_earlier_one() {
        let queued = Arc::new(OneQueued::default());
        let (sending, sending_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let first = std::thread::spawn({
            let queued = Arc::clone(&queued);
            move || {
                queued.send(|| {
                    sending.send(()).unwrap();
                    release_rx.recv().unwrap();
                })
            }
        });
        sending_rx.recv().unwrap();

        let (done, done_rx) = std::sync::mpsc::channel();
        let second = std::thread::spawn({
            let queued = Arc::clone(&queued);
            move || {
                queued.send(|| panic!("a second command for the same burst"));
                done.send(()).unwrap();
            }
        });
        assert!(
            done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "a change returned before the command for it was queued"
        );
        release.send(()).unwrap();
        assert!(done_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        first.join().unwrap();
        second.join().unwrap();

        queued.taken();
        let (sent, sent_rx) = std::sync::mpsc::channel();
        queued.send(move || sent.send(()).unwrap());
        assert!(sent_rx.try_recv().is_ok(), "no command after the last one was taken");
    }
}
