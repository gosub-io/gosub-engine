//! The proxy the environment names, or else the system's settings, as the broker reads it and
//! hands it on.
//!
//! The network process sees neither: the sandbox keeps the variables out of its environment,
//! and on macOS the settings out of its reach. It gets these values over its link instead, so
//! it goes through the same proxy as the in-process network stack.

use crate::net::dns_proxy::{DnsProxies, HttpProxy, Named};
use crate::net::protocols::socks::{redacted, NoProxy, Proxies, Proxy, DEFAULT_PORT};
use crate::net::system_proxy::{self, SystemProxy};
use gosub_sonar::{ProxyConfig, ProxyRule};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use url::Url;

/// The values of the proxy variables, read by the rules of sonar's `ProxyConfig::System`: the
/// uppercase name wins over the lowercase one, and a value empty after trimming is unset.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyVars {
    http: Option<Var>,
    https: Option<Var>,
    all: Option<Var>,
    no_proxy: Option<String>,
    /// The system's proxy, where the engine reads it ([`ProxyVars::in_use`]). Counts only when
    /// no variable names one, and for http(s) only.
    system: Option<SystemProxy>,
}

/// A variable that is set, by the name it was read from, or one of the system's proxies.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Var {
    pub(crate) name: String,
    pub(crate) value: String,
}

/// Without the credentials in the values.
impl std::fmt::Debug for ProxyVars {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let shown = |var: &Option<Var>| var.as_ref().map(|var| redacted(&var.value));
        let system = self.system.as_ref();
        f.debug_struct("ProxyVars")
            .field("http", &shown(&self.http))
            .field("https", &shown(&self.https))
            .field("all", &shown(&self.all))
            .field("no_proxy", &self.no_proxy)
            .field("system", &system.map(|s| (shown(&s.http), shown(&s.https), &s.bypass)))
            .finish()
    }
}

impl ProxyVars {
    /// The variables of this process.
    pub fn from_env() -> Self {
        Self::read(|name| std::env::var(name).ok())
    }

    /// The variables of this process, and the system's proxy when they name none.
    pub(crate) fn in_use() -> Self {
        Self::from_env().or_system(system_proxy::read)
    }

    fn or_system(mut self, read: impl FnOnce() -> Option<SystemProxy>) -> Self {
        if !self.names_one() {
            self.system = read();
        }
        self
    }

    /// The variables `var` answers.
    pub(crate) fn read(var: impl Fn(&str) -> Option<String>) -> Self {
        let first = |names: &[&str]| {
            names
                .iter()
                .filter_map(|name| {
                    Some(Var {
                        name: name.to_string(),
                        value: var(name)?.trim().to_string(),
                    })
                })
                .find(|var| !var.value.is_empty())
        };
        // In a CGI process `HTTP_PROXY` can come from a request's `Proxy` header (httpoxy).
        let http: &[&str] = if var("REQUEST_METHOD").is_some() {
            &["http_proxy"]
        } else {
            &["HTTP_PROXY", "http_proxy"]
        };
        ProxyVars {
            http: first(http),
            https: first(&["HTTPS_PROXY", "https_proxy"]),
            all: first(&["ALL_PROXY", "all_proxy"]),
            no_proxy: first(&["NO_PROXY", "no_proxy"]).map(|var| var.value),
            system: None,
        }
    }

    /// Whether a variable names a proxy.
    pub(crate) fn names_one(&self) -> bool {
        self.http.is_some() || self.https.is_some() || self.all.is_some()
    }

    /// Why there is no http(s) through these variables or the system's proxy: one of them names
    /// no usable proxy, and what it would have carried must not go out directly. Without the
    /// value's credentials.
    pub(crate) fn unusable(&self) -> Option<String> {
        let system = self.system.iter().flat_map(|system| [&system.http, &system.https]);
        [&self.http, &self.https, &self.all]
            .into_iter()
            .chain(system)
            .find_map(|var| var.as_ref()?.usable().err())
    }

    /// The proxy for http(s). With no variable set that is the operating system's, which sonar
    /// reads where the engine does not. For values that are usable ([`ProxyVars::unusable`]).
    pub(crate) fn for_http(&self) -> ProxyConfig {
        if self.names_one() {
            return rules(&self.http, &self.https, &self.all, self.no_proxy.clone());
        }
        let Some(system) = &self.system else {
            return ProxyConfig::System;
        };
        // `NO_PROXY` counts for the system's proxy too.
        let lists: Vec<&str> = [&self.no_proxy, &system.bypass]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        let no_proxy = (!lists.is_empty()).then(|| lists.join(","));
        rules(&system.http, &system.https, &None, no_proxy)
    }

    /// The proxy for the protocols the engine speaks itself.
    pub(crate) fn for_protocols(&self) -> Proxies {
        Proxies::from_env(|name| match name {
            "ALL_PROXY" => self.all.as_ref().map(|var| var.value.clone()),
            "NO_PROXY" => self.no_proxy.clone(),
            _ => None,
        })
    }

    /// The proxies for the resolver's connections to its DNS servers, `None` when no variable
    /// can apply to them.
    pub(crate) fn for_dns(&self) -> Option<Arc<dyn gosub_dns::Proxies>> {
        if self.https.is_none() && self.all.is_none() {
            return None;
        }
        Some(Arc::new(DnsProxies {
            https: self.https.as_ref().map(Var::for_dns),
            all: self.all.as_ref().map(Var::for_dns),
            no_proxy: self.no_proxy.as_deref().map(NoProxy::parse).unwrap_or_default(),
        }))
    }

    /// The hosts of the proxies of [`ProxyVars::for_dns`].
    pub(crate) fn dns_proxy_hosts(&self) -> Vec<String> {
        [&self.https, &self.all]
            .into_iter()
            .filter_map(|var| Some(var.as_ref()?.for_dns().ok()?.host().to_string()))
            .collect()
    }
}

impl Var {
    /// The SOCKS proxy the value names, `None` for an http(s) one, or why it names none that
    /// can be used. Without the value's credentials.
    fn usable(&self) -> Result<Option<Proxy>, String> {
        Proxy::parse(&self.value)
            .and_then(|proxy| match skipped(&self.value) {
                Some(why) => Err(why.to_string()),
                None => Ok(proxy),
            })
            .map_err(|why| self.unusable(&why))
    }

    fn unusable(&self, why: &str) -> String {
        format!("{} {:?} is no usable proxy ({why})", self.name, redacted(&self.value))
    }

    fn for_dns(&self) -> Named {
        if let Some(socks) = self.usable()? {
            return Ok(Arc::new(socks));
        }
        let url = Url::parse(&resolving(&self.value)).map_err(|e| self.unusable(&e.to_string()))?;
        Ok(Arc::new(HttpProxy::new(&url).map_err(|why| self.unusable(&why))?))
    }
}

/// The proxies for http, https and both as sonar's rules, each bypassing `no_proxy`.
fn rules(http: &Option<Var>, https: &Option<Var>, all: &Option<Var>, no_proxy: Option<String>) -> ProxyConfig {
    let rule = |new: fn(String) -> ProxyRule, var: &Option<Var>| {
        let mut rule = new(resolving(&var.as_ref()?.value));
        rule.no_proxy = no_proxy.clone();
        Some(rule)
    };
    ProxyConfig::Rules(
        [
            rule(ProxyRule::http, http),
            rule(ProxyRule::https, https),
            rule(ProxyRule::all, all),
        ]
        .into_iter()
        .flatten()
        .collect(),
    )
}

/// `value` as a proxy URL that has a SOCKS proxy resolve the names, as [`socks`] has it:
/// reqwest looks them up itself for `socks5://` and `socks4://`, which tells the network what
/// the user visits. A value without a scheme is an http proxy.
///
/// [`socks`]: crate::net::protocols::socks
fn resolving(value: &str) -> String {
    let Some((scheme, rest)) = value.split_once("://") else {
        return format!("http://{value}");
    };
    let value = if scheme.eq_ignore_ascii_case("socks5") {
        format!("socks5h://{rest}")
    } else if scheme.eq_ignore_ascii_case("socks4") {
        format!("socks4a://{rest}")
    } else {
        value.to_string()
    };
    with_plain_address(&value).unwrap_or(value)
}

/// Why the http client would leave out the proxy `value` names and connect directly, without an
/// error: hyper-util's proxy matcher takes only what [`http::Uri`] reads.
fn skipped(value: &str) -> Option<&'static str> {
    // The URL parser drops some of these, so `value` would not have the scheme it seems to.
    if value.bytes().any(|b| b.is_ascii_control()) {
        return Some("a control character in it");
    }
    let mut url = Url::parse(&resolving(value)).ok()?;
    // As reqwest hands it over.
    if url.port().is_none() && url.scheme().starts_with("socks") {
        let _ = url.set_port(Some(DEFAULT_PORT));
    }
    let uri = url.as_str().parse::<http::Uri>().ok();
    match uri.as_ref().and_then(|uri| uri.authority()) {
        Some(_) => None,
        None => Some("the http client cannot read it"),
    }
}

/// `value` with an address host in another spelling (`127.1`) written out, `None` when it has
/// none. The URL parser does that for http(s) only, and the client looks such a host up as if
/// it were a name.
fn with_plain_address(value: &str) -> Option<String> {
    let mut url = Url::parse(value).ok()?;
    let Some(url::Host::Domain(host)) = url.host() else {
        return None;
    };
    let Ok(gosub_dns::Host::Ip(ip)) = gosub_dns::Host::parse(host) else {
        return None;
    };
    url.set_ip_host(ip).ok()?;
    Some(url.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(set: &[(&str, &str)]) -> ProxyVars {
        ProxyVars::read(|name| set.iter().find(|(n, _)| *n == name).map(|(_, v)| v.to_string()))
    }

    #[test]
    fn the_uppercase_name_wins_and_an_empty_value_is_unset() {
        assert!(!vars(&[]).names_one());
        assert!(!vars(&[("HTTPS_PROXY", "  "), ("NO_PROXY", "*")]).names_one());
        for name in [
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            assert!(vars(&[(name, "http://proxy.test:3128")]).names_one(), "{name}");
        }
        let all = |set: &[(&str, &str)]| vars(set).all.unwrap().value;
        assert_eq!(all(&[("ALL_PROXY", " a.test "), ("all_proxy", "b.test")]), "a.test");
        assert_eq!(all(&[("ALL_PROXY", " "), ("all_proxy", "b.test")]), "b.test");
    }

    #[test]
    fn http_proxy_is_not_taken_in_a_cgi_process() {
        let cgi = ("REQUEST_METHOD", "GET");
        assert!(!vars(&[cgi, ("HTTP_PROXY", "http://proxy.test:3128")]).names_one());
        assert!(vars(&[cgi, ("http_proxy", "http://proxy.test:3128")]).names_one());
    }

    #[test]
    fn each_variable_is_a_rule_for_its_scheme() {
        let set = vars(&[
            ("HTTP_PROXY", "http://h.test"),
            ("HTTPS_PROXY", "s.test:3128"),
            ("ALL_PROXY", "socks5h://a.test"),
            ("NO_PROXY", "direct.test"),
        ]);
        assert_eq!(
            set.for_http(),
            ProxyConfig::Rules(vec![
                ProxyRule::http("http://h.test").bypassing("direct.test"),
                ProxyRule::https("http://s.test:3128").bypassing("direct.test"),
                ProxyRule::all("socks5h://a.test").bypassing("direct.test"),
            ])
        );
        assert_eq!(vars(&[("NO_PROXY", "direct.test")]).for_http(), ProxyConfig::System);
    }

    fn system(http: Option<&str>, https: Option<&str>, bypass: Option<&str>) -> Option<SystemProxy> {
        let var = |scheme: &str, value: Option<&str>| {
            value.map(|value| Var {
                name: format!("the system's {scheme} proxy"),
                value: value.into(),
            })
        };
        Some(SystemProxy {
            http: var("HTTP", http),
            https: var("HTTPS", https),
            bypass: bypass.map(String::from),
        })
    }

    #[test]
    fn the_system_s_proxy_counts_when_no_variable_names_one() {
        let read = || system(Some("h.test:3128"), Some("s.test"), Some("local"));
        for (set, no_proxy) in [
            (&[][..], "local"),
            (&[("NO_PROXY", "direct.test")], "direct.test,local"),
            // A request header in a CGI process, not a proxy.
            (&[("REQUEST_METHOD", "GET"), ("HTTP_PROXY", "http://v.test")], "local"),
        ] {
            assert_eq!(
                vars(set).or_system(read).for_http(),
                ProxyConfig::Rules(vec![
                    ProxyRule::http("http://h.test:3128").bypassing(no_proxy),
                    ProxyRule::https("http://s.test").bypassing(no_proxy),
                ])
            );
        }
        for name in ["HTTP_PROXY", "https_proxy", "ALL_PROXY"] {
            let set = [(name, "http://v.test")];
            let with_system = vars(&set).or_system(|| panic!("the system was asked"));
            assert_eq!(with_system.for_http(), vars(&set).for_http(), "{name}");
        }
        // Read and nothing set, so sonar has nothing to read itself.
        let none = vars(&[]).or_system(|| system(None, None, Some("local")));
        assert_eq!(none.for_http(), ProxyConfig::Rules(Vec::new()));
        assert_eq!(vars(&[]).or_system(|| None).for_http(), ProxyConfig::System);
    }

    #[test]
    fn the_system_s_proxy_is_for_http_only() {
        let set = vars(&[]).or_system(|| system(Some("h.test"), Some("s.test"), None));
        assert!(!set.names_one());
        assert!(set.for_dns().is_none() && set.dns_proxy_hosts().is_empty());
        assert!(set.for_protocols().for_target("page.test", 70).unwrap().is_none());
    }

    #[test]
    fn an_unusable_system_proxy_is_named() {
        for bad in [
            "${PROXY_HOST}:3128",
            "bad host:3128",
            "h.test:99999",
            "ftp://alice:hunter2@h.test",
        ] {
            for (http, https, name) in [
                (Some(bad), Some("s.test"), "the system's HTTP proxy"),
                (Some("h.test"), Some(bad), "the system's HTTPS proxy"),
            ] {
                let set = vars(&[]).or_system(|| system(http, https, None));
                let why = set.unusable().unwrap();
                assert!(why.starts_with(name) && !why.contains("hunter2"), "{why}");
                assert!(!format!("{set:?}").contains("hunter2"), "{set:?}");
            }
        }
        let good = vars(&[]).or_system(|| system(Some("[::1]:3128"), Some("s.test"), None));
        assert_eq!(good.unusable(), None);
    }

    #[test]
    fn a_socks_proxy_resolves_the_names() {
        for (value, url) in [
            ("socks5://u:p@a.test:9", "socks5h://u:p@a.test:9"),
            ("SOCKS5://a.test", "socks5h://a.test"),
            ("socks5h://a.test", "socks5h://a.test"),
            ("socks4://a.test", "socks4a://a.test"),
            ("socks4a://a.test", "socks4a://a.test"),
            ("https://a.test", "https://a.test"),
            ("socks5://127.1:9", "socks5h://127.0.0.1:9"),
            ("socks5h://u:p%40@2130706433:9", "socks5h://u:p%40@127.0.0.1:9"),
            ("socks4://0x7f.1", "socks4a://127.0.0.1"),
            ("socks5://[::1]:9", "socks5h://[::1]:9"),
        ] {
            assert_eq!(
                vars(&[("ALL_PROXY", value)]).for_http(),
                ProxyConfig::Rules(vec![ProxyRule::all(url)]),
                "{value}"
            );
        }
    }

    #[test]
    fn the_engine_protocols_get_all_proxy_and_the_bypass_list() {
        let set = vars(&[("ALL_PROXY", "socks5://a.test:9"), ("NO_PROXY", "direct.test")]).for_protocols();
        assert_eq!(set.for_target("page.test", 70).unwrap().unwrap().host, "a.test");
        assert!(set.for_target("direct.test", 70).unwrap().is_none());
        let unusable = vars(&[("ALL_PROXY", "socks://a.test:9")]).for_protocols();
        assert!(unusable.for_target("page.test", 70).is_err());
    }

    /// Each kind of value is judged as gosub-sonar's `Fetcher::new` does, which has the last
    /// word, and the reason names the variable and shows the value as it was set.
    #[test]
    fn an_unusable_value_is_named() {
        for (value, usable) in [
            ("proxy.test:3128", true),
            ("http://u:p@proxy.test", true),
            ("https://proxy.test", true),
            ("socks5://127.0.0.1:9", true),
            ("socks4://[::1]:9", true),
            ("socks://proxy.test", false),
            ("ftp://proxy.test", false),
            ("http://", false),
            ("socks5://alice:hunter2@bad host:9", false),
            ("socks5://alice:hunter2@proxy.test:99999", false),
        ] {
            for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
                let set = vars(&[(name, value)]);
                let why = set.unusable();
                assert_eq!(why.is_none(), usable, "{value}: {why:?}");
                let config = gosub_sonar::FetcherConfig {
                    proxy: set.for_http(),
                    ..Default::default()
                };
                let built = gosub_sonar::Fetcher::new(config, std::sync::Arc::new(gosub_sonar::NullContext));
                assert_eq!(built.is_ok(), usable, "{value}");
                if let Some(why) = why {
                    assert!(
                        why.starts_with(name) && !why.contains("hunter2") && !why.contains("alice"),
                        "{why}"
                    );
                    assert!(!why.contains("socks5h"), "{why}");
                }
            }
        }
    }

    /// sonar takes these and then goes out without the proxy.
    #[test]
    fn a_value_the_http_client_skips_is_unusable() {
        let long = format!("socks5://u:{}@proxy.test:9", "x".repeat(70_000));
        // Too long with the port only.
        let host = "socks5h://u:@proxy.test";
        let long_with_port = format!("socks5h://u:{}@proxy.test", "x".repeat(65_534 - host.len()));
        for value in [
            "socks5://alice:hunter2@b\u{fc}cher.test:9",
            "socks5h://alice:hunter2@b%C3%BCcher.test:9",
            "socks4://alice:hunter2@a%2etest",
            "socks5://alice:hunter2@a\"b.test:9",
            "http://alice:hunter2@${PROXY_HOST}:3128",
            "\"proxy\"",
            "so\tcks5://alice:hunter2@127.0.0.1:9",
            "\u{1}socks5://alice:hunter2@proxy.test:9",
            &long,
            &long_with_port,
        ] {
            for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
                let why = vars(&[(name, value)]).unusable();
                assert!(
                    why.as_ref()
                        .is_some_and(|why| why.starts_with(name) && !why.contains("hunter2") && !why.contains("alice")),
                    "{value}: {why:?}"
                );
            }
        }
        for value in [
            "socks5://xn--bcher-kva.test:9",
            "socks5://my_proxy.test.:9",
            "http://b\u{fc}cher.test:9",
            "http://:p@proxy.test:9",
            "http://token@proxy.test:3128",
            "http://token:@proxy.test:3128",
            "token@proxy.test:3128",
            "socks5://token@127.1:9",
            "http://us%40er:p%3Ass@proxy.test:9",
        ] {
            assert_eq!(vars(&[("ALL_PROXY", value)]).unusable(), None, "{value}");
        }
    }

    #[test]
    fn an_unusable_value_goes_by_the_variable_it_was_read_from() {
        let cgi = [
            ("REQUEST_METHOD", "GET"),
            ("HTTP_PROXY", "ftp://a.test"),
            ("http_proxy", "ftp://b.test"),
        ];
        let why = vars(&cgi).unusable().unwrap();
        assert!(why.starts_with("http_proxy") && why.contains("b.test"), "{why}");
    }

    /// The network process's settings can end up in a log.
    #[test]
    fn debug_hides_the_credentials() {
        let set = vars(&[
            ("HTTP_PROXY", "alice:hunter2@h.test"),
            ("HTTPS_PROXY", "http://alice:hunter2@s.test"),
            ("ALL_PROXY", "socks5://alice:hunter2@a.test"),
        ]);
        let shown = format!("{set:?}");
        assert!(!shown.contains("hunter2") && !shown.contains("alice"), "{shown}");
        for value in [
            "socks5://alice:hun/ter2@a.test",
            "http://alice:hun#ter2@a.test",
            "alice:hun?ter2@a.test",
            "alice:hunter2@a.test/?next=http://b.test",
        ] {
            let shown = format!("{:?}", vars(&[("ALL_PROXY", value)]));
            assert!(!shown.contains("ter2") && !shown.contains("alice"), "{shown}");
        }
        assert!(shown.contains("a.test"), "{shown}");
    }
}
