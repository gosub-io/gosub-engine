//! Resolver chains built from a [`DnsConfig`].

use crate::cache::Cache;
use crate::config::{DnsConfig, Mode, SettingError};
use crate::hickory::Hickory;
use crate::overrides::Overrides;
use crate::proxy::{ByPurpose, Route};
use crate::secure::{ProxyUse, Secure};
use crate::{AskFallback, Name, Proxies, Purpose, ResolveError, Resolver, Resolving, System};
use std::sync::Arc;

/// The two resolvers [`build`] gives, over one upstream: they share its connections and its
/// outage state, which hold no names. With proxies there is a second upstream, for the names
/// of the proxies.
#[derive(Clone)]
pub struct Chains {
    /// Overrides, then the cache, then the upstream.
    pub cached: Arc<dyn Resolver>,
    /// Overrides, then the upstream: nothing it looks up is kept, by this crate. In `system`
    /// mode the operating system may still keep it (systemd-resolved, nscd, the macOS
    /// resolver), and in `doh` and `dot` mode too while their server is unreachable, with a
    /// silent fallback or once the user allowed the fallback. The addresses of a proxy the
    /// queries go through are kept, as those of the DNS server are.
    pub uncached: Arc<dyn Resolver>,
}

/// The resolvers `config` describes. With errors they refuse every name they are asked with
/// [`ResolveError::Misconfigured`]: never [`System`] instead, or a user who chose an encrypted
/// upstream and mistyped it would resolve in plaintext without knowing. IP literals and
/// `localhost` still answer, as [`lookup`](crate::lookup) never asks a resolver for them. So do
/// the overrides.
pub fn build(config: &DnsConfig) -> Chains {
    build_asking(config, None, None)
}

/// [`build`], with `ask` to put the question to the user when `dns.remote.fallback` is `ask`
/// and [`DnsConfig::prompt`] is set. Without either, `ask` acts as `off`. The DNS servers are
/// reached through `proxies` in every mode but `system`.
pub fn build_asking(
    config: &DnsConfig,
    ask: Option<Arc<dyn AskFallback>>,
    proxies: Option<Arc<dyn Proxies>>,
) -> Chains {
    build_asking_with(config, ask, proxies, Arc::new(System))
}

/// [`build_asking`], with `system` as the resolver a DoH or DoT lookup falls back to: for tests.
pub fn build_asking_with(
    config: &DnsConfig,
    ask: Option<Arc<dyn AskFallback>>,
    proxies: Option<Arc<dyn Proxies>>,
    system: Arc<dyn Resolver>,
) -> Chains {
    for warning in config.warnings() {
        log::warn!("dns: {warning}");
    }
    let ask = ask.filter(|_| config.prompt);
    let Some(proxies) = proxies.filter(|_| config.mode != Mode::System && config.errors().is_empty()) else {
        let proxy = ProxyUse {
            in_use: config.proxy,
            ..ProxyUse::default()
        };
        return build_over(config, upstream(config, ask, proxy, system));
    };
    // The proxies' own names are looked up directly, by a resolver that shares nothing with
    // the other one: a server that cannot be reached one way may well be the other way.
    let names = Arc::default();
    let proxy = |route| ProxyUse {
        in_use: true,
        route,
        names: Arc::clone(&names),
    };
    let direct = upstream(config, ask.clone(), proxy(None), Arc::clone(&system));
    let own = build_over(config, direct);
    let server = config.remote.server.as_ref();
    let route = Arc::new(Route::new(
        proxies,
        Arc::clone(&own.cached),
        server.map(|server| server.name.clone()),
        config.mode == Mode::Doh,
    ));
    let through = build_over(config, upstream(config, ask, proxy(Some(Arc::clone(&route))), system));
    // Above the caches: an answer that came through the proxy is not one for the proxy's name.
    let both = |through, direct| -> Arc<dyn Resolver> {
        Arc::new(ByPurpose {
            through,
            direct,
            route: Arc::clone(&route),
        })
    };
    Chains {
        cached: both(through.cached, Arc::clone(&own.cached)),
        uncached: both(through.uncached, Arc::clone(&own.uncached)),
    }
}

/// [`build`], with `upstream` in place of the one `config` names: for tests.
pub fn build_over(config: &DnsConfig, upstream: Arc<dyn Resolver>) -> Chains {
    let cache: Arc<dyn Resolver> = Arc::new(Cache::new(Arc::clone(&upstream), config.cache));
    // Above the cache, so an edit to one applies at once.
    let overrides = |next: Arc<dyn Resolver>| -> Arc<dyn Resolver> {
        if config.overrides.is_empty() {
            return next;
        }
        Arc::new(Overrides::new(config.overrides.clone(), next))
    };
    Chains {
        cached: overrides(cache),
        uncached: overrides(upstream),
    }
}

/// The resolver for names the overrides don't answer.
fn upstream(
    config: &DnsConfig,
    ask: Option<Arc<dyn AskFallback>>,
    proxy: ProxyUse,
    system: Arc<dyn Resolver>,
) -> Arc<dyn Resolver> {
    if config.errors().is_empty() {
        return match config.mode {
            Mode::System => Arc::new(System),
            Mode::Nameservers => match Hickory::new(&config.remote, proxy.route) {
                Ok(hickory) => Arc::new(hickory),
                Err(reason) => {
                    log::error!("dns: the nameservers cannot be used, names will not resolve: {reason}");
                    Arc::new(Misconfigured(reason))
                }
            },
            Mode::Doh | Mode::Dot => match Secure::new(&config.remote, config.mode == Mode::Doh, ask, proxy, system) {
                Ok(secure) => Arc::new(secure),
                Err(reason) => {
                    log::error!("dns: the DNS server cannot be used, names will not resolve: {reason}");
                    Arc::new(Misconfigured(reason))
                }
            },
        };
    }
    let reason = config
        .errors()
        .iter()
        .map(SettingError::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    // Here, where the resolver is built, so once and not for every name.
    log::error!("dns: the settings cannot be used, names will not resolve: {reason}");
    Arc::new(Misconfigured(reason))
}

/// Refuses every name: the settings it was to be built from are wrong.
struct Misconfigured(String);

impl Resolver for Misconfigured {
    fn resolve(&self, _name: &Name, _purpose: Purpose) -> Resolving {
        let error = ResolveError::Misconfigured(self.0.clone());
        Box::pin(async move { Err(error) })
    }

    fn blocks(&self, _name: &Name) -> bool {
        false
    }

    fn flush(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::{server_of, Settings};
    use crate::config::Fallback;
    use crate::test_server::closed_port;
    use crate::testing::{pending, Fake};
    use crate::{lookup, FallbackReason, OverrideTable, Source};
    use parking_lot::Mutex;
    use std::net::{IpAddr, Ipv4Addr};

    /// The overrides answer before the nameservers.
    #[tokio::test]
    async fn the_overrides_answer_before_the_nameservers() {
        let config = Settings::new(&[
            ("dns.mode", "nameservers"),
            // Nothing listens there: the lookup would fail if it were asked.
            ("dns.remote.nameservers", "127.0.0.1:9"),
            ("dns.remote.use_hosts_file", "false"),
            ("dns.local.table", "a.test=192.0.2.7"),
        ])
        .config_with(&[], &Mutex::default());
        let answer = lookup(&*build(&config).cached, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(answer.source, Source::Override);
    }

    /// A mode this engine does not have, as a newer one could have stored, or a store edited
    /// by hand: the setting is named, and nothing falls back to the system resolver.
    #[tokio::test]
    async fn an_unknown_mode_is_an_error_and_only_upstream_lookups_fail() {
        for mode in ["doq", "", "true", "System"] {
            let config = Settings::new(&[("dns.mode", mode)]).config();
            assert_eq!(
                config.errors(),
                [SettingError {
                    setting: "dns.mode".into(),
                    problem: format!("'{mode}' is not a mode this engine has"),
                }],
                "{mode:?}"
            );
            let resolver = build(&config).cached;
            let err = lookup(&*resolver, "example.test", Purpose::Page).await.unwrap_err();
            assert_eq!(
                err,
                ResolveError::Misconfigured(format!("dns.mode: '{mode}' is not a mode this engine has")),
                "{mode:?}"
            );
            let proxy = lookup(&*resolver, "proxy.test", Purpose::Proxy).await.unwrap_err();
            assert!(matches!(proxy, ResolveError::Misconfigured(_)), "{proxy:?}");
            // Neither needs an upstream.
            let literal = lookup(&*resolver, "127.0.0.1", Purpose::Page).await.unwrap();
            assert_eq!(literal.source, Source::Literal);
            let localhost = lookup(&*resolver, "localhost", Purpose::Page).await.unwrap();
            assert_eq!(localhost.source, Source::Localhost);
        }
    }

    /// Overrides work in every mode, and still answer when the settings have errors.
    #[tokio::test]
    async fn the_overrides_answer_whatever_the_mode() {
        for mode in ["system", "doq"] {
            let config = Settings::new(&[
                ("dns.mode", mode),
                ("dns.local.table", "a.test=127.0.0.1,b.test=,c.test=1.2.3"),
            ])
            .config();
            let warnings: Vec<String> = config.warnings().iter().map(ToString::to_string).collect();
            assert_eq!(
                warnings,
                ["dns.local.table: 'c.test=1.2.3' is left out: not an IP address"],
                "{mode}"
            );
            let resolver = build(&config).cached;
            let answer = lookup(&*resolver, "a.test", Purpose::Page).await.unwrap();
            assert_eq!(answer.source, Source::Override, "{mode}");
            let blocked = lookup(&*resolver, "b.test", Purpose::Page).await.unwrap_err();
            assert_eq!(blocked, ResolveError::Blocked, "{mode}");
        }
        let config = Settings::new(&[("dns.mode", "doq"), ("dns.local.table", "a.test=127.0.0.1")]).config();
        let err = lookup(&*build(&config).cached, "other.test", Purpose::Page)
            .await
            .unwrap_err();
        assert!(matches!(err, ResolveError::Misconfigured(_)), "{err:?}");
        // A bad table entry is a warning, not an error.
        assert!(Settings::new(&[("dns.local.table", "junk")])
            .config()
            .errors()
            .is_empty());
    }

    /// Asks nothing it is not asked: records the hosts of the questions, leaves them open.
    #[derive(Default)]
    struct Asker {
        asked: Mutex<Vec<String>>,
        /// Whether each question said a proxy is in use.
        proxies: Mutex<Vec<bool>>,
        /// Kept unanswered.
        replies: Mutex<Vec<crate::FallbackReply>>,
    }

    impl AskFallback for Asker {
        fn ask(&self, question: crate::FallbackQuestion, reply: crate::FallbackReply) {
            self.asked.lock().push(question.host);
            self.proxies.lock().push(question.proxy);
            self.replies.lock().push(reply);
        }
    }

    /// `ask` is a fallback mode. It asks only when the embedder says something answers
    /// (`prompt`); without that, or without an asker, it fails as `off` does. The question says
    /// whether a proxy is in use as `proxy` does.
    #[tokio::test]
    async fn ask_asks_only_with_a_prompt() {
        // The DoH server refuses the connection.
        let (_closed, port) = closed_port().unwrap();
        let url: &'static str = format!("https://dns.test:{port}/q").leak();
        let settings = Settings::new(&[
            ("dns.mode", "doh"),
            ("dns.remote.doh.url", url),
            ("dns.remote.bootstrap", "127.0.0.1"),
            ("dns.remote.fallback", "ask"),
            // Windows reports the refusal only after about 2 s.
            ("dns.remote.timeout", "5"),
        ]);
        let mut config = settings.config();
        assert!(config.errors().is_empty(), "{:?}", config.errors());
        assert_eq!(server_of(&config).fallback, Fallback::Ask);

        for (prompt, asker, proxy) in [
            (false, true, false),
            (true, false, false),
            (true, true, false),
            (true, true, true),
        ] {
            config.prompt = prompt;
            config.proxy = proxy;
            let ask = Arc::new(Asker::default());
            let system: Arc<dyn Resolver> = Arc::new(Misconfigured("the system resolver was asked".into()));
            let chains = build_asking_with(
                &config,
                asker.then(|| ask.clone() as Arc<dyn AskFallback>),
                None,
                system,
            );
            let result = lookup(&*chains.uncached, "a.test", Purpose::Page).await;
            if prompt && asker {
                assert_eq!(result, Err(pending(FallbackReason::Unreachable)));
                assert_eq!(*ask.asked.lock(), ["a.test"]);
                assert_eq!(*ask.proxies.lock(), [proxy]);
            } else {
                assert!(
                    matches!(result, Err(ResolveError::Upstream(_))),
                    "prompt {prompt}, asker {asker}: {result:?}"
                );
                assert!(ask.asked.lock().is_empty());
            }
        }
    }

    /// The overrides sit above the cache in the chain `build` gives: an override's answer is
    /// never kept, so it takes no place from an upstream answer.
    #[tokio::test]
    async fn an_override_answer_is_never_cached() {
        let config = Settings::new(&[
            ("dns.local.table", "pinned.test=192.0.2.9"),
            ("dns.cache.max_entries", "1"),
        ])
        .config();
        let upstream = Fake::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)));
        let cached = build_over(&config, upstream.clone()).cached;
        lookup(&*cached, "a.test", Purpose::Page).await.unwrap();
        for _ in 0..2 {
            let pinned = lookup(&*cached, "pinned.test", Purpose::Page).await.unwrap();
            assert_eq!(pinned.source, Source::Override);
            assert!(!pinned.cached);
        }
        assert!(lookup(&*cached, "a.test", Purpose::Page).await.unwrap().cached);
        assert_eq!(upstream.asked().len(), 1);
    }

    /// One upstream under both chains: the cached one asks it once for a name, the other every
    /// time and keeps nothing the cached one could find. The overrides answer in both.
    #[tokio::test]
    async fn build_gives_a_cached_and_an_uncached_chain_over_one_upstream() {
        let config = Settings::new(&[("dns.local.table", "pinned.test=192.0.2.9")]).config();
        let upstream = Fake::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)));
        let chains = build_over(&config, upstream.clone());
        for _ in 0..2 {
            let answer = lookup(&*chains.uncached, "a.test", Purpose::Page).await.unwrap();
            assert!(!answer.cached);
        }
        assert_eq!(upstream.asked().len(), 2);
        assert!(!lookup(&*chains.cached, "a.test", Purpose::Page).await.unwrap().cached);
        assert!(lookup(&*chains.cached, "a.test", Purpose::Page).await.unwrap().cached);
        assert_eq!(upstream.asked().len(), 3);
        // The uncached chain does not read what the cached one keeps.
        assert!(!lookup(&*chains.uncached, "a.test", Purpose::Page).await.unwrap().cached);
        assert_eq!(upstream.asked().len(), 4);
        for chain in [&chains.cached, &chains.uncached] {
            let pinned = lookup(&**chain, "pinned.test", Purpose::Page).await.unwrap();
            assert_eq!(pinned.source, Source::Override);
        }
        chains.cached.flush();
        assert_eq!(upstream.flushed(), 1);
        assert!(!lookup(&*chains.cached, "a.test", Purpose::Page).await.unwrap().cached);
    }

    /// The overrides sit above the cache: a name the cache holds an upstream answer for is
    /// answered by an override of it.
    #[tokio::test]
    async fn an_override_answers_before_a_cached_answer() {
        let config = Settings::new(&[]).config();
        let upstream = Fake::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)));
        let cache = build_over(&config, upstream.clone()).cached;
        lookup(&*cache, "a.test", Purpose::Page).await.unwrap();
        assert!(lookup(&*cache, "a.test", Purpose::Page).await.unwrap().cached);
        let (table, _) = OverrideTable::parse("a.test=192.0.2.9");
        let edited = Overrides::new(table, cache);
        let answer = lookup(&edited, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(answer.source, Source::Override);
        assert_eq!(answer.addrs, ["192.0.2.9:0".parse().unwrap()]);
        assert_eq!(upstream.asked().len(), 1);
    }
}
