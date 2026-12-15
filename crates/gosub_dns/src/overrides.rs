//! The override table (`dns.local.table`): names and wildcards mapped to fixed addresses,
//! or blocked.

use crate::{Answer, Host, Name, Purpose, ResolveError, Resolver, Resolving, SettingError, Source};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

const SETTING: &str = "dns.local.table";

/// What a table entry resolves to.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Target {
    /// Fixed addresses, in the order they were written.
    Addrs(Vec<IpAddr>),
    /// Lookups fail with [`ResolveError::Blocked`].
    Blocked,
}

/// Names are stored normalized, the same way a lookup normalizes them.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OverrideTable {
    exact: HashMap<String, Target>,
    /// Keyed by the part after `*.`, so `*.dev.test` is stored as `dev.test`.
    wildcard: HashMap<String, Target>,
}

impl OverrideTable {
    /// Parses `dns.local.table`: comma-separated `name=address` entries. Bad entries are
    /// skipped and reported as warnings.
    pub fn parse(text: &str) -> (OverrideTable, Vec<SettingError>) {
        let mut warnings = Vec::new();
        let mut warn = |entry: &str, problem: &str| {
            warnings.push(SettingError {
                setting: SETTING.to_string(),
                problem: format!("'{entry}' is left out: {problem}"),
            });
        };
        // Per name: blocked or not, and its addresses, in input order.
        let mut names: Vec<(Key, (bool, Vec<IpAddr>))> = Vec::new();
        for entry in text.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let Some((name, addr)) = entry.split_once('=') else {
                warn(entry, "not name=address");
                continue;
            };
            let key = match parse_name(name.trim()) {
                Ok(key) => key,
                Err(problem) => {
                    warn(entry, problem);
                    continue;
                }
            };
            let addr = addr.trim();
            let addr = if addr.is_empty() {
                None
            } else {
                match parse_addr(addr) {
                    Ok(ip) => Some(ip),
                    Err(problem) => {
                        warn(entry, problem);
                        continue;
                    }
                }
            };
            let at = match names.iter().position(|(k, _)| *k == key) {
                Some(at) => at,
                None => {
                    names.push((key, (false, Vec::new())));
                    names.len() - 1
                }
            };
            let (blocked, addrs) = &mut names[at].1;
            match addr {
                None => *blocked = true,
                Some(ip) if !addrs.contains(&ip) => addrs.push(ip),
                Some(_) => {}
            }
        }

        let mut table = OverrideTable::default();
        for ((wildcard, name), (blocked, addrs)) in names {
            let target = match (blocked, addrs.is_empty()) {
                (true, true) => Target::Blocked,
                (false, false) => Target::Addrs(addrs),
                _ => {
                    let shown = if wildcard { format!("*.{name}") } else { name.clone() };
                    warnings.push(SettingError {
                        setting: SETTING.to_string(),
                        problem: format!("'{shown}' is left out: it is both blocked and given an address"),
                    });
                    continue;
                }
            };
            if wildcard {
                table.wildcard.insert(name, target);
            } else {
                table.exact.insert(name, target);
            }
        }
        (table, warnings)
    }

    pub fn is_empty(&self) -> bool {
        self.exact.is_empty() && self.wildcard.is_empty()
    }

    /// Exact match first, then wildcards from the longest suffix down.
    pub fn get(&self, name: &Name) -> Option<&Target> {
        let name = name.as_str();
        if let Some(target) = self.exact.get(name) {
            return Some(target);
        }
        let mut rest = name;
        while let Some((_, parent)) = rest.split_once('.') {
            if let Some(target) = self.wildcard.get(parent) {
                return Some(target);
            }
            rest = parent;
        }
        None
    }
}

/// (is wildcard, normalized name)
type Key = (bool, String);

fn parse_name(name: &str) -> Result<Key, &'static str> {
    let (wildcard, name) = match name.strip_prefix("*.") {
        Some(rest) => (true, rest),
        None => (false, name),
    };
    if name.contains('*') {
        return Err("a '*' only goes in front, as '*.'");
    }
    if name.is_empty() {
        return Err("no name");
    }
    if crate::parse_ip_literal(name).is_some() {
        return Err("an IP address is no name");
    }
    // Same IDN mapping the URL parser uses, so `例え.jp` matches `http://例え.jp/`.
    let ascii = idna::domain_to_ascii(name).map_err(|_| "not a host name")?;
    // domain_to_ascii accepts characters a URL host can't contain; such an entry would
    // never match.
    if !ascii.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) {
        return Err("not a host name");
    }
    match Host::parse(&ascii) {
        Ok(Host::Name(name)) if name.is_localhost() => Err("localhost always answers loopback"),
        Ok(Host::Name(name)) => Ok((wildcard, name.as_str().to_string())),
        Ok(Host::Ip(_)) => Err("an IP address is no name"),
        Err(_) => Err("not a host name"),
    }
}

fn parse_addr(addr: &str) -> Result<IpAddr, &'static str> {
    match addr.parse::<IpAddr>() {
        // 0.0.0.0 and :: connect to this machine. Use `name=` to block.
        Ok(ip) if ip.is_unspecified() => Err("0.0.0.0 and :: reach this machine; use 'name=' to block"),
        Ok(ip) => Ok(ip),
        Err(_) if addr.parse::<SocketAddr>().is_ok() => Err("an override has no port"),
        Err(_) => Err("not an IP address"),
    }
}

/// Answers from the override table and passes other names to `next`.
pub struct Overrides {
    table: OverrideTable,
    next: Arc<dyn Resolver>,
}

impl Overrides {
    pub fn new(table: OverrideTable, next: Arc<dyn Resolver>) -> Overrides {
        Overrides { table, next }
    }
}

impl Resolver for Overrides {
    fn resolve(&self, name: &Name, purpose: Purpose) -> Resolving {
        match self.table.get(name) {
            // Overrides replace the upstream answer; they are never merged.
            Some(Target::Addrs(addrs)) => {
                let answer = Answer {
                    addrs: addrs.iter().map(|ip| SocketAddr::new(*ip, 0)).collect(),
                    valid_until: None,
                    source: Source::Override,
                    cached: false,
                };
                Box::pin(async move { Ok(answer) })
            }
            Some(Target::Blocked) => Box::pin(async { Err(ResolveError::Blocked) }),
            None => self.next.resolve(name, purpose),
        }
    }

    fn flush(&self) {
        self.next.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lookup;
    use parking_lot::Mutex;
    use std::net::{Ipv4Addr, Ipv6Addr};

    /// Fake upstream: answers 192.0.2.1 and 2001:db8::1, records the names asked.
    #[derive(Default)]
    struct Upstream {
        asked: Mutex<Vec<String>>,
    }

    impl Resolver for Upstream {
        fn resolve(&self, name: &Name, _purpose: Purpose) -> Resolving {
            self.asked.lock().push(name.as_str().to_string());
            Box::pin(async {
                Ok(Answer {
                    addrs: vec![
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 0),
                        SocketAddr::new("2001:db8::1".parse().unwrap(), 0),
                    ],
                    valid_until: None,
                    source: Source::System,
                    cached: false,
                })
            })
        }

        fn flush(&self) {}
    }

    fn resolver(text: &str) -> (Overrides, Arc<Upstream>) {
        let (table, warnings) = OverrideTable::parse(text);
        assert!(warnings.is_empty(), "{warnings:?}");
        let upstream = Arc::new(Upstream::default());
        (Overrides::new(table, upstream.clone()), upstream)
    }

    fn ips(answer: &Answer) -> Vec<IpAddr> {
        answer.addrs.iter().map(SocketAddr::ip).collect()
    }

    const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    /// The upstream's IPv6 address is not added to an IPv4 override.
    #[tokio::test]
    async fn an_override_replaces_the_upstream_answer() {
        let (dns, upstream) = resolver("a.test=127.0.0.1");
        let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), [LOCAL]);
        assert_eq!(answer.source, Source::Override);
        assert_eq!(answer.valid_until, None);
        assert!(!answer.cached);
        assert!(upstream.asked.lock().is_empty());
        // Also for the proxy's own name.
        assert_eq!(ips(&lookup(&dns, "a.test", Purpose::Proxy).await.unwrap()), [LOCAL]);
    }

    #[tokio::test]
    async fn a_name_not_in_the_table_goes_upstream() {
        let (dns, upstream) = resolver("a.test=127.0.0.1");
        let answer = lookup(&dns, "b.test", Purpose::Page).await.unwrap();
        assert_eq!(answer.source, Source::System);
        assert_eq!(*upstream.asked.lock(), ["b.test"]);
    }

    #[tokio::test]
    async fn several_addresses_repeat_the_name_and_count_once() {
        let (dns, _) = resolver(" a.test=127.0.0.1 , a.test=::1,a.test=127.0.0.1,");
        let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), [LOCAL, IpAddr::V6(Ipv6Addr::LOCALHOST)]);
    }

    #[tokio::test]
    async fn entries_are_normalized_as_a_lookup_is() {
        let (dns, upstream) = resolver("A.Test.=127.0.0.1,例え.jp=127.0.0.2,*.B.Test=127.0.0.3");
        assert_eq!(ips(&lookup(&dns, "a.test", Purpose::Page).await.unwrap()), [LOCAL]);
        // The URL parser turns this into punycode.
        let host = url::Url::parse("http://例え.jp/")
            .unwrap()
            .host_str()
            .unwrap()
            .to_string();
        let answer = lookup(&dns, &host, Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), ["127.0.0.2".parse::<IpAddr>().unwrap()]);
        let answer = lookup(&dns, "x.b.test", Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), ["127.0.0.3".parse::<IpAddr>().unwrap()]);
        assert!(upstream.asked.lock().is_empty());
    }

    #[tokio::test]
    async fn an_empty_address_blocks_the_name_without_asking_upstream() {
        let (dns, upstream) = resolver("ads.example=,*.ads.example=");
        for host in ["ads.example", "x.ads.example", "a.b.ads.example"] {
            assert_eq!(
                lookup(&dns, host, Purpose::Page).await.unwrap_err(),
                ResolveError::Blocked,
                "{host}"
            );
        }
        assert!(upstream.asked.lock().is_empty());
    }

    #[tokio::test]
    async fn a_wildcard_covers_every_name_under_the_domain_not_the_domain() {
        let (dns, upstream) = resolver("*.dev.test=127.0.0.1");
        for host in ["a.dev.test", "a.b.dev.test"] {
            assert_eq!(
                ips(&lookup(&dns, host, Purpose::Page).await.unwrap()),
                [LOCAL],
                "{host}"
            );
        }
        assert_eq!(
            lookup(&dns, "dev.test", Purpose::Page).await.unwrap().source,
            Source::System
        );
        assert_eq!(
            lookup(&dns, "xdev.test", Purpose::Page).await.unwrap().source,
            Source::System
        );
        assert_eq!(*upstream.asked.lock(), ["dev.test", "xdev.test"]);
    }

    #[tokio::test]
    async fn the_exact_name_wins_then_the_longest_wildcard() {
        let (dns, _) = resolver("*.test=127.0.0.1,*.b.test=127.0.0.2,a.b.test=127.0.0.3,*.c.b.test=");
        let answer = |host: &'static str| {
            let dns = &dns;
            async move { lookup(dns, host, Purpose::Page).await.map(|a| ips(&a)) }
        };
        assert_eq!(
            answer("a.b.test").await.unwrap(),
            ["127.0.0.3".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(
            answer("x.b.test").await.unwrap(),
            ["127.0.0.2".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(
            answer("x.y.b.test").await.unwrap(),
            ["127.0.0.2".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(answer("x.test").await.unwrap(), [LOCAL]);
        assert_eq!(answer("x.c.b.test").await.unwrap_err(), ResolveError::Blocked);
    }

    #[tokio::test]
    async fn an_entry_that_cannot_be_used_is_left_out_with_a_warning() {
        let refused = [
            ("localhost=127.0.0.2", "localhost always answers loopback"),
            ("a.localhost=127.0.0.2", "localhost always answers loopback"),
            ("127.0.0.1=127.0.0.2", "an IP address is no name"),
            ("[::1]=127.0.0.2", "an IP address is no name"),
            ("p.test=127.0.0.1:8080", "an override has no port"),
            ("p.test=[::1]:8080", "an override has no port"),
            (
                "z.test=0.0.0.0",
                "0.0.0.0 and :: reach this machine; use 'name=' to block",
            ),
            ("z.test=::", "0.0.0.0 and :: reach this machine; use 'name=' to block"),
            ("*=127.0.0.1", "a '*' only goes in front, as '*.'"),
            ("a.*.test=127.0.0.1", "a '*' only goes in front, as '*.'"),
            ("*a.test=127.0.0.1", "a '*' only goes in front, as '*.'"),
            ("*.=127.0.0.1", "no name"),
            ("=127.0.0.1", "no name"),
            ("junk", "not name=address"),
            ("n.test=nonsense", "not an IP address"),
            ("n.test=1.2.3", "not an IP address"),
            ("bad name.test=127.0.0.1", "not a host name"),
        ];
        for (entry, problem) in refused {
            let (table, warnings) = OverrideTable::parse(&format!("{entry},good.test=127.0.0.1"));
            assert_eq!(
                warnings,
                [SettingError {
                    setting: "dns.local.table".into(),
                    problem: format!("'{entry}' is left out: {problem}"),
                }],
                "{entry}"
            );
            let dns = Overrides::new(table, Arc::new(Upstream::default()));
            assert_eq!(
                ips(&lookup(&dns, "good.test", Purpose::Page).await.unwrap()),
                [LOCAL],
                "{entry}"
            );
        }
    }

    #[tokio::test]
    async fn a_name_both_blocked_and_given_an_address_is_left_out() {
        for text in ["x.test=,x.test=127.0.0.1", "*.x.test=127.0.0.1,*.x.test="] {
            let (table, warnings) = OverrideTable::parse(text);
            let shown = text.split('=').next().unwrap();
            assert_eq!(
                warnings,
                [SettingError {
                    setting: "dns.local.table".into(),
                    problem: format!("'{shown}' is left out: it is both blocked and given an address"),
                }],
                "{text}"
            );
            assert!(table.is_empty(), "{text}");
        }
    }

    #[test]
    fn an_empty_setting_is_an_empty_table() {
        for text in ["", " ", ",", " , "] {
            let (table, warnings) = OverrideTable::parse(text);
            assert!(table.is_empty() && warnings.is_empty(), "{text:?}");
        }
    }
}
