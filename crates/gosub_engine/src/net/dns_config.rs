//! The DNS configuration the engine resolves by, and when it is read again.

use crate::engine::EngineContext;
use crate::net::dns_watch::DnsWatch;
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

/// Whether the environment names a proxy for the engine's connections, read as sonar's
/// `env_rules` reads it: `HTTP_PROXY` is not taken in a CGI process, `http_proxy` is.
pub(crate) fn proxy_in_use(var: impl Fn(&str) -> Option<String>) -> bool {
    let cgi = var("REQUEST_METHOD").is_some();
    let names: &[&str] = if cgi {
        &["http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
    } else {
        &[
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ]
    };
    names
        .iter()
        .any(|name| var(name).is_some_and(|value| !value.trim().is_empty()))
}

/// The configuration the network process resolves by. On unix it gets no proxy: the sandbox
/// passes it only the environment variables on its allowlist, and the proxy variables are not
/// among them, so its connections are direct and its fallback goes past none. On Windows it
/// inherits the broker's environment, proxy variables included, so the flag stays.
// Without the network process only its test calls it.
#[cfg_attr(not(feature = "process-isolation"), allow(dead_code))]
pub(crate) fn for_net_process(config: &gosub_dns::DnsConfig) -> gosub_dns::DnsConfig {
    let mut config = config.clone();
    if cfg!(unix) {
        config.proxy = false;
    }
    config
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

    /// A proxy is in use when the environment names one as sonar reads it.
    #[test]
    fn a_proxy_is_in_use_when_the_environment_names_one() {
        let with = |vars: &[(&str, &str)]| {
            let vars: std::collections::HashMap<String, String> =
                vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            proxy_in_use(|name| vars.get(name).cloned())
        };
        assert!(!with(&[]));
        assert!(!with(&[("HTTPS_PROXY", "  "), ("NO_PROXY", "*")]));
        for name in [
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            assert!(with(&[(name, "http://proxy.test:3128")]), "{name}");
        }
        // Not taken in a CGI process, where it could come from a request header.
        assert!(!with(&[
            ("REQUEST_METHOD", "GET"),
            ("HTTP_PROXY", "http://proxy.test:3128")
        ]));
        assert!(with(&[
            ("REQUEST_METHOD", "GET"),
            ("http_proxy", "http://proxy.test:3128")
        ]));
    }

    /// The network process gets no proxy flag where the sandbox leaves the proxy variables
    /// out of its environment (unix); on Windows it inherits them, and the flag.
    #[test]
    fn the_network_process_is_told_no_proxy() {
        let mut config = gosub_dns::DnsConfig::default();
        config.proxy = true;
        config.prompt = true;
        let sent = for_net_process(&config);
        assert_eq!(sent.proxy, !cfg!(unix));
        assert!(sent.prompt);
    }
}
