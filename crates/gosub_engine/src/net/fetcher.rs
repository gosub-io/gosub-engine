pub use gosub_sonar::net::fetcher::{Fetcher, FetcherConfig};
pub use gosub_sonar::net::fetcher_context::FetcherContext;

/// Build a [`FetcherConfig`] from the engine's settings store.
///
/// Deliberately an engine-side free function rather than a `FetcherConfig::from_config` method on
/// the gosub-sonar type: that would force sonar to know engine-specific setting keys. Any knob not
/// present falls back to [`FetcherConfig::default`] (the gosub-sonar defaults, including the user
/// agent).
pub fn fetcher_config_from(cfg: &gosub_config::Config) -> FetcherConfig {
    zone_settings(cfg).fetcher_config()
}

/// The settings for a zone's fetchers in this process.
pub(crate) fn zone_settings(cfg: &gosub_config::Config) -> FetcherSettings {
    // Runs on each zone's first fetch; the DNS settings are not needed here, and parsing a
    // large override table every time would be wasted work.
    FetcherSettings::with_dns(cfg, gosub_dns::DnsConfig::default())
}

/// The `dns.*` settings, with the system files they need read from `files`.
pub(crate) fn dns_config_from(cfg: &gosub_config::Config, files: &gosub_dns::SystemFiles) -> gosub_dns::DnsConfig {
    // `value_string` because `get_string` warns on a setting that is not a string, and
    // dns.local.* are a bool and a map.
    gosub_dns::DnsConfig::from_settings_in(
        |key| match cfg.get(key) {
            Ok(Some(value)) => value.value_string(),
            Ok(None) => String::new(),
            Err(err) => {
                log::warn!("config error: {err}");
                String::new()
            }
        },
        files,
    )
}

/// Kept free in the message that carries the DNS configuration, for the other settings in it.
#[cfg(feature = "process-isolation")]
const OTHER_SETTINGS_LEN: u64 = 1024 * 1024;

/// Shortens the hosts file in `dns` until the network process can be sent it, at its start and
/// on a later change. Only for what is sent: a resolver in this process takes the whole file.
/// The override table is bounded where it is read.
#[cfg(feature = "process-isolation")]
pub(crate) fn fit_message(mut dns: gosub_dns::DnsConfig) -> gosub_dns::DnsConfig {
    let max = u64::from(gosub_ipc::MAX_FRAME_LEN) - OTHER_SETTINGS_LEN;
    match gosub_ipc::frame_len(&dns) {
        Ok(len) if len > max => {
            // Logged here: the network process has no log of its own.
            if dns.shorten_hosts((len - max) as usize) {
                if let Some(warning) = dns.warnings().last() {
                    log::warn!("network process: {warning}");
                }
            }
        }
        _ => {}
    }
    dns
}

/// What the `net.*` and `dns.*` settings set on a fetcher, as read from the settings store.
///
/// Plain values, so the network process can be handed them over its link: it has no settings
/// store of its own, and its fetchers have to send the same `User-Agent`, keep the same
/// limits and resolve names the same way as the in-process ones.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FetcherSettings {
    pub user_agent: String,
    pub global_slots: usize,
    pub h1_per_origin: usize,
    pub h2_per_origin: usize,
    pub connect_timeout: std::time::Duration,
    pub req_timeout: std::time::Duration,
    pub read_idle_timeout: std::time::Duration,
    pub total_body_timeout: Option<std::time::Duration>,
    /// What the resolver is built from ([`gosub_dns::build`]), errors included: the network
    /// process has to fail closed on the same settings the broker does.
    pub dns: gosub_dns::DnsConfig,
    /// The proxy variables and the system's proxy as the broker read them: the network process
    /// cannot see its own.
    pub proxy: crate::net::proxy_vars::ProxyVars,
}

impl FetcherSettings {
    /// The settings from `cfg`, the system files read from where they are. Without the proxy
    /// and the prompt the engine adds to the DNS configuration: for tests.
    #[cfg(any(test, feature = "testing"))]
    pub fn from_config(cfg: &gosub_config::Config) -> Self {
        Self::with_dns(cfg, dns_config_from(cfg, &gosub_dns::SystemFiles::default()))
    }

    /// The `net.*` settings from `cfg` and the proxy from the environment or the system, with
    /// `dns` read already.
    pub(crate) fn with_dns(cfg: &gosub_config::Config, dns: gosub_dns::DnsConfig) -> Self {
        use std::time::Duration;

        // A body timeout of 0 means "no limit".
        let body_secs = cfg.get_uint("net.timeout.body_secs");
        // An empty net.user_agent (the default) means the computed compat UA.
        let user_agent = cfg.get_string("net.user_agent");
        let user_agent = if user_agent.is_empty() {
            default_user_agent(None)
        } else {
            user_agent
        };
        Self {
            user_agent,
            global_slots: cfg.get_uint("net.http.global_slots"),
            h1_per_origin: cfg.get_uint("net.http.per_origin_h1"),
            h2_per_origin: cfg.get_uint("net.http.per_origin_h2"),
            connect_timeout: Duration::from_secs(cfg.get_uint("net.timeout.connect_secs") as u64),
            req_timeout: Duration::from_secs(cfg.get_uint("net.timeout.request_secs") as u64),
            read_idle_timeout: Duration::from_secs(cfg.get_uint("net.timeout.read_idle_secs") as u64),
            total_body_timeout: (body_secs > 0).then(|| Duration::from_secs(body_secs as u64)),
            dns,
            proxy: crate::net::proxy_vars::ProxyVars::in_use(),
        }
    }

    /// The resolver these settings make, with `ask` for its questions to the user.
    #[cfg(feature = "process-isolation")]
    pub(crate) fn dns_chains(
        &self,
        dns: &gosub_dns::DnsConfig,
        ask: Option<std::sync::Arc<dyn gosub_dns::AskFallback>>,
    ) -> gosub_dns::Chains {
        gosub_dns::build_asking(dns, ask, crate::net::dns_config::dns_proxies(&self.proxy))
    }

    /// The fetcher configuration these settings make, before [`reach_config`].
    pub fn fetcher_config(&self) -> FetcherConfig {
        FetcherConfig {
            global_slots: self.global_slots,
            user_agent: Some(self.user_agent.clone()),
            h1_per_origin: self.h1_per_origin,
            h2_per_origin: self.h2_per_origin,
            connect_timeout: self.connect_timeout,
            req_timeout: self.req_timeout,
            read_idle_timeout: self.read_idle_timeout,
            total_body_timeout: self.total_body_timeout,
            // Set by `reach_config`, which puts the policy in front of the engine's resolver.
            dns_resolver: None,
            // The unit tests' servers are on this machine, not behind its proxy.
            #[cfg(test)]
            proxy: gosub_sonar::ProxyConfig::Disabled,
            #[cfg(not(test))]
            proxy: self.proxy.for_http(),
            ..FetcherConfig::default()
        }
    }
}

/// The settings' own defaults: what an engine nobody configured sends.
impl Default for FetcherSettings {
    fn default() -> Self {
        let cfg = crate::engine::settings_store::default_config();
        Self::with_dns(&cfg, dns_config_from(&cfg, &gosub_dns::SystemFiles::default()))
    }
}

/// Platform parenthetical for the User-Agent, matching what mainstream browsers
/// report on each OS (macOS is frozen at 10_15_7 industry-wide, Windows at NT 10.0).
fn ua_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows NT 10.0; Win64; x64"
    } else if cfg!(target_os = "macos") {
        "Macintosh; Intel Mac OS X 10_15_7"
    } else if cfg!(target_arch = "aarch64") {
        "X11; Linux aarch64"
    } else {
        "X11; Linux x86_64"
    }
}

/// Compat-shaped `User-Agent` for this engine build:
///
/// `Mozilla/5.0 (<platform>) AppleWebKit/537.36 (KHTML, like Gecko) Gosub/<version>`
///
/// The `Mozilla/5.0` prefix, platform parenthetical and frozen WebKit token are the
/// lies every browser tells so sniffers serve modern markup instead of the legacy
/// path; `Gosub/<version>` is the honest engine identity. `product` appends the
/// embedder's token (e.g. `"Beacon/0.1.0"`) in the position sniffers expect a
/// browser name. Used whenever the `net.user_agent` setting is empty.
pub fn default_user_agent(product: Option<&str>) -> String {
    let base = format!(
        "Mozilla/5.0 ({}) AppleWebKit/537.36 (KHTML, like Gecko) Gosub/{}",
        ua_platform(),
        env!("CARGO_PKG_VERSION"),
    );
    match product {
        Some(product) => format!("{base} {product}"),
        None => base,
    }
}

use crate::engine::types::{EventChannel, ResourceChannel};
use crate::net::emitter::engine_event_emitter::EngineEventEmitter;
use crate::net::emitter::null_emitter::NullEmitter;
use crate::net::req_ref_tracker::{RequestRefTracker, RequestReferenceMap, REF_REGISTRY};
use crate::net::security::{Role, SecurityRecorder};
use crate::net::ssrf::{AddressSpace, ProxyNames};
use crate::net::types::{Initiator as EngineInitiator, ResourceKind as EngineResourceKind};
use gosub_sonar::net::observer::NetObserver;
use gosub_sonar::net::types::{Initiator, ResourceKind};
use gosub_sonar::types::RequestId;
use parking_lot::RwLock;
use std::sync::Arc;

/// Engine-side implementation of FetcherContext.
/// Bridges the net-layer Fetcher to engine events and tab tracking.
///
/// The fetcher hands us the opaque sonar-side reference tags; we resolve them back to the
/// engine's rich [`RequestReference`](crate::net::req_ref_tracker::RequestReference) via
/// [`REF_REGISTRY`] before touching engine state.
pub struct EngineNetContext {
    /// Per-resource events go to the resource stream; throttled navigation and download
    /// progress goes to the control bus.
    pub resource_tx: ResourceChannel,
    pub event_tx: EventChannel,
    pub request_reference_map: Arc<RwLock<RequestReferenceMap>>,
    pub request_ref_tracker: Arc<RequestRefTracker>,
    /// Each tab's jar and document: what the cookie hooks answer from, hop by
    /// hop, for the tab a request's reference belongs to.
    pub tab_identities: Arc<crate::net::tab_identity::TabIdentityRegistry>,
    /// The address space of the documents this fetcher serves subresources
    /// for: anything more private is refused at every hop (see
    /// [`crate::net::ssrf`]). A name is judged by the policy its lookup goes
    /// through ([`reach_config`]); this judges the IP literals, which are looked
    /// up by no one. `Loopback`, which also serves navigations, refuses only names the
    /// user blocked.
    pub reach: AddressSpace,
    /// The proxies this fetcher goes through, whose names a page may not ask for.
    pub proxies: ProxyNames,
    /// The resolver of this fetcher, for the names the user blocked: a proxy knows nothing of
    /// those.
    pub dns: Arc<dyn gosub_dns::Resolver>,
}

/// The configuration of a fetcher that serves documents in `reach`: `cfg`
/// resolving through `dns` behind the policy for `reach`, which fails closed on
/// any answer beyond it and, being the only resolver the client has, cannot be
/// rebound around. Nothing is beyond `Loopback`, but it resolves through the same
/// `dns`, so a navigation and its subresources look names up alike.
///
/// Sonar reports each lookup through the policy (`DnsResolved`), and the
/// `net.dns` timings are made of those reports.
pub fn reach_config(cfg: &FetcherConfig, reach: AddressSpace, dns: &Arc<dyn gosub_dns::Resolver>) -> FetcherConfig {
    FetcherConfig {
        dns_resolver: Some(Arc::new(
            crate::net::ssrf::ReachPolicy::new(Arc::clone(dns), reach).with_proxies(ProxyNames::of(&cfg.proxy)),
        )),
        ..cfg.clone()
    }
}

/// The observer that reports a request to the embedder: the engine's emitter
/// for the tab the request's reference belongs to, wrapped for timing where
/// that is compiled in. Nothing (a null observer) for a reference no tab
/// owns. Shared by the in-process fetcher, which asks per request, and the
/// network-process dispatch, which has no fetcher to ask it.
///
/// `background` is a revalidation the fetcher started itself: reported on a
/// row of its own, but not as its reference's progress or timing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn observer_for_request(
    resource_tx: &ResourceChannel,
    event_tx: &EventChannel,
    request_reference_map: &Arc<RwLock<RequestReferenceMap>>,
    reference: gosub_sonar::RequestReference,
    req_id: RequestId,
    kind: ResourceKind,
    initiator: Initiator,
    background: bool,
) -> Arc<dyn NetObserver + Send + Sync> {
    let Some(reference) = REF_REGISTRY.from_net(reference) else {
        log::trace!("Cannot resolve net reference {:?} to an engine reference", reference);
        return Arc::new(NullEmitter) as Arc<dyn NetObserver + Send + Sync>;
    };

    // Recover the rich (kind, initiator) pair registered when the request was built;
    // sonar only carries its own coarse classification through the pipeline.
    let (kind, initiator) = REF_REGISTRY
        .request_meta(req_id)
        .unwrap_or_else(|| (EngineResourceKind::from_net(kind), EngineInitiator::from_net(initiator)));

    let tab_id = request_reference_map.read().get(&reference).copied();
    let Some(tab_id) = tab_id else {
        log::trace!("Cannot find the request reference for reference {:?}", reference);
        return Arc::new(NullEmitter) as Arc<dyn NetObserver + Send + Sync>;
    };
    let emitter = EngineEventEmitter::new(
        tab_id,
        req_id,
        reference,
        resource_tx.clone(),
        event_tx.clone(),
        kind,
        initiator,
    );
    let emitter = if background { emitter.in_background() } else { emitter };
    let observer = Arc::new(emitter) as Arc<dyn NetObserver + Send + Sync>;

    // The tab's security state reads the same events. A navigation's document request
    // is its document; anything else its page loads is a subresource. A background
    // revalidation changes neither.
    let role = match reference {
        _ if background => None,
        crate::net::req_ref_tracker::RequestReference::Navigation(nav_id)
            if matches!(kind, EngineResourceKind::Document) =>
        {
            Some(Role::Document(nav_id))
        }
        crate::net::req_ref_tracker::RequestReference::Navigation(nav_id) => Some(Role::Subresource(Some(nav_id))),
        crate::net::req_ref_tracker::RequestReference::Document(_) => {
            Some(Role::Subresource(REF_REGISTRY.request_navigation(req_id)))
        }
        _ => None,
    };
    let observer = match role {
        Some(role) => SecurityRecorder::wrap(observer, tab_id, role, kind, event_tx),
        None => observer,
    };

    // Timing decorates the emitter rather than replacing it: it reads the
    // fetch timings off each event in passing and forwards the event on.
    // With the feature off no wrapper is built and sonar emits into exactly
    // what it does today.
    #[cfg(feature = "timing")]
    let observer = {
        // Only the main document's request is referenced by its navigation;
        // sub-resources reference a Document, which carries no navigation, so
        // they record unattributed rather than against a guessed one.
        // A background revalidation is no part of the navigation it refreshes.
        let scope = match reference {
            crate::net::req_ref_tracker::RequestReference::Navigation(nav_id) if !background => {
                Some(gosub_shared::timing::ScopeId(nav_id.0))
            }
            _ => None,
        };
        Arc::new(crate::net::emitter::timing_emitter::TimingEmitter::wrap(
            observer, kind, scope,
        )) as Arc<dyn NetObserver + Send + Sync>
    };

    observer
}

impl EngineNetContext {
    /// The identity of the tab a request's reference belongs to, and the
    /// engine reference itself. A navigation's reference is shared by its own
    /// request and the loads of the document it produces, so it alone does not
    /// say which a request is (see `TabIdentity::cookie_context`).
    fn identity_for(
        &self,
        reference: gosub_sonar::RequestReference,
    ) -> Option<(
        crate::net::tab_identity::TabIdentity,
        crate::net::req_ref_tracker::RequestReference,
    )> {
        let reference = REF_REGISTRY.from_net(reference)?;
        let tab_id = self.request_reference_map.read().get(&reference).copied()?;
        let identity = self.tab_identities.get(tab_id)?;
        Some((identity, reference))
    }
}

/// Run `f`, which may block on a jar that answers over IPC (the vault), from
/// inside the fetcher's async redirect loop: on a multi-threaded runtime the
/// worker hands its other tasks off first.
fn blocking_jar_call<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()) {
        Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
        _ => f(),
    }
}

impl FetcherContext for EngineNetContext {
    fn observer_for(
        &self,
        reference: gosub_sonar::RequestReference,
        req_id: RequestId,
        kind: ResourceKind,
        initiator: Initiator,
    ) -> Arc<dyn NetObserver + Send + Sync> {
        observer_for_request(
            &self.resource_tx,
            &self.event_tx,
            &self.request_reference_map,
            reference,
            req_id,
            kind,
            initiator,
            false,
        )
    }

    // A revalidation the fetcher starts itself, after the request it refreshes
    // was answered from the cache: not the navigation loading again.
    fn background_observer_for(
        &self,
        reference: gosub_sonar::RequestReference,
        req_id: RequestId,
        kind: ResourceKind,
        initiator: Initiator,
    ) -> Arc<dyn NetObserver + Send + Sync> {
        observer_for_request(
            &self.resource_tx,
            &self.event_tx,
            &self.request_reference_map,
            reference,
            req_id,
            kind,
            initiator,
            true,
        )
    }

    fn is_url_allowed(&self, url: &url::Url) -> bool {
        match crate::net::ssrf::url_verdict(url, self.reach, &self.proxies, &*self.dns) {
            Some(reason) => {
                log::info!("blocked {url}: {reason}");
                false
            }
            None => true,
        }
    }

    // Asked at every hop, so a cookie a redirect sets rides on the next one.
    // A navigation's hops are judged against who started it, a document's
    // loads against the document; either over the whole chain so far, so a
    // chain that leaves the site stays cross-site when it comes back, and by
    // the hop's method, so a cross-site `POST` gets no `Lax` cookies.
    fn cookies_for_hop(
        &self,
        reference: gosub_sonar::RequestReference,
        hop: &gosub_sonar::CookieHop<'_>,
    ) -> Option<String> {
        let (identity, reference) = self.identity_for(reference)?;
        // The page a load was made for, not the tab's newest top level: a
        // page that is being navigated away from is still loading.
        let top_level = identity.cookie_document(Some(reference), None);
        let context = identity.cookie_context(Some(reference), None, hop.url, hop.url_list, hop.method);
        blocking_jar_call(|| {
            identity
                .cookie_jar
                .read()
                .get_request_cookies(hop.url, top_level, context)
        })
    }

    // Two requests get the same answers from the hooks when they ask the same
    // jar in the same context: a navigation from the same initiator, or a load
    // of the same document. Only then may they share a fetch.
    fn cookie_jar_key(&self, reference: gosub_sonar::RequestReference) -> String {
        match self.identity_for(reference) {
            Some((identity, reference)) => format!(
                "{:x} {} {}",
                identity.cookie_jar.jar_id(),
                identity
                    .cookie_document(Some(reference), None)
                    .map_or("", |u| u.as_str()),
                identity.cookie_context_key(Some(reference))
            ),
            None => String::new(),
        }
    }

    fn on_cookies_received(&self, reference: gosub_sonar::RequestReference, url: &url::Url, values: &[&str]) {
        let Some((identity, reference)) = self.identity_for(reference) else {
            return;
        };
        let mut headers = http::HeaderMap::new();
        for value in values {
            if let Ok(value) = http::HeaderValue::from_bytes(value.as_bytes()) {
                headers.append(http::header::SET_COOKIE, value);
            }
        }
        blocking_jar_call(|| {
            identity.cookie_jar.write().store_response_cookies(
                url,
                &headers,
                identity.cookie_document(Some(reference), None),
            )
        });
    }

    fn on_ref_active(&self, reference: gosub_sonar::RequestReference) {
        if let Some(reference) = REF_REGISTRY.from_net(reference) {
            self.request_ref_tracker.inc(&reference);
        }
    }

    fn on_ref_done(&self, reference: gosub_sonar::RequestReference) {
        if let Some(reference) = REF_REGISTRY.from_net(reference) {
            self.request_ref_tracker
                .dec_and_maybe_cleanup(&reference, &self.request_reference_map);
        }
    }
}

#[cfg(test)]
mod dns_resolver_tests {
    use super::*;
    use crate::engine::settings_store::default_config;

    /// The installed resolver has to actually resolve: sonar asks it about the two
    /// `localhost` addresses and about every name.
    #[tokio::test(flavor = "current_thread")]
    async fn the_installed_resolver_resolves() {
        let dns: Arc<dyn gosub_dns::Resolver> = Arc::new(gosub_dns::System);
        let cfg = reach_config(&fetcher_config_from(&default_config()), AddressSpace::Loopback, &dns);
        let resolver = cfg.dns_resolver.expect("resolver installed");

        for host in ["localhost", "127.0.0.1", "::1"] {
            let addrs = resolver.resolve(host).await.expect("resolves");
            assert!(!addrs.is_empty(), "resolver returned no addresses for {host}");
        }
    }

    /// A nameserver that never answers, at the default settings: the lookup gives up before
    /// sonar's connect timeout, so the error says DNS, not connect.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_silent_nameserver_is_a_dns_timeout_not_a_connect_timeout() {
        use gosub_config::settings::Setting;
        use gosub_sonar::Fetcher;

        // Bound and never read: queries go nowhere.
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let cfg = default_config();
        cfg.set("dns.mode", Setting::String("nameservers".into())).unwrap();
        let server = silent.local_addr().unwrap().to_string();
        cfg.set("dns.remote.nameservers", Setting::Map(vec![server])).unwrap();
        cfg.set("dns.remote.use_hosts_file", Setting::Bool(false)).unwrap();
        let settings = FetcherSettings::from_config(&cfg);
        assert!(settings.dns.errors().is_empty(), "{:?}", settings.dns.errors());

        let dns = gosub_dns::build(&settings.dns).cached;
        // Without sonar's retries, which would ask again after the first lookup fails.
        let config = FetcherConfig {
            proxy: gosub_sonar::ProxyConfig::Disabled,
            retry: None,
            ..settings.fetcher_config()
        };
        let fetcher = Arc::new(
            Fetcher::new(
                reach_config(&config, AddressSpace::Loopback, &dns),
                Arc::new(gosub_sonar::NullContext),
            )
            .unwrap(),
        );
        tokio::spawn(fetcher.clone().run(tokio_util::sync::CancellationToken::new()));
        let url = url::Url::parse("http://silent.test/").unwrap();
        let started = std::time::Instant::now();
        let result = fetcher
            .fetch(crate::net::types::FetchRequest::builder(http::Method::GET, url).build())
            .await;
        let crate::net::types::FetchResult::Error(error) = result else {
            panic!("{result:?}");
        };
        let error = error.to_string();
        assert!(error.contains("the lookup timed out"), "{error}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        drop(silent);
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;
    use crate::engine::settings_store::default_config;
    use gosub_config::settings::Setting;
    use std::time::Duration;

    /// Every field the settings carry lands in the fetcher configuration: the network
    /// process builds from this, and a field dropped here goes out as sonar's default.
    #[test]
    fn the_settings_make_the_fetcher_config() {
        let cfg = default_config();
        cfg.set("net.user_agent", Setting::String("Custom/1.0".into())).unwrap();
        cfg.set("net.http.global_slots", Setting::UInt(7)).unwrap();
        cfg.set("net.http.per_origin_h1", Setting::UInt(2)).unwrap();
        cfg.set("net.http.per_origin_h2", Setting::UInt(3)).unwrap();
        cfg.set("net.timeout.connect_secs", Setting::UInt(4)).unwrap();
        cfg.set("net.timeout.request_secs", Setting::UInt(5)).unwrap();
        cfg.set("net.timeout.read_idle_secs", Setting::UInt(6)).unwrap();
        cfg.set("net.timeout.body_secs", Setting::UInt(0)).unwrap();

        let fetcher = FetcherSettings::from_config(&cfg).fetcher_config();
        assert_eq!(fetcher.user_agent.as_deref(), Some("Custom/1.0"));
        assert_eq!(fetcher.global_slots, 7);
        assert_eq!(fetcher.h1_per_origin, 2);
        assert_eq!(fetcher.h2_per_origin, 3);
        assert_eq!(fetcher.connect_timeout, Duration::from_secs(4));
        assert_eq!(fetcher.req_timeout, Duration::from_secs(5));
        assert_eq!(fetcher.read_idle_timeout, Duration::from_secs(6));
        assert_eq!(fetcher.total_body_timeout, None);
    }

    /// The `dns.*` settings ride along: the default is the system resolver, and a mode this
    /// engine does not have is an error naming the setting.
    #[test]
    fn the_settings_carry_the_dns_config() {
        assert_eq!(FetcherSettings::default().dns, gosub_dns::DnsConfig::default());
        let cfg = default_config();
        let storage = gosub_config::storage::MemoryStorageAdapter::new();
        gosub_config::StorageAdapter::set(&storage, "dns.mode", Setting::String("doq".into())).unwrap();
        cfg.set_storage(Box::new(storage));
        let dns = FetcherSettings::from_config(&cfg).dns;
        let errors: Vec<String> = dns.errors().iter().map(ToString::to_string).collect();
        assert_eq!(errors, ["dns.mode: 'doq' is not a mode this engine has"]);
    }

    /// The DNS configuration read from `table` and, in `mode`, from `hosts`.
    #[cfg(feature = "process-isolation")]
    fn dns_from(mode: &str, table: &str, hosts: &[u8]) -> gosub_dns::DnsConfig {
        let tmp = tempfile::tempdir().unwrap();
        let files = gosub_dns::SystemFiles {
            resolv_conf: tmp.path().join("resolv.conf"),
            hosts: tmp.path().join("hosts"),
        };
        std::fs::write(&files.hosts, hosts).unwrap();
        let cfg = default_config();
        for (key, value) in [
            ("dns.mode", Setting::String(mode.into())),
            ("dns.local.table", Setting::Map(vec![table.into()])),
            ("dns.remote.nameservers", Setting::Map(vec!["192.0.2.1".into()])),
            (
                "dns.remote.doh.url",
                Setting::String("https://192.0.2.1/dns-query".into()),
            ),
        ] {
            cfg.set_transient(key, value).unwrap();
        }
        let dns = dns_config_from(&cfg, &files);
        assert!(dns.errors().is_empty(), "{:?}", dns.errors());
        dns
    }

    /// Whether the network process can be sent `dns`, at its start and later.
    #[cfg(feature = "process-isolation")]
    fn fits(dns: &gosub_dns::DnsConfig) -> bool {
        use crate::net::process::protocol::ToNet;
        let settings = FetcherSettings::with_dns(&default_config(), dns.clone());
        let (mut broker, _child) = gosub_ipc::local_pair();
        broker.send(&ToNet::Configure(Box::new(settings))).is_ok()
            && broker.send(&ToNet::Dns(Box::new(dns.clone()))).is_ok()
    }

    /// A full override table and a full hosts file are over the message limit together: the
    /// hosts file is cut for the network process, at a line, and the table is not. A resolver in
    /// this process gets both whole.
    #[cfg(feature = "process-isolation")]
    #[test]
    fn a_hosts_file_is_cut_to_fit_the_message_next_to_the_table() {
        // 83 bytes a name, just under what the table takes.
        let table: Vec<String> = (0..100_000)
            .map(|i| format!("{i:06}.{}test=", "a.".repeat(36)))
            .collect();
        let table = table.join(",");
        let alone = dns_from("system", &table, b"");
        assert!(alone.warnings().is_empty(), "{:?}", alone.warnings());
        // Not UTF-8 either: the cut is at a line whatever is in it.
        let line = b"192.0.2.9 h\xe9.test \xc3\xa9.test\n";
        let hosts = line.repeat(8 * 1024 * 1024 / line.len());
        for mode in ["nameservers", "doh"] {
            let whole = dns_from(mode, &table, &hosts);
            assert!(whole.warnings().is_empty(), "{mode}: {:?}", whole.warnings());
            assert!(!fits(&whole), "{mode}");
            let dns = fit_message(whole);
            assert!(fits(&dns), "{mode}");
            assert_eq!(dns.overrides, alone.overrides, "{mode}");
            let [warning] = dns.warnings() else {
                panic!("{mode}: {:?}", dns.warnings());
            };
            assert_eq!(warning.setting, "dns.remote.use_hosts_file");
            let kept: usize = warning
                .problem
                .split_once("its first ")
                .and_then(|(_, rest)| rest.split_once(' '))
                .unwrap()
                .0
                .parse()
                .unwrap();
            assert_eq!(kept % line.len(), 0, "{mode}: cut inside a line");
            // No more than needed: what is left free is less than a line.
            let max = u64::from(gosub_ipc::MAX_FRAME_LEN) - OTHER_SETTINGS_LEN;
            assert!(
                gosub_ipc::frame_len(&dns).unwrap() > max - line.len() as u64,
                "{mode}: {kept}"
            );
        }
    }

    /// A block list of a normal size and a full hosts file both go whole.
    #[cfg(feature = "process-isolation")]
    #[test]
    fn a_normal_block_list_leaves_the_hosts_file_whole() {
        let table: Vec<String> = (0..100_000)
            .map(|i| format!("ads{i:06}.tracker.example.com="))
            .collect();
        let hosts = b"192.0.2.9 h.test\n".repeat(8 * 1024 * 1024 / 17);
        let dns = fit_message(dns_from("nameservers", &table.join(","), &hosts));
        assert!(dns.warnings().is_empty(), "{:?}", dns.warnings());
        assert!(gosub_ipc::frame_len(&dns).unwrap() > hosts.len() as u64);
        assert!(fits(&dns));
    }

    /// Remembers which keys were asked for.
    #[derive(Default)]
    struct Recording(std::sync::Arc<parking_lot::Mutex<Vec<String>>>);
    impl gosub_config::StorageAdapter for Recording {
        fn get(&self, key: &str) -> Result<Option<Setting>, gosub_config::Error> {
            self.0.lock().push(key.to_string());
            Ok(None)
        }
        fn set(&self, _key: &str, _value: Setting) -> Result<(), gosub_config::Error> {
            Ok(())
        }
        fn remove(&self, _key: &str) -> Result<(), gosub_config::Error> {
            Ok(())
        }
        fn all(&self) -> Result<std::collections::HashMap<String, Setting>, gosub_config::Error> {
            Ok(std::collections::HashMap::new())
        }
    }

    /// A zone's fetchers are built from `zone_settings`, so it must not read (and parse)
    /// the override table each time.
    #[test]
    fn the_zone_fetcher_config_reads_no_dns_settings() {
        let read = Recording::default();
        let keys = read.0.clone();
        // No schema: a schema seeds its defaults, and those are read without asking the storage.
        let cfg = gosub_config::Config::with_storage(Vec::new(), Box::new(read));

        fetcher_config_from(&cfg);
        let dns: Vec<String> = keys.lock().iter().filter(|k| k.starts_with("dns.")).cloned().collect();
        assert!(dns.is_empty(), "{dns:?}");

        FetcherSettings::from_config(&cfg);
        assert!(keys.lock().iter().any(|k| k.starts_with("dns.")));
    }

    /// Unset and empty are the same: the compat UA, never sonar's own.
    #[test]
    fn an_empty_user_agent_is_the_compat_one() {
        assert_eq!(FetcherSettings::default().user_agent, default_user_agent(None));
        let cfg = default_config();
        cfg.set("net.user_agent", Setting::String(String::new())).unwrap();
        assert_eq!(FetcherSettings::from_config(&cfg).user_agent, default_user_agent(None));
    }
}

#[cfg(test)]
mod proxy_tests {
    use super::*;
    use crate::engine::settings_store::default_config;

    /// A SOCKS proxy carries http(s) as it does gemini. Without sonar's `socks` feature a
    /// fetcher is refused for one, from the environment too, and no zone could start.
    #[test]
    fn a_fetcher_builds_behind_a_socks_proxy() {
        let cfg = FetcherConfig {
            proxy: gosub_sonar::ProxyConfig::Rules(vec![gosub_sonar::ProxyRule::all("socks5h://127.0.0.1:9")]),
            ..fetcher_config_from(&default_config())
        };
        assert!(Fetcher::new(cfg, Arc::new(gosub_sonar::NullContext)).is_ok());
    }
}

/// A fetcher with the engine's context against real servers: cookies across redirect hops,
/// each judged by its method and the chain before it, and how a background revalidation is
/// reported.
#[cfg(test)]
mod fetcher_context_tests {
    use super::*;
    use crate::engine::cookies::{CookieJar, CookieJarHandle, DefaultCookieJar};
    use crate::engine::events::{NavigationEvent, ResourceEvent};
    use crate::engine::types::NavigationId;
    use crate::events::{EngineEvent, ResourceUpdate};
    use crate::net::req_ref_tracker::RequestReference;
    use crate::net::types::FetchResult;
    use crate::tab::TabId;
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use url::Url;

    type Seen = Arc<parking_lot::Mutex<HashMap<String, String>>>;

    /// A listener on `ip`, its port, and what it saw: the first request for each path.
    async fn listen(ip: &str) -> (tokio::net::TcpListener, u16, Seen) {
        let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port, Seen::default())
    }

    /// Answer every request with `route(path)`: a status line and headers.
    fn serve(listener: tokio::net::TcpListener, seen: Seen, route: impl Fn(&str) -> String + Send + 'static) {
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request =
                    cow_utils::CowUtils::cow_to_ascii_lowercase(&*String::from_utf8_lossy(&buf[..n])).into_owned();
                let path = request.split(' ').nth(1).unwrap_or("").to_string();
                let head = route(&path);
                seen.lock().entry(path).or_insert(request);
                let response = format!("{head}Content-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
    }

    /// Every name is the loopback address: `b.test` is a second site on the same machine, as
    /// `127.0.0.2` would be on Linux, where all of 127/8 is loopback, but not on macOS.
    struct Loopback;

    impl gosub_sonar::DnsResolver for Loopback {
        fn resolve(&self, _host: &str) -> gosub_sonar::Resolving {
            Box::pin(async { Ok(vec![std::net::SocketAddr::from(([127, 0, 0, 1], 0))]) })
        }
    }

    /// A fetcher whose navigation `reference` belongs to a tab showing `top_level`, with a jar
    /// holding `cookies` for `site`. The navigation is the user's own, started over the
    /// network, so its hops are judged from its first URL.
    fn navigating_tab(top_level: &Url, site: &Url, cookies: &[&str]) -> (Arc<Fetcher>, gosub_sonar::RequestReference) {
        navigating_tab_on(
            top_level,
            site,
            cookies,
            tokio::sync::broadcast::channel(16).0,
            tokio::sync::broadcast::channel(16).0,
        )
    }

    /// [`navigating_tab`], reporting on the given channels.
    fn navigating_tab_on(
        top_level: &Url,
        site: &Url,
        cookies: &[&str],
        resource_tx: crate::engine::types::ResourceChannel,
        event_tx: crate::engine::types::EventChannel,
    ) -> (Arc<Fetcher>, gosub_sonar::RequestReference) {
        let mut jar = DefaultCookieJar::new();
        let mut headers = http::HeaderMap::new();
        for cookie in cookies {
            headers.append(http::header::SET_COOKIE, cookie.parse().unwrap());
        }
        jar.store_response_cookies(site, &headers, None);
        let tab = TabId::new();
        let identities = Arc::new(crate::net::tab_identity::TabIdentityRegistry::new());
        let jar: Box<dyn CookieJar + Send + Sync> = Box::new(jar);
        identities.register(
            tab,
            CookieJarHandle::from(jar),
            crate::net::protocols::identities::ZoneCertificates::default(),
        );
        identities.set_top_level(tab, top_level.clone());
        let navigation = NavigationId::new();
        identities.start_navigation(tab, navigation, None);
        let reference = RequestReference::Navigation(navigation);
        let map = Arc::new(RwLock::new(RequestReferenceMap::new()));
        map.write().insert(reference, tab);
        let context = EngineNetContext {
            resource_tx,
            event_tx,
            request_reference_map: map,
            request_ref_tracker: Arc::new(RequestRefTracker::new()),
            tab_identities: identities,
            reach: AddressSpace::Loopback,
            proxies: ProxyNames::default(),
            dns: Arc::new(gosub_dns::System),
        };
        let config = FetcherConfig {
            proxy: gosub_sonar::ProxyConfig::Disabled,
            dns_resolver: Some(Arc::new(Loopback)),
            ..FetcherConfig::default()
        };
        let fetcher = Arc::new(Fetcher::new(config, Arc::new(context)).unwrap());
        tokio::spawn(fetcher.clone().run(tokio_util::sync::CancellationToken::new()));
        (fetcher, REF_REGISTRY.to_net(reference))
    }

    fn navigation(
        method: http::Method,
        url: &Url,
        reference: gosub_sonar::RequestReference,
    ) -> crate::net::types::FetchRequest {
        let mut req = crate::net::types::FetchRequest::builder(method.clone(), url.clone())
            .with_reference(reference)
            .with_kind(ResourceKind::Primary);
        if method == http::Method::POST {
            req = req.with_body(crate::net::types::RequestBody::form("a=1"));
        }
        req.build()
    }

    /// A secure page's `<img>` that redirects to plain `http` on an IP host is refused at that
    /// hop as mixed content, not upgraded to `https` (Mixed Content 4.1). The fetcher judges each
    /// hop by the request's destination, `image`, which `Sec-Fetch-Dest` shows on the wire.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_image_redirected_to_an_ip_host_is_blocked_as_mixed_content() {
        use crate::net::types::SubresourceOf as _;
        let (listener, port, seen) = listen("127.0.0.1").await;
        // 198.51.100.0/24 is a documentation range: an upgraded request would hang connecting.
        serve(listener, seen.clone(), |_| {
            "HTTP/1.1 302 Found\r\nLocation: http://198.51.100.1/a.png\r\n".to_string()
        });
        // A loopback page is a secure context, and its own server is not mixed content.
        let page = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let (fetcher, reference) = navigating_tab(&page, &page, &[]);
        let req = crate::net::types::FetchRequest::builder(
            http::Method::GET,
            Url::parse(&format!("http://127.0.0.1:{port}/a.png")).unwrap(),
        )
        .with_reference(reference)
        .with_kind(ResourceKind::Asset)
        .subresource_of(
            &page,
            gosub_sonar::ReferrerPolicy::default(),
            crate::net::types::ResourceKind::Image { imageset: false },
        )
        .build();

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), fetcher.fetch(req))
            .await
            .expect("the redirect is refused, not followed to a host that never answers");
        match result {
            FetchResult::Error(gosub_sonar::NetError::Blocked { reason, url }) => {
                assert_eq!(reason, gosub_sonar::BlockReason::MixedContent);
                assert_eq!(url.as_str(), "http://198.51.100.1/a.png");
            }
            other => panic!("expected a mixed-content block, got {other:?}"),
        }
        let first = seen.lock().get("/a.png").cloned().expect("the first hop went out");
        assert!(first.contains("\r\nsec-fetch-dest: image\r\n"), "{first}");
    }

    /// A navigation answered from a stale cached response is revalidated by a request of the
    /// fetcher's own. That request has a row of its own, but its progress is not the
    /// navigation's: the navigation already finished, and must not look like it loads again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_background_revalidation_is_not_the_navigation_loading_again() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let served = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let _ = stream.read(&mut buf).await;
                served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = "<p>hello</p>";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nCache-Control: max-age=0, stale-while-revalidate=60\r\n\
                     Content-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });

        let url = Url::parse(&format!("http://127.0.0.1:{port}/doc")).unwrap();
        let (resource_tx, mut resources) = tokio::sync::broadcast::channel(256);
        let (event_tx, mut events) = tokio::sync::broadcast::channel(256);
        let (fetcher, reference) = navigating_tab_on(&url, &url, &[], resource_tx, event_tx);
        // Stale-while-revalidate serves a request made by a document, one with an origin.
        let request = || {
            crate::net::types::FetchRequest::builder(http::Method::GET, url.clone())
                .with_reference(reference)
                .with_kind(ResourceKind::Primary)
                .with_origin(url.origin())
                .build()
        };

        // The first navigation stores the response; its progress is the navigation's.
        assert!(matches!(fetcher.fetch(request()).await, FetchResult::Buffered { .. }));
        let mut navigation_progress = 0;
        while let Ok(event) = events.try_recv() {
            if matches!(
                event,
                EngineEvent::Navigation {
                    event: NavigationEvent::Progress { .. },
                    ..
                }
            ) {
                navigation_progress += 1;
            }
        }
        assert!(
            navigation_progress > 0,
            "the navigation's own fetch reports its progress"
        );
        while resources.try_recv().is_ok() {}

        // The second is answered stale, and the fetcher revalidates in the background: two
        // requests end, the cache hit and the revalidation, each on a row of its own.
        assert!(matches!(fetcher.fetch(request()).await, FetchResult::Buffered { .. }));
        let mut finished = std::collections::HashSet::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while finished.len() < 2 {
            match tokio::time::timeout_at(deadline, resources.recv()).await {
                Ok(Ok(ResourceUpdate {
                    event: ResourceEvent::Finished { request_id, .. },
                    ..
                })) => {
                    finished.insert(request_id);
                }
                Ok(Ok(_)) => {}
                other => panic!("the background revalidation never finished: {other:?}"),
            }
        }
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "one revalidation went out"
        );

        while let Ok(event) = events.try_recv() {
            assert!(
                !matches!(
                    event,
                    EngineEvent::Navigation {
                        event: NavigationEvent::Progress { .. },
                        ..
                    }
                ),
                "the revalidation reported progress as the navigation's: {event:?}"
            );
        }
    }

    /// Two identical requests in flight at once share one fetch. The one that joined the other's
    /// says so on its own row, names the other, and sent nothing; the one that started the fetch
    /// did not join.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_that_shares_a_fetch_is_reported_as_joined() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let served = hits.clone();
        // The answer waits until the second request has joined, so both are in flight at once.
        let joined = Arc::new(tokio::sync::Notify::new());
        let gate = joined.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let _ = stream.read(&mut buf).await;
                served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), gate.notified()).await;
                let body = "a{}";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nCache-Control: no-store\r\nContent-Type: text/css\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });

        let url = Url::parse(&format!("http://127.0.0.1:{port}/a.css")).unwrap();
        let (resource_tx, mut resources): (crate::engine::types::ResourceChannel, _) =
            tokio::sync::broadcast::channel(256);
        let mut watch = resource_tx.subscribe();
        tokio::spawn(async move {
            while let Ok(update) = watch.recv().await {
                if matches!(update.event, ResourceEvent::Joined { .. }) {
                    joined.notify_one();
                    return;
                }
            }
        });
        let (fetcher, reference) =
            navigating_tab_on(&url, &url, &[], resource_tx, tokio::sync::broadcast::channel(16).0);
        // Registered, as the engine registers every request it makes.
        let request = || {
            let req_id = RequestId::new();
            REF_REGISTRY.register_request(req_id, EngineResourceKind::Stylesheet, EngineInitiator::Parser);
            crate::net::types::FetchRequest::builder(http::Method::GET, url.clone())
                .with_req_id(req_id)
                .with_reference(reference)
                .with_kind(ResourceKind::Asset)
                .build()
        };
        let (first, second) = tokio::join!(fetcher.fetch(request()), fetcher.fetch(request()));
        assert!(matches!(first, FetchResult::Buffered { .. }), "{first:?}");
        assert!(matches!(second, FetchResult::Buffered { .. }), "{second:?}");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the two requests shared one fetch"
        );

        // Per request: whether it said it joined, and whether it sent a request line.
        let mut rows: HashMap<crate::engine::types::RequestId, (bool, bool)> = HashMap::new();
        let mut leaders = Vec::new();
        let mut finished = 0;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while finished < 2 {
            let update = match tokio::time::timeout_at(deadline, resources.recv()).await {
                Ok(Ok(update)) => update,
                other => panic!("both requests never finished: {other:?}"),
            };
            match update.event {
                ResourceEvent::Joined { request_id, leader, .. } => {
                    rows.entry(request_id).or_default().0 = true;
                    leaders.push(leader);
                }
                ResourceEvent::RequestSent { request_id, .. } => rows.entry(request_id).or_default().1 = true,
                ResourceEvent::Finished { request_id, .. } => {
                    rows.entry(request_id).or_default();
                    finished += 1;
                }
                _ => {}
            }
        }
        let sender = rows.iter().find(|(_, row)| row.1).map(|(id, _)| *id);
        let mut seen: Vec<(bool, bool)> = rows.into_values().collect();
        seen.sort();
        assert_eq!(
            seen,
            [(false, true), (true, false)],
            "one request started the fetch and sent it, the other joined it and sent nothing"
        );
        assert_eq!(
            leaders,
            [sender],
            "the joined request names the one that sent the fetch"
        );
    }

    fn cookies_at(seen: &Seen, path: &str) -> String {
        let request = seen
            .lock()
            .get(path)
            .cloned()
            .unwrap_or_else(|| panic!("{path} never requested"));
        request
            .lines()
            .find_map(|line| line.strip_prefix("cookie: ").map(str::to_string))
            .unwrap_or_default()
    }

    /// A 307 keeps a cross-site navigation's POST, which is not a safe method: no `Lax`
    /// cookies on that hop. A 302 turns it into a GET, which gets them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cross_site_post_hop_carries_no_lax_cookies() {
        let (b_listener, b, b_seen) = listen("127.0.0.1").await;
        serve(b_listener, b_seen.clone(), |_| "HTTP/1.1 200 OK\r\n".into());
        let (a_listener, a, a_seen) = listen("127.0.0.1").await;
        serve(a_listener, a_seen, move |path| {
            let status = if path == "/307" {
                "307 Temporary Redirect"
            } else {
                "302 Found"
            };
            format!("HTTP/1.1 {status}\r\nLocation: http://b.test:{b}/from{path}\r\n")
        });

        let site_b = Url::parse(&format!("http://b.test:{b}/")).unwrap();
        let top = Url::parse(&format!("http://127.0.0.1:{a}/307")).unwrap();
        let (fetcher, reference) = navigating_tab(&top, &site_b, &["lax=1; SameSite=Lax; Path=/"]);
        for path in ["307", "302"] {
            let url = Url::parse(&format!("http://127.0.0.1:{a}/{path}")).unwrap();
            fetcher.fetch(navigation(http::Method::POST, &url, reference)).await;
        }

        assert_eq!(
            cookies_at(&b_seen, "/from/307"),
            "",
            "a POST kept across sites carries no Lax cookie"
        );
        assert_eq!(
            cookies_at(&b_seen, "/from/302"),
            "lax=1",
            "the GET after a 302 carries it"
        );
    }

    /// A navigation that leaves the site and comes back is cross-site on its way back:
    /// `Strict` cookies stay home, `Lax` ones still ride on the (safe) navigation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_chain_through_another_site_stays_cross_site() {
        let (a_listener, a, a_seen) = listen("127.0.0.1").await;
        let (b_listener, b, b_seen) = listen("127.0.0.1").await;
        serve(b_listener, b_seen, move |_| {
            format!("HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{a}/back\r\n")
        });
        serve(a_listener, a_seen.clone(), move |path| match path {
            "/away" => format!("HTTP/1.1 302 Found\r\nLocation: http://b.test:{b}/bounce\r\n"),
            _ => "HTTP/1.1 200 OK\r\n".into(),
        });

        let site_a = Url::parse(&format!("http://127.0.0.1:{a}/")).unwrap();
        let top = Url::parse(&format!("http://127.0.0.1:{a}/away")).unwrap();
        let cookies = ["strict=1; SameSite=Strict; Path=/", "lax=1; SameSite=Lax; Path=/"];
        let (fetcher, reference) = navigating_tab(&top, &site_a, &cookies);
        let home = Url::parse(&format!("http://127.0.0.1:{a}/home")).unwrap();
        fetcher.fetch(navigation(http::Method::GET, &home, reference)).await;
        fetcher.fetch(navigation(http::Method::GET, &top, reference)).await;

        assert_eq!(
            cookies_at(&a_seen, "/home"),
            "strict=1; lax=1",
            "a same-site hop carries both"
        );
        assert_eq!(
            cookies_at(&a_seen, "/back"),
            "lax=1",
            "back from another site, Strict stays home"
        );
    }

    /// A renderer's load names only the tab's page. One made for page A whose observer is
    /// built after page B committed counts under A, not B.
    #[test]
    fn a_brokered_load_made_for_the_last_page_does_not_count_into_the_next() {
        use crate::net::security::{SecuritySlot, SECURITY};
        let tab = TabId::new();
        let slot = Arc::new(SecuritySlot::default());
        SECURITY.register(tab, Arc::clone(&slot));
        let reference = RequestReference::Document(u64::MAX - 0x237);
        let map = Arc::new(RwLock::new(RequestReferenceMap::new()));
        map.write().insert(reference, tab);
        let channel = tokio::sync::broadcast::channel(16).0;
        let load = |nav: NavigationId, at: &str| {
            let req_id = RequestId::new();
            REF_REGISTRY.register_navigation(req_id, nav);
            let observer = observer_for_request(
                &tokio::sync::broadcast::channel(16).0,
                &channel,
                &map,
                REF_REGISTRY.to_net(reference),
                req_id,
                ResourceKind::Asset,
                Initiator::Application,
                false,
            );
            observer.on_event(crate::net::events::NetEvent::Finished {
                received_bytes: 0,
                elapsed: std::time::Duration::ZERO,
                url: Url::parse(at).unwrap(),
            });
            REF_REGISTRY.forget_request(req_id);
        };

        let (a, b) = (NavigationId::new(), NavigationId::new());
        slot.begin(a);
        slot.commit(a, &Url::parse("https://a.test/").unwrap());
        slot.begin(b);
        slot.commit(b, &Url::parse("https://b.test/").unwrap());

        load(a, "http://late.test/a.png");
        assert_eq!(slot.get().unwrap().subresources, Default::default());
        load(b, "https://cdn.test/b.png");
        assert_eq!(slot.get().unwrap().subresources.over_tls, 1);
        SECURITY.remove(tab);
    }
}

/// Fetchers resolve every name, at every hop, through the engine's resolver behind the policy.
#[cfg(test)]
mod policy_tests {
    use super::*;
    use crate::net::fake_dns::FakeDns;
    use crate::net::types::{FetchRequest, FetchResult};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use url::Url;

    /// A server on 127.0.0.1 that redirects `/start` to `b.test` and answers anything else with
    /// 200; its port and the number of requests it served.
    async fn redirecting_server() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let served = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let head = if String::from_utf8_lossy(&buf[..n]).starts_with("GET /start ") {
                    format!("HTTP/1.1 302 Found\r\nLocation: http://b.test:{port}/end\r\n")
                } else {
                    "HTTP/1.1 200 OK\r\n".to_string()
                };
                let response = format!("{head}Content-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        (port, hits)
    }

    fn fetcher(reach: AddressSpace, dns: Arc<dyn gosub_dns::Resolver>) -> Arc<Fetcher> {
        let cfg = FetcherConfig {
            proxy: gosub_sonar::ProxyConfig::Disabled,
            ..FetcherConfig::default()
        };
        let fetcher =
            Arc::new(Fetcher::new(reach_config(&cfg, reach, &dns), Arc::new(gosub_sonar::NullContext)).unwrap());
        tokio::spawn(fetcher.clone().run(tokio_util::sync::CancellationToken::new()));
        fetcher
    }

    fn get(url: &str) -> FetchRequest {
        FetchRequest::builder(http::Method::GET, Url::parse(url).unwrap()).build()
    }

    /// Records every event of every request.
    #[derive(Default)]
    struct Events(parking_lot::Mutex<Vec<gosub_sonar::net::events::NetEvent>>);

    impl gosub_sonar::net::observer::NetObserver for Events {
        fn on_event(&self, ev: gosub_sonar::net::events::NetEvent) {
            self.0.lock().push(ev);
        }
    }

    struct Recorded(Arc<Events>);

    impl FetcherContext for Recorded {
        fn observer_for(
            &self,
            _reference: gosub_sonar::RequestReference,
            _req_id: RequestId,
            _kind: ResourceKind,
            _initiator: Initiator,
        ) -> Arc<dyn NetObserver + Send + Sync> {
            self.0.clone()
        }

        fn on_ref_active(&self, _reference: gosub_sonar::RequestReference) {}

        fn on_ref_done(&self, _reference: gosub_sonar::RequestReference) {}
    }

    /// `net.dns` timings are made of the `DnsResolved` events sonar emits once the resolver
    /// answers: a lookup through the policy is reported, for every reach.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lookup_through_the_policy_is_reported_for_net_dns_timings() {
        use gosub_sonar::net::events::NetEvent;
        for reach in [AddressSpace::Loopback, AddressSpace::Local, AddressSpace::Public] {
            // A documentation address (RFC 3849): public to the policy, and nobody's.
            let dns: Arc<dyn gosub_dns::Resolver> = FakeDns::ips(&["2001:db8::1"], gosub_dns::Source::System);
            let events = Arc::new(Events::default());
            let cfg = FetcherConfig {
                proxy: gosub_sonar::ProxyConfig::Disabled,
                // Only the lookup matters.
                connect_timeout: std::time::Duration::from_millis(100),
                retry: None,
                ..FetcherConfig::default()
            };
            let fetcher =
                Arc::new(Fetcher::new(reach_config(&cfg, reach, &dns), Arc::new(Recorded(events.clone()))).unwrap());
            tokio::spawn(fetcher.clone().run(tokio_util::sync::CancellationToken::new()));
            let _ = fetcher.fetch(get("http://a.test/")).await;
            let resolved: Vec<(String, usize)> = events
                .0
                .lock()
                .iter()
                .filter_map(|ev| match ev {
                    NetEvent::DnsResolved { host, addr_count, .. } => Some((host.clone(), *addr_count)),
                    _ => None,
                })
                .collect();
            assert_eq!(resolved, [("a.test".to_string(), 1)], "{reach:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_request_and_its_redirect_hop_ask_the_resolver() {
        let (port, hits) = redirecting_server().await;
        let dns = FakeDns::loopback(gosub_dns::Source::System);
        let fetcher = fetcher(AddressSpace::Loopback, dns.clone());
        let result = fetcher.fetch(get(&format!("http://A.Test:{port}/start"))).await;
        assert!(matches!(result, FetchResult::Buffered { .. }), "{result:?}");
        assert_eq!(dns.asked(), ["a.test", "b.test"]);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// An override, the upstream and the fallback to the system resolver answering 127.0.0.1
    /// are refused alike for a public document's subresource, before anything is sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_public_fetcher_refuses_loopback_from_every_source() {
        use gosub_dns::Source;
        let (port, hits) = redirecting_server().await;
        for source in [Source::Override, Source::Doh, Source::System] {
            let dns = FakeDns::loopback(source);
            let fetcher = fetcher(AddressSpace::Public, dns.clone());
            let result = fetcher.fetch(get(&format!("http://a.test:{port}/end"))).await;
            let FetchResult::Error(err) = result else {
                panic!("{source:?}: {result:?}");
            };
            assert!(
                format!("{err:?}").contains("private network policy"),
                "{source:?}: {err:?}"
            );
            // Sonar retries a GET that failed to connect, and a refusal reaches it as a
            // connect failure: each retry is judged again.
            let asked = dns.asked();
            assert!(
                !asked.is_empty() && asked.iter().all(|name| name == "a.test"),
                "{source:?}: {asked:?}"
            );
        }
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the server was reached"
        );
    }

    /// The loopback fetcher refuses nothing, but resolves through the same resolver.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_loopback_fetcher_resolves_through_the_policy_too() {
        let (port, _) = redirecting_server().await;
        let dns = FakeDns::loopback(gosub_dns::Source::Override);
        let result = fetcher(AddressSpace::Loopback, dns.clone())
            .fetch(get(&format!("http://a.test:{port}/end")))
            .await;
        assert!(matches!(result, FetchResult::Buffered { .. }), "{result:?}");
        assert_eq!(dns.asked(), ["a.test"]);
    }

    /// The URL standard makes these hosts names, and so does getaddrinfo: they reach no
    /// address, even the loopback one a lenient reading would give them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_host_only_a_lenient_parser_reads_as_an_address_reaches_nothing() {
        let (port, hits) = redirecting_server().await;
        for host in ["+2130706433", "0x+7f000001", "127.0.0.1.."] {
            let dns = FakeDns::failing(gosub_dns::ResolveError::NotFound);
            let result = fetcher(AddressSpace::Loopback, dns.clone())
                .fetch(get(&format!("http://{host}:{port}/end")))
                .await;
            assert!(matches!(result, FetchResult::Error(_)), "{host}: {result:?}");
            assert!(dns.asked().is_empty(), "{host}: {:?}", dns.asked());
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}
