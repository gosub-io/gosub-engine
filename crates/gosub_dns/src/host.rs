//! Hosts as a URL gives them, and the rules every lookup applies before a resolver sees one.

use crate::ResolveError;
use cow_utils::CowUtils;
use std::net::{IpAddr, Ipv4Addr};

/// A host after the crate's rules: an IP literal, or a normalized name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Host {
    Ip(IpAddr),
    Name(Name),
}

/// A host name that is not an IP literal: ASCII, lowercase, without its trailing dot. Only
/// [`Host::parse`] makes one, so a resolver can compare names without normalizing them again.
///
/// `a.test.` and `a.test` are the same name: equal, and one key for an override or a cache.
/// That it was written with the dot is kept apart ([`Name::is_rooted`]), for a resolver that
/// hands the name to a lookup with a search list.
#[derive(Debug, Clone)]
pub struct Name {
    name: String,
    rooted: bool,
}

impl Name {
    pub fn as_str(&self) -> &str {
        &self.name
    }

    /// Whether the host was written with its trailing dot: this exact name, never one a
    /// search list makes of it (RFC 1034 3.1).
    pub fn is_rooted(&self) -> bool {
        self.rooted
    }

    /// `localhost` or a name under it.
    pub fn is_localhost(&self) -> bool {
        self.name == "localhost" || self.name.ends_with(".localhost")
    }
}

impl PartialEq for Name {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Eq for Name {}

impl std::hash::Hash for Name {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

impl std::fmt::Display for Name {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

impl Host {
    /// `host` as an IP literal in any spelling [`parse_ip_literal`] reads, or else as a name:
    /// lowercased, one trailing dot off. A name that is empty, not ASCII, holds a `%` or still
    /// ends in a dot is [`ResolveError::InvalidName`]: the URL parser leaves the host of some
    /// schemes as written, and decoding those is not this crate's job. A second dot would
    /// make a name that getaddrinfo reads as the one without it, but that compares unequal
    /// to it, and so would miss an override for it.
    ///
    /// A host [`parse_ip_literal`] reads only because it is lenient (`+2130706433`,
    /// `127.0.0.1..`, `[127.0.0.1]`) is [`ResolveError::InvalidName`] too: it is no address
    /// to the URL standard, so answering it as one would send a request where no other
    /// client would, and no lookup finds it as a name either.
    pub fn parse(host: &str) -> Result<Host, ResolveError> {
        if let Some(ip) = parse_ip_literal(host) {
            if !spelled_as_literal(host) {
                return Err(ResolveError::InvalidName);
            }
            return Ok(Host::Ip(ip));
        }
        let (name, rooted) = match host.strip_suffix('.') {
            Some(name) => (name, true),
            None => (host, false),
        };
        if name.is_empty() || !name.is_ascii() || name.contains('%') || name.ends_with('.') {
            return Err(ResolveError::InvalidName);
        }
        Ok(Host::Name(Name {
            name: name.cow_to_ascii_lowercase().into_owned(),
            rooted,
        }))
    }
}

/// Parse a host as an IP literal, accepting the alternate IPv4 encodings that
/// `inet_aton(3)` and browsers accept (a single decimal/octal/hex number, or
/// fewer than four dotted parts) - the encodings SSRF filters classically miss.
pub fn parse_ip_literal(host: &str) -> Option<IpAddr> {
    let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    // Strip an IPv6 zone id (`fe80::1%eth0`, or percent-encoded `%25eth0`) so a
    // scoped link-local literal is classified numerically.
    let host = host.split('%').next().unwrap_or(host);
    let host = host.trim_end_matches('.');
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some(ip);
    }
    parse_ipv4_inet_aton(host).map(IpAddr::V4)
}

/// Whether `host`, which [`parse_ip_literal`] reads as an address, is spelled as one: brackets
/// and a zone id only around and after an IPv6 address, which takes no trailing dot; at most
/// one trailing dot after an IPv4 one, and no sign, which Rust's integer parsing takes and
/// `inet_aton(3)` and the URL standard do not.
fn spelled_as_literal(host: &str) -> bool {
    let is_v6 = |addr: &str| addr.parse::<std::net::Ipv6Addr>().is_ok();
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return is_v6(inner.split_once('%').map_or(inner, |(addr, _zone)| addr));
    }
    if let Some((addr, _zone)) = host.split_once('%') {
        return is_v6(addr);
    }
    if host.contains(':') {
        return is_v6(host);
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    !host.ends_with('.') && !host.contains('+')
}

fn parse_ipv4_inet_aton(host: &str) -> Option<Ipv4Addr> {
    let parts: Vec<u32> = host.split('.').map(parse_c_integer).collect::<Option<_>>()?;
    // 1-4 parts; the final part fills all remaining low-order bytes.
    let value: u32 = match parts.as_slice() {
        [a] => *a,
        [a, b] if *a <= 0xff && *b <= 0x00ff_ffff => (a << 24) | b,
        [a, b, c] if *a <= 0xff && *b <= 0xff && *c <= 0xffff => (a << 24) | (b << 16) | c,
        [a, b, c, d] if [a, b, c, d].iter().all(|&&x| x <= 0xff) => (a << 24) | (b << 16) | (c << 8) | d,
        _ => return None,
    };
    Some(Ipv4Addr::from(value))
}

/// A C-style integer: `0x`/`0X` hex, a leading `0` octal, otherwise decimal.
fn parse_c_integer(s: &str) -> Option<u32> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else if s.len() > 1 && s.starts_with('0') {
        u32::from_str_radix(&s[1..], 8).ok()
    } else {
        s.parse::<u32>().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(host: &str) -> String {
        match Host::parse(host) {
            Ok(Host::Name(name)) => name.as_str().to_string(),
            other => panic!("{host}: {other:?}"),
        }
    }

    #[test]
    fn a_name_is_lowercased_and_loses_one_trailing_dot() {
        assert_eq!(name("Example.COM"), "example.com");
        assert_eq!(name("example.com."), "example.com");
        assert_eq!(name("xn--bcher-kva.test"), "xn--bcher-kva.test");
    }

    /// The dot does not make another name, but it is not forgotten.
    #[test]
    fn a_rooted_name_is_the_same_name_and_says_so() {
        let parsed = |host: &str| match Host::parse(host) {
            Ok(Host::Name(name)) => name,
            other => panic!("{host}: {other:?}"),
        };
        let (rooted, plain) = (parsed("A.Test."), parsed("a.test"));
        assert!(rooted.is_rooted());
        assert!(!plain.is_rooted());
        assert_eq!(rooted, plain);
        use std::hash::BuildHasher;
        let state = std::hash::RandomState::new();
        assert_eq!(state.hash_one(&rooted), state.hash_one(&plain));
    }

    #[test]
    fn a_name_that_is_not_ascii_holds_a_percent_or_keeps_a_dot_is_invalid() {
        for host in [
            "",
            ".",
            "..",
            "example.com..",
            "localhost..",
            "b\u{fc}cher.test",
            "\u{410}.test",
            "a%2eb.test",
            "%",
        ] {
            assert_eq!(Host::parse(host), Err(ResolveError::InvalidName), "{host:?}");
        }
    }

    #[test]
    fn a_literal_in_any_spelling_is_an_address() {
        let v4 = |s: &str| IpAddr::V4(s.parse().unwrap());
        for (host, ip) in [
            ("127.0.0.1", v4("127.0.0.1")),
            ("2130706433", v4("127.0.0.1")),
            ("0x7f000001", v4("127.0.0.1")),
            ("0X7F000001", v4("127.0.0.1")),
            ("017700000001", v4("127.0.0.1")),
            ("127.1", v4("127.0.0.1")),
            ("10.1.2", v4("10.1.0.2")),
            ("127.0.0.1.", v4("127.0.0.1")),
            ("::1", "::1".parse().unwrap()),
            ("[::1]", "::1".parse().unwrap()),
            ("[fe80::1%25eth0]", "fe80::1".parse().unwrap()),
        ] {
            assert_eq!(Host::parse(host), Ok(Host::Ip(ip)), "{host}");
        }
    }

    /// Spellings only a lenient parser reads as an address are no host at all: the URL
    /// standard makes them names, which getaddrinfo then does not find.
    #[test]
    fn a_literal_spelled_loosely_is_invalid() {
        for host in [
            "+2130706433",
            "0x+7f000001",
            "1.2.3.+4",
            "127.0.0.1..",
            "127.0.0.1%.x",
            "[127.0.0.1%25x]",
            "[127.0.0.1]",
            "[2130706433]",
            "[127.1.]",
            "::1.",
            "[::1.]",
        ] {
            assert!(parse_ip_literal(host).is_some(), "{host}");
            assert_eq!(Host::parse(host), Err(ResolveError::InvalidName), "{host:?}");
        }
    }

    #[test]
    fn alternate_ipv4_encodings_parse_to_loopback() {
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        for h in [
            "2130706433",
            "0x7f000001",
            "017700000001",
            "127.1",
            "[::ffff:127.0.0.1]",
        ] {
            let parsed = parse_ip_literal(h).map(|ip| match ip {
                IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
                v4 => v4,
            });
            assert_eq!(parsed, Some(loopback), "{h}");
        }
        assert_eq!(parse_ip_literal("example.com"), None);
        // Out of range parts are not an address.
        assert_eq!(parse_ip_literal("256.1.1.1"), None);
        assert_eq!(parse_ip_literal("1.256.65536"), None);
        assert_eq!(parse_ip_literal("0x100000000"), None);
    }

    /// Deterministic stand-in for a fuzz target: the literal parser must classify
    /// or reject any string without panicking - a parser panic in the one
    /// process allowed to open sockets is itself a bug.
    #[test]
    fn literal_parsing_never_panics_on_arbitrary_hosts() {
        let alpha = b"[]%:.0123456789abcdefABCDEFxX-";
        let mut s = 0xdead_beef_cafe_babeu64;
        for _ in 0..50_000 {
            let len = (xorshift(&mut s) % 40) as usize;
            let host: String = (0..len)
                .map(|_| alpha[(xorshift(&mut s) as usize) % alpha.len()] as char)
                .collect();
            let _ = parse_ip_literal(&host);
            let _ = Host::parse(&host);
        }
    }

    fn xorshift(s: &mut u64) -> u64 {
        let mut x = *s;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *s = x;
        x
    }
}
