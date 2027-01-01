//! The override table (`dns.local.table`): names and wildcards mapped to fixed addresses,
//! or blocked.

use crate::{Host, Name, Purpose, ResolveError, Resolver, Resolving, SettingError, Source};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

const SETTING: &str = "dns.local.table";

/// Entries after this many are left out. The table goes to the network process in one
/// message, capped at 16 MiB; 100000 entries of normal names take 3 to 5 MiB.
const MAX_ENTRIES: usize = 100_000;

/// How long the names in the table may be together, in bytes. A name that does not fit is
/// left out.
const MAX_NAMES_LEN: usize = 8 * 1024 * 1024;

/// What a table entry resolves to.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Target {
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
    /// Parses `dns.local.table`: comma-separated `name=address` entries. Bad entries,
    /// entries after the first [`MAX_ENTRIES`] and names over [`MAX_NAMES_LEN`] are skipped
    /// and reported as warnings.
    pub(crate) fn parse(text: &str) -> (OverrideTable, Vec<SettingError>) {
        let mut warnings = Vec::new();
        let mut warn = |entry: &str, problem: &str| {
            warnings.push(SettingError::new(SETTING, format!("'{entry}' is left out: {problem}")));
        };
        // Per name: blocked or not, and its addresses, in input order. `index` finds a name's
        // slot without scanning the list.
        let mut names: Vec<(Key, (bool, Vec<IpAddr>))> = Vec::new();
        let mut index: HashMap<Key, usize> = HashMap::new();
        let mut seen: HashSet<(usize, IpAddr)> = HashSet::new();
        let mut names_len = 0;
        let mut too_long = 0;
        let mut entries = text.split(',').map(str::trim).filter(|e| !e.is_empty());
        for entry in entries.by_ref().take(MAX_ENTRIES) {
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
            let at = match index.get(&key) {
                Some(&at) => at,
                None if names_len + key.1.len() > MAX_NAMES_LEN => {
                    too_long += 1;
                    continue;
                }
                None => {
                    names_len += key.1.len();
                    names.push((key.clone(), (false, Vec::new())));
                    index.insert(key, names.len() - 1);
                    names.len() - 1
                }
            };
            let (blocked, addrs) = &mut names[at].1;
            match addr {
                None => *blocked = true,
                Some(ip) => {
                    if seen.insert((at, ip)) {
                        addrs.push(ip);
                    }
                }
            }
        }
        let skipped = entries.count();

        let mut table = OverrideTable::default();
        for ((wildcard, name), (blocked, addrs)) in names {
            let target = match (blocked, addrs.is_empty()) {
                (true, true) => Target::Blocked,
                (false, false) => Target::Addrs(addrs),
                _ => {
                    let shown = if wildcard { format!("*.{name}") } else { name.clone() };
                    warn(&shown, "it is both blocked and given an address");
                    continue;
                }
            };
            if wildcard {
                table.wildcard.insert(name, target);
            } else {
                table.exact.insert(name, target);
            }
        }
        crate::config::list_first(&mut warnings, SETTING);
        if too_long > 0 {
            warnings.push(SettingError::new(
                SETTING,
                format!("the names are over 8 MiB together; entries that do not fit and are left out: {too_long}"),
            ));
        }
        if skipped > 0 {
            warnings.push(SettingError::new(
                SETTING,
                format!("only the first {MAX_ENTRIES} entries are used; {skipped} more are left out"),
            ));
        }
        (table, warnings)
    }

    /// Drops the entries that give an address.
    pub(crate) fn keep_blocks(&mut self) {
        self.exact.retain(|_, target| *target == Target::Blocked);
        self.wildcard.retain(|_, target| *target == Target::Blocked);
    }

    pub fn is_empty(&self) -> bool {
        self.exact.is_empty() && self.wildcard.is_empty()
    }

    /// The most labels in a wildcard's domain: no longer suffix can match.
    fn longest_wildcard(&self) -> usize {
        self.wildcard.keys().map(|k| k.split('.').count()).max().unwrap_or(0)
    }

    /// Exact match first, then wildcards from the longest suffix down. The walk starts at
    /// `longest` labels, so a long host from a page costs no more than the table needs.
    fn get(&self, name: &str, longest: usize) -> Option<&Target> {
        if let Some(target) = self.exact.get(name) {
            return Some(target);
        }
        let labels = name.split('.').count();
        let take = longest.min(labels - 1);
        if take == 0 {
            return None;
        }
        let mut rest = name;
        for _ in 0..labels - take {
            rest = rest.split_once('.')?.1;
        }
        loop {
            if let Some(target) = self.wildcard.get(rest) {
                return Some(target);
            }
            rest = rest.split_once('.')?.1;
        }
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
    if name
        .rsplit_once(':')
        .is_some_and(|(host, port)| !host.contains(':') && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err("an override has no port");
    }
    if !wildcard && crate::parse_ip_literal(name).is_some() {
        return Err("an IP address is no name");
    }
    // The url crate's mapping, so an IDN entry matches the punycode host the URL parser gives.
    // A wildcard's domain is normalized as a name under it would be.
    let name = if wildcard {
        format!("x.{name}")
    } else {
        name.to_string()
    };
    let ascii = idna::domain_to_ascii_cow(name.as_bytes(), idna::AsciiDenyList::URL).map_err(|_| "not a host name")?;
    match Host::parse(&ascii) {
        Ok(Host::Name(name)) if name.is_localhost() => Err("localhost always answers loopback"),
        // The mapping can drop every character of the domain (`*.\u{ad}`), leaving `x`.
        Ok(Host::Name(name)) if wildcard => match name.as_str().strip_prefix("x.") {
            Some(domain) if !domain.is_empty() => Ok((true, domain.to_string())),
            _ => Err("no name"),
        },
        Ok(Host::Name(name)) => Ok((false, name.as_str().to_string())),
        Ok(Host::Ip(_)) => Err("an IP address is no name"),
        Err(_) => Err("not a host name"),
    }
}

fn parse_addr(addr: &str) -> Result<IpAddr, &'static str> {
    match addr.parse::<IpAddr>() {
        Ok(ip) if ip.to_canonical().is_unspecified() => Err("0.0.0.0 and :: reach this machine; use 'name=' to block"),
        Ok(ip) => Ok(ip),
        Err(_) if addr.parse::<SocketAddr>().is_ok() => Err("an override has no port"),
        Err(_) => Err("not an IP address"),
    }
}

/// Answers from the override table and passes other names to `next`.
pub(crate) struct Overrides {
    table: OverrideTable,
    longest: usize,
    next: Arc<dyn Resolver>,
}

impl Overrides {
    pub(crate) fn new(table: OverrideTable, next: Arc<dyn Resolver>) -> Overrides {
        let longest = table.longest_wildcard();
        Overrides { table, longest, next }
    }
}

impl Resolver for Overrides {
    fn resolve(&self, name: &Name, purpose: Purpose) -> Resolving {
        match self.table.get(name.as_str(), self.longest) {
            // Overrides replace the upstream answer; they are never merged.
            Some(Target::Addrs(addrs)) => {
                let answer = crate::fixed(addrs.clone(), Source::Override);
                Box::pin(async move { Ok(answer) })
            }
            Some(Target::Blocked) => Box::pin(async { Err(ResolveError::Blocked) }),
            None => self.next.resolve(name, purpose),
        }
    }

    fn blocks(&self, name: &Name) -> bool {
        match self.table.get(name.as_str(), self.longest) {
            Some(target) => *target == Target::Blocked,
            None => self.next.blocks(name),
        }
    }

    fn flush(&self) {
        self.next.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MAX_LISTED;
    use crate::lookup;
    use crate::testing::{ips, Fake};
    use std::net::{Ipv4Addr, Ipv6Addr};

    /// Answers 192.0.2.1 and 2001:db8::1.
    fn upstream() -> Arc<Fake> {
        Fake::all(&[IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), "2001:db8::1".parse().unwrap()])
    }

    fn resolver(text: &str) -> (Overrides, Arc<Fake>) {
        let (table, warnings) = OverrideTable::parse(text);
        assert!(warnings.is_empty(), "{warnings:?}");
        let upstream = upstream();
        (Overrides::new(table, upstream.clone()), upstream)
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
        assert!(upstream.asked().is_empty());
        // Also for the proxy's own name.
        assert_eq!(ips(&lookup(&dns, "a.test", Purpose::Proxy).await.unwrap()), [LOCAL]);
    }

    #[tokio::test]
    async fn a_name_not_in_the_table_goes_upstream() {
        let (dns, upstream) = resolver("a.test=127.0.0.1");
        let answer = lookup(&dns, "b.test", Purpose::Page).await.unwrap();
        assert_eq!(answer.source, Source::System);
        assert_eq!(upstream.asked(), ["b.test"]);
    }

    #[tokio::test]
    async fn several_addresses_repeat_the_name_and_count_once() {
        let (dns, _) = resolver(" a.test=127.0.0.1 , a.test=::1,a.test=127.0.0.1,");
        let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), [LOCAL, IpAddr::V6(Ipv6Addr::LOCALHOST)]);
    }

    #[tokio::test]
    async fn entries_are_normalized_as_a_lookup_is() {
        let (dns, upstream) = resolver("A.Test.=127.0.0.1,\u{4f8b}\u{3048}.jp=127.0.0.2,*.B.Test=127.0.0.3");
        assert_eq!(ips(&lookup(&dns, "a.test", Purpose::Page).await.unwrap()), [LOCAL]);
        // The URL parser turns this into punycode.
        let host = url::Url::parse("http://\u{4f8b}\u{3048}.jp/")
            .unwrap()
            .host_str()
            .unwrap()
            .to_string();
        let answer = lookup(&dns, &host, Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), ["127.0.0.2".parse::<IpAddr>().unwrap()]);
        let answer = lookup(&dns, "x.b.test", Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), ["127.0.0.3".parse::<IpAddr>().unwrap()]);
        assert!(upstream.asked().is_empty());
    }

    /// The table takes the hosts the URL parser takes, odd ones included, so each can be
    /// overridden.
    #[tokio::test]
    async fn hosts_the_url_parser_accepts_can_be_overridden() {
        let (dns, upstream) =
            resolver("a~b.test=127.0.0.1,a..test=127.0.0.1,*.dev.test=127.0.0.1,*.5=127.0.0.1,*.+5=127.0.0.1");
        for url in [
            "http://a~b.test/",
            "http://a..test/",
            "http://.dev.test/",
            "http://x..dev.test/",
            // The URL parser leaves a gopher host as written.
            "gopher://a.5/",
            "http://a.+5/",
        ] {
            let host = url::Url::parse(url).unwrap().host_str().unwrap().to_string();
            let answer = lookup(&dns, &host, Purpose::Page).await.unwrap();
            assert_eq!(ips(&answer), [LOCAL], "{url}");
        }
        assert!(upstream.asked().is_empty());
    }

    #[tokio::test]
    async fn whitespace_around_the_equals_sign_is_trimmed() {
        let (dns, _) = resolver("a.test = 127.0.0.1 ,  *.b.test =");
        assert_eq!(ips(&lookup(&dns, "a.test", Purpose::Page).await.unwrap()), [LOCAL]);
        let blocked = lookup(&dns, "x.b.test", Purpose::Page).await.unwrap_err();
        assert_eq!(blocked, ResolveError::Blocked);
    }

    /// A host from a page can be very long. Only suffixes as long as the longest wildcard are
    /// looked at, so the time does not grow with the square of the host's length.
    #[tokio::test]
    async fn a_long_host_is_matched_in_linear_time() {
        let (dns, _) = resolver("*.dev.test=127.0.0.1");
        let host = format!("{}dev.test", "a.".repeat(128 * 1024));
        let started = std::time::Instant::now();
        let answer = lookup(&dns, &host, Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), [LOCAL]);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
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
        assert!(upstream.asked().is_empty());
    }

    /// What the table blocks is told without a lookup, through every layer above it; an
    /// address in the table lets a name through a blocked wildcard.
    #[test]
    fn a_blocked_name_is_told_without_a_lookup() {
        let (table, warnings) = OverrideTable::parse("ads.test=,*.ads.test=,ok.ads.test=192.0.2.9");
        assert!(warnings.is_empty(), "{warnings:?}");
        let upstream = upstream();
        let overrides = Arc::new(Overrides::new(table, upstream.clone()));
        let cached = Arc::new(crate::cache::Cache::new(overrides, crate::DnsConfig::default().cache));
        let dns = crate::Swappable::new(cached);
        for (host, blocked) in [
            ("ads.test", true),
            ("ADS.Test.", true),
            ("a.b.ads.test", true),
            ("ok.ads.test", false),
            ("page.test", false),
            ("localhost", false),
            ("192.0.2.1", false),
            ("ads.test..", true),
        ] {
            assert_eq!(crate::blocks(&dns, host), blocked, "{host}");
        }
        assert!(upstream.asked().is_empty());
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
        assert_eq!(upstream.asked(), ["dev.test", "xdev.test"]);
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
            ("p.test:8080=127.0.0.1", "an override has no port"),
            ("*.p.test:8080=", "an override has no port"),
            (
                "z.test=0.0.0.0",
                "0.0.0.0 and :: reach this machine; use 'name=' to block",
            ),
            ("z.test=::", "0.0.0.0 and :: reach this machine; use 'name=' to block"),
            ("*=127.0.0.1", "a '*' only goes in front, as '*.'"),
            ("a.*.test=127.0.0.1", "a '*' only goes in front, as '*.'"),
            ("*a.test=127.0.0.1", "a '*' only goes in front, as '*.'"),
            ("*.=127.0.0.1", "no name"),
            ("*.\u{ad}=127.0.0.1", "no name"),
            ("*..=127.0.0.1", "not a host name"),
            ("=127.0.0.1", "no name"),
            ("junk", "not name=address"),
            ("n.test=nonsense", "not an IP address"),
            ("n.test=1.2.3", "not an IP address"),
            ("bad name.test=127.0.0.1", "not a host name"),
            ("xn--a.test=127.0.0.1", "not a host name"),
            ("*.localhost=", "localhost always answers loopback"),
            ("*.a.localhost=127.0.0.2", "localhost always answers loopback"),
            (
                "z.test=::ffff:0.0.0.0",
                "0.0.0.0 and :: reach this machine; use 'name=' to block",
            ),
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
            let dns = Overrides::new(table, upstream());
            assert_eq!(
                ips(&lookup(&dns, "good.test", Purpose::Page).await.unwrap()),
                [LOCAL],
                "{entry}"
            );
        }
    }

    #[tokio::test]
    async fn entries_past_the_limit_are_left_out() {
        let entries: Vec<String> = (0..MAX_ENTRIES + 2).map(|i| format!("n{i}.test=127.0.0.1")).collect();
        let (table, warnings) = OverrideTable::parse(&entries.join(","));
        assert_eq!(
            warnings,
            [SettingError {
                setting: "dns.local.table".into(),
                problem: format!("only the first {MAX_ENTRIES} entries are used; 2 more are left out"),
            }]
        );
        let upstream = upstream();
        let dns = Overrides::new(table, upstream.clone());
        let last = format!("n{}.test", MAX_ENTRIES - 1);
        assert_eq!(ips(&lookup(&dns, &last, Purpose::Page).await.unwrap()), [LOCAL]);
        let past = format!("n{MAX_ENTRIES}.test");
        lookup(&dns, &past, Purpose::Page).await.unwrap();
        assert_eq!(upstream.asked(), [past]);
    }

    fn problems(warnings: &[SettingError]) -> Vec<&str> {
        warnings.iter().map(|w| w.problem.as_str()).collect()
    }

    /// The names stop at the byte limit, before the entry limit. A name in the table already
    /// takes no more room, so a block for it still counts.
    #[test]
    fn names_over_the_byte_limit_are_left_out() {
        // 200 bytes each.
        let name = |i: usize| format!("{i:06}{}.test", "a".repeat(189));
        let mut entries: Vec<String> = (0..MAX_ENTRIES - 1).map(|i| format!("{}=127.0.0.1", name(i))).collect();
        entries.push(format!("{}=", name(0)));
        let (table, warnings) = OverrideTable::parse(&entries.join(","));
        let fit = MAX_NAMES_LEN / 200;
        assert_eq!(
            problems(&warnings),
            [
                format!("'{}' is left out: it is both blocked and given an address", name(0)),
                format!(
                    "the names are over 8 MiB together; entries that do not fit and are left out: {}",
                    MAX_ENTRIES - 1 - fit
                ),
            ]
        );
        assert_eq!(table.exact.len(), fit - 1);
        assert!(table.exact.contains_key(&name(fit - 1)));
        assert!(!table.exact.contains_key(&name(fit)));
    }

    /// A name over the limit on its own does not take the entries after it along.
    #[test]
    fn a_huge_name_is_left_out_alone() {
        for name in [
            "a".repeat(18 * 1024 * 1024),
            format!("*.{}", "a.".repeat(9 * 1024 * 1024)),
        ] {
            let (table, warnings) = OverrideTable::parse(&format!("{name}=,ads.test="));
            assert_eq!(
                problems(&warnings),
                ["the names are over 8 MiB together; entries that do not fit and are left out: 1"]
            );
            assert_eq!(table, OverrideTable::parse("ads.test=").0);
        }
    }

    /// What counts is the name as it is kept: U+338F is three bytes and becomes `kg`, U+4F8B
    /// is three and becomes `xn--fsq`.
    #[test]
    fn names_count_as_they_are_kept() {
        for (room, name, kept) in [(2, "\u{338f}", 1), (3, "\u{4f8b}", 0)] {
            let long = "a".repeat(MAX_NAMES_LEN - room);
            let (table, warnings) = OverrideTable::parse(&format!("{long}=,{name}="));
            assert_eq!(table.exact.len(), 1 + kept, "{name}");
            assert_eq!(warnings.len(), 1 - kept, "{name}");
        }
    }

    /// A list of a few MiB goes whole.
    #[test]
    fn a_normal_block_list_is_kept_whole() {
        let entries: Vec<String> = (0..MAX_ENTRIES)
            .map(|i| format!("ads{i:06}.metrics.tracker-network.example.com="))
            .collect();
        let text = entries.join(",");
        assert!(text.len() > 4 * 1024 * 1024);
        let (table, warnings) = OverrideTable::parse(&text);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(table.exact.len(), MAX_ENTRIES);
    }

    /// Many refused entries are counted, and a long one is quoted in part.
    #[test]
    fn warnings_stay_short() {
        let refused: Vec<String> = (0..MAX_ENTRIES).map(|i| format!("{i:06}{}", "j".repeat(149))).collect();
        let (_, warnings) = OverrideTable::parse(&refused.join(","));
        assert_eq!(warnings.len(), MAX_LISTED + 1);
        assert_eq!(
            warnings[0].problem,
            format!("'{}' is left out: not name=address", refused[0])
        );
        assert_eq!(
            warnings[MAX_LISTED].problem,
            format!("{} more like these are not listed", MAX_ENTRIES - MAX_LISTED)
        );

        // Three bytes a character: with one byte in front the cuts fall inside one.
        for front in ["", "a"] {
            let entry = format!("{front}{}", "\u{4f8b}".repeat(6 * 1024 * 1024));
            let (_, warnings) = OverrideTable::parse(&entry);
            let [warning] = &warnings[..] else {
                panic!("{} warnings", warnings.len());
            };
            assert!(warning.problem.len() <= 520, "{}", warning.problem.len());
            assert!(warning.problem.starts_with(&format!("'{front}\u{4f8b}")), "{warning}");
            assert!(warning.problem.contains("\u{4f8b}...\u{4f8b}"), "{warning}");
            assert!(
                warning.problem.ends_with("' is left out: not name=address"),
                "{warning}"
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
