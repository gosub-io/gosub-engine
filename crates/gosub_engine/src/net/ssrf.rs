//! Private-network protection: which destinations a page may make the engine
//! connect to.
//!
//! A page from the public internet must not be able to use the browser as a
//! foothold into the network it runs on - `http://169.254.169.254/` (cloud
//! metadata), `http://10.0.0.5/admin`, `http://localhost:9200/` - through an
//! `<img>`, a stylesheet or a script tag. That is the classic SSRF shape, made
//! worse by process isolation: the network process is the one component allowed
//! to open sockets, so it is exactly where a compromised renderer would aim.
//!
//! The policy is the one browsers converge on (Local Network Access, formerly
//! Private Network Access), with its three address spaces: **public**,
//! **local** (the private ranges, link-local, CGNAT, ...) and **loopback**. A
//! *subresource* may only reach its document's space or a more public one: a
//! public document reaches neither the local network nor loopback, a document
//! from the local network may load its neighbours but not the machine's own
//! services. Navigations are never restricted - the user typing `localhost` is
//! not an attack.
//!
//! ## Deciding and connecting are one step
//!
//! "Is this URL allowed?" cannot be made safe for hostnames on its own: the
//! caller still connects, connecting resolves the name again, and the attacker
//! controls the second answer (DNS rebinding). So the decision is not a
//! pre-check but a property of the *connection*: every fetcher resolves
//! through [`ReachPolicy`], which classifies every answer and refuses the
//! name if any is beyond its reach, and gosub-sonar looks names up per connection and
//! per redirect hop through that resolver alone. There is no second lookup to
//! poison. [`url_verdict`] also classifies IP literals per hop through the
//! fetcher's URL policy.
//!
//! The one name not judged is the http(s) proxy's own, which gosub-sonar looks up through
//! the same resolver: the proxy is the user's, and typically on this machine or the local
//! network. So a page may not ask for that name itself ([`ProxyNames`]).
//!
//! `ReachPolicy` is the only way to the engine's resolver (`gosub_dns`): it holds
//! the resolver and looks nothing up itself, so every answer passes it, whichever
//! layer of the resolver gave it. The resolver does not implement gosub-sonar's
//! `DnsResolver`, so it cannot be handed to a fetcher without the policy. The fetchers' contexts
//! hold it as well, to ask [`gosub_dns::blocks`], which looks nothing up.
//!
//! The other half is which space a document is in, and there the same rule
//! holds: a document is judged by the address its response actually came from
//! ([`space_of_response`], from the connection's peer as gosub-sonar reports it),
//! never by resolving its host again. A second lookup is one a rebinding DNS
//! server answers differently: public for the connection that served the page,
//! private for the question "where does this page live?".
//!
//! Where the spec leaves link-local (`169.254.0.0/16`, cloud metadata) is the
//! local space, so a document from the local network can reach it.
//!
//! The classification is deliberately wide: every range a renderer must never
//! reach, plus the alternate IPv4 spellings (`2130706433`, `0x7f000001`,
//! `127.1`) and IPv6 embeddings (NAT64, 6to4, IPv4-mapped) that naive filters
//! miss.

// The literal parser is the one every lookup goes through (`gosub_dns::Host::parse`), so a
// spelling this module classifies is one the resolver answers as the same address, or, when
// only its leniency reads it, refuses.
pub use gosub_dns::parse_ip_literal;
use gosub_sonar::{DnsError, DnsResolver, Resolving};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use url::Url;

/// Classify an IP against the ranges that must never be reachable from a
/// public page: the address space it is in and the category name, or `None`
/// if the address is public.
pub fn classify_ip(ip: IpAddr) -> Option<(AddressSpace, &'static str)> {
    use AddressSpace::{Local, Loopback};
    match ip {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => {
            // An IPv4-mapped address (::ffff:a.b.c.d) reaches an IPv4 host.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return blocked_v4(v4);
            }
            let seg = v6.segments();
            if v6.is_loopback() {
                Some((Loopback, "IPv6 loopback (::1)"))
            } else if v6.is_unspecified() {
                Some((Loopback, "IPv6 unspecified (::)"))
            } else if seg[0] & 0xfe00 == 0xfc00 {
                Some((Local, "IPv6 unique-local (fc00::/7)"))
            } else if seg[0] & 0xffc0 == 0xfe80 {
                Some((Local, "IPv6 link-local (fe80::/10)"))
            } else if v6.is_multicast() {
                Some((Local, "IPv6 multicast"))
            } else if seg[0] == 0x64 && seg[1] == 0xff9b && seg[2..6] == [0, 0, 0, 0] {
                // NAT64 (64:ff9b::/96): what gets reached is the embedded IPv4.
                blocked_v4(embedded_v4(seg))
            } else if seg[..6] == [0, 0, 0, 0, 0, 0] {
                // Deprecated IPv4-compatible (::a.b.c.d): same reach as the
                // embedded IPv4 on stacks that still honor it.
                blocked_v4(embedded_v4(seg))
            } else if seg[0] == 0x2002 {
                // 6to4 (2002:AABB:CCDD::): the IPv4 sits in the next 32 bits.
                let v4 = Ipv4Addr::new((seg[1] >> 8) as u8, seg[1] as u8, (seg[2] >> 8) as u8, seg[2] as u8);
                blocked_v4(v4)
            } else {
                None
            }
        }
    }
}

/// The IPv4 address in the low 32 bits of an IPv6 address (NAT64 and
/// IPv4-compatible embeddings).
fn embedded_v4(seg: [u16; 8]) -> Ipv4Addr {
    Ipv4Addr::new((seg[6] >> 8) as u8, seg[6] as u8, (seg[7] >> 8) as u8, seg[7] as u8)
}

fn blocked_v4(v4: Ipv4Addr) -> Option<(AddressSpace, &'static str)> {
    use AddressSpace::{Local, Loopback};
    let o = v4.octets();
    if v4.is_loopback() {
        Some((Loopback, "loopback (127.0.0.0/8)"))
    } else if v4.is_private() {
        Some((Local, "private (10/8, 172.16/12, 192.168/16)"))
    } else if v4.is_link_local() {
        Some((Local, "link-local 169.254.0.0/16 (cloud metadata)"))
    } else if v4.is_unspecified() || o[0] == 0 {
        // Connecting to 0.0.0.0 reaches this host's own services.
        Some((Loopback, "\"this host\" (0.0.0.0/8)"))
    } else if v4.is_broadcast() {
        Some((Local, "broadcast (255.255.255.255)"))
    } else if o[0] == 100 && o[1] & 0xc0 == 64 {
        Some((Local, "shared/CGNAT (100.64.0.0/10)"))
    } else if v4.is_multicast() {
        Some((Local, "IPv4 multicast (224.0.0.0/4)"))
    } else if o[0] >= 240 {
        Some((Local, "reserved class E (240.0.0.0/4)"))
    } else if o[0] == 192 && o[1] == 0 && o[2] == 0 {
        Some((Local, "IETF protocol assignments (192.0.0.0/24)"))
    } else if o[0] == 192 && o[1] == 88 && o[2] == 99 {
        Some((Local, "6to4 relay anycast (192.88.99.0/24)"))
    } else if o[0] == 198 && o[1] & 0xfe == 18 {
        Some((Local, "benchmarking (198.18.0.0/15)"))
    } else if (o[0] == 192 && o[1] == 0 && o[2] == 2)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
    {
        Some((
            Local,
            "documentation TEST-NET (192.0.2/24, 198.51.100/24, 203.0.113/24)",
        ))
    } else {
        None
    }
    // Deliberately NOT blocked: subnet-directed broadcast (x.y.z.255) - which
    // addresses are broadcasts depends on the local netmask, and refusing
    // every .255 would break legitimate public hosts.
}

/// Why a URL with an IP-literal host may not be fetched for a document in
/// `reach`, or `None` when it is a hostname (the resolver's business) or a
/// literal `reach` may reach. This is the per-hop URL policy; it also refuses
/// non-HTTP schemes, which a subresource fetch never has business with.
pub fn literal_verdict(url: &Url, reach: AddressSpace) -> Option<String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Some(format!("scheme {}:// is not allowed for a subresource", url.scheme()));
    }
    let host = url.host_str()?;
    let ip = parse_ip_literal(host)?;
    beyond(ip, reach).map(|category| format!("host {host} is {category} (private network policy)"))
}

/// [`literal_verdict`], and [`name_verdict`] for a name: with a proxy in between, no resolver
/// of ours judges it. For the same reason a name the user blocked is refused here, whatever the
/// reach. Beyond that `Loopback` refuses nothing.
pub(crate) fn url_verdict(
    url: &Url,
    reach: AddressSpace,
    proxies: &ProxyNames,
    dns: &dyn gosub_dns::Resolver,
) -> Option<String> {
    if let Some(host) = url.host_str().filter(|host| gosub_dns::blocks(dns, host)) {
        return Some(format!("host {host} is blocked in dns.local.table"));
    }
    if reach == AddressSpace::Loopback {
        return None;
    }
    literal_verdict(url, reach).or_else(|| {
        let host = url.host_str()?;
        let why = name_verdict(host, reach, |name| proxies.0.contains(name))?;
        Some(format!("host {host} is {why} (private network policy)"))
    })
}

/// Why a name may not be asked for by a document in `reach`, as far as the name itself tells:
/// a proxy would take `localhost` and its own name (`is_proxy`) for the machine it is on. Nor may
/// a host that is no valid name, which compares unequal to both and does not resolve here either.
/// `None` for an address.
pub(crate) fn name_verdict(
    host: &str,
    reach: AddressSpace,
    is_proxy: impl Fn(&gosub_dns::Name) -> bool,
) -> Option<&'static str> {
    if reach.may_reach(AddressSpace::Loopback) || parse_ip_literal(host).is_some() {
        return None;
    }
    match gosub_dns::Host::parse(host) {
        Ok(gosub_dns::Host::Name(name)) if name.is_localhost() => Some("loopback"),
        Ok(gosub_dns::Host::Name(name)) if is_proxy(&name) => Some("the proxy's own name"),
        Ok(_) => None,
        Err(_) => Some("not a valid name"),
    }
}

/// The names of the http(s) proxies in use. A proxy given as an address is not looked up
/// (`ProxyVars::for_http` writes it out).
///
/// gosub-sonar does not say whether a lookup is the proxy's or a page's, so
/// [`ReachPolicy::resolve`] goes by the name, and [`url_verdict`] refuses a page that name:
/// the page could otherwise reach the proxy's machine where the proxy is not used for it.
#[derive(Debug, Clone, Default)]
pub struct ProxyNames(Arc<[gosub_dns::Name]>);

impl ProxyNames {
    pub fn of(config: &gosub_sonar::ProxyConfig) -> Self {
        let gosub_sonar::ProxyConfig::Rules(rules) = config else {
            return Self::default();
        };
        rules
            .iter()
            .filter_map(|rule| name(Url::parse(&rule.url).ok()?.host_str()?))
            .collect::<Vec<_>>()
            .into()
    }

    /// Whether gosub-sonar asks for `host` to reach a proxy. For `localhost` and the names under
    /// it, it asks for the two loopback addresses.
    fn looked_up_as(&self, host: &str) -> bool {
        name(host).is_some_and(|name| self.0.contains(&name))
            || (matches!(host, "127.0.0.1" | "::1") && self.on_localhost())
    }

    fn on_localhost(&self) -> bool {
        self.0.iter().any(gosub_dns::Name::is_localhost)
    }
}

impl From<Vec<gosub_dns::Name>> for ProxyNames {
    fn from(names: Vec<gosub_dns::Name>) -> Self {
        ProxyNames(names.into())
    }
}

/// `host` as a name, `None` for an address.
fn name(host: &str) -> Option<gosub_dns::Name> {
    match gosub_dns::Host::parse(host) {
        Ok(gosub_dns::Host::Name(name)) => Some(name),
        _ => None,
    }
}

/// The category of `ip` when a document in `reach` may not reach it.
fn beyond(ip: IpAddr, reach: AddressSpace) -> Option<&'static str> {
    classify_ip(ip)
        .filter(|(space, _)| !reach.may_reach(*space))
        .map(|(_, category)| category)
}

/// The engine's resolver, judged for a document in `reach`: any name with an
/// answer beyond `reach` is refused - the whole name, not just the offending
/// address: which answer is connected to is not this code's choice, so a name
/// answering `[1.2.3.4, 127.0.0.1]` is one round-robin away from loopback.
/// `Loopback`, which serves navigations, refuses nothing.
///
/// No retry and no fallback here: a refusal is final, and a fallback belongs
/// inside the resolver.
///
/// The resolver is private: whoever holds a policy can only ask it through the
/// policy.
#[derive(Clone)]
pub struct ReachPolicy {
    inner: Arc<dyn gosub_dns::Resolver>,
    reach: AddressSpace,
    /// The proxies gosub-sonar looks up through this policy.
    proxies: ProxyNames,
}

impl std::fmt::Debug for ReachPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReachPolicy")
            .field("reach", &self.reach)
            .finish_non_exhaustive()
    }
}

/// Why [`ReachPolicy`] gives no addresses for a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The host resolves to `ip`, which is beyond the reach.
    Beyond { ip: IpAddr, category: &'static str },
    /// The host did not resolve.
    Unresolved(gosub_dns::ResolveError),
}

impl ReachPolicy {
    pub fn new(inner: Arc<dyn gosub_dns::Resolver>, reach: AddressSpace) -> Self {
        Self {
            inner,
            reach,
            proxies: ProxyNames::default(),
        }
    }

    /// The policy for a fetcher that goes through `proxies`, whose own names it does not judge.
    pub fn with_proxies(self, proxies: ProxyNames) -> Self {
        Self { proxies, ..self }
    }

    /// The most private address space this policy lets a connection reach.
    pub fn reach(&self) -> AddressSpace {
        self.reach
    }

    /// Whether the user blocked `host`: told without a lookup.
    pub fn blocks(&self, host: &str) -> bool {
        gosub_dns::blocks(&*self.inner, host)
    }

    /// What `host` resolves to, when every address is within the reach.
    pub async fn lookup(&self, host: &str) -> Result<gosub_dns::Answer, Refused> {
        let answer = gosub_dns::lookup(&*self.inner, host, gosub_dns::Purpose::Page)
            .await
            .map_err(Refused::Unresolved)?;
        for addr in &answer.addrs {
            if let Some(category) = beyond(addr.ip(), self.reach) {
                return Err(Refused::Beyond {
                    ip: addr.ip(),
                    category,
                });
            }
        }
        Ok(answer)
    }

    /// Where the proxy at `host` is. Never refused, whatever the reach: the proxy is the
    /// user's own, and typically loopback (a local Tor on 127.0.0.1:9050). The lookup is
    /// marked as the proxy's, so a resolver that goes through the proxy connects directly
    /// for it.
    pub async fn lookup_proxy(&self, host: &str) -> Result<gosub_dns::Answer, gosub_dns::ResolveError> {
        gosub_dns::lookup(&*self.inner, host, gosub_dns::Purpose::Proxy).await
    }
}

impl DnsResolver for ReachPolicy {
    fn resolve(&self, host: &str) -> Resolving {
        let host = host.to_string();
        let policy = self.clone();
        Box::pin(async move {
            if policy.proxies.looked_up_as(&host) {
                return match policy.lookup_proxy(&host).await {
                    Ok(answer) => Ok(answer.addrs),
                    Err(e) => Err(DnsError::from(format!("the proxy {host} did not resolve: {e}"))),
                };
            }
            match policy.lookup(&host).await {
                Ok(answer) => Ok(answer.addrs),
                Err(Refused::Beyond { ip, category }) => Err(DnsError::from(format!(
                    "host {host} resolves to {ip}, which is {category} (private network policy)"
                ))),
                Err(Refused::Unresolved(e)) => Err(DnsError::from(format!("host {host} did not resolve: {e}"))),
            }
        })
    }
}

/// Where a URL's host lives, as the private-network policy sees it: the
/// spec's IP address spaces, from the most public to the most private. A
/// document's space lifts the protection off what it loads, so anything less
/// than certainty earns it public.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum AddressSpace {
    Public,
    /// The private ranges, link-local, CGNAT, ... - every range in
    /// [`classify_ip`] that is not loopback.
    Local,
    /// This machine: `127.0.0.0/8`, `::1`, and `0.0.0.0`, which reaches it too.
    Loopback,
}

impl AddressSpace {
    /// Whether a document in this space may load from `destination`: its own
    /// space or a more public one.
    pub fn may_reach(self, destination: AddressSpace) -> bool {
        destination.rank() <= self.rank()
    }

    fn rank(self) -> u8 {
        match self {
            AddressSpace::Public => 0,
            AddressSpace::Local => 1,
            AddressSpace::Loopback => 2,
        }
    }
}

/// The address space of a response served for `final_url`, from `peer`, the
/// address its connection reached (see `FetchResultMeta::peer_addr`). Without
/// one - a proxied or synthetic response - only an IP-literal host can be
/// placed; a name is public.
pub fn space_of_response(final_url: &Url, peer: Option<SocketAddr>) -> AddressSpace {
    if let Some(peer) = peer {
        return space_of(std::iter::once(peer.ip()));
    }
    match final_url.host_str().and_then(parse_ip_literal) {
        Some(ip) => space_of(std::iter::once(ip)),
        None => AddressSpace::Public,
    }
}

/// The most public space among `addrs`; public when there are none.
fn space_of(addrs: impl Iterator<Item = IpAddr>) -> AddressSpace {
    addrs
        .map(|ip| classify_ip(ip).map_or(AddressSpace::Public, |(space, _)| space))
        .min_by_key(|space| space.rank())
        .unwrap_or(AddressSpace::Public)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::fake_dns::FakeDns;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn blocks_internal_ranges_and_encoding_bypasses() {
        for u in [
            // Standard internal ranges (incl. 172.16/12).
            "http://127.0.0.1/",
            "http://10.0.0.5/",
            "http://172.16.0.1/",
            "http://172.31.255.9/",
            "http://192.168.1.1/",
            "http://169.254.169.254/",
            "http://0.0.0.0/",
            "http://100.64.0.1/",
            "http://255.255.255.255/",
            // Alternate IPv4 encodings for 127.0.0.1 (the URL parser normalizes
            // these to dotted quads; the literal parser handles them raw too).
            "http://2130706433/",
            "http://0x7f000001/",
            "http://017700000001/",
            "http://127.1/",
            // IPv6 internal, IPv4-mapped, scoped.
            "http://[::1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://[fc00::1]/",
            "http://[fe80::1]/",
            // Multicast, class E, and the special-purpose IPv4 registry blocks.
            "http://224.0.0.1/",
            "http://239.255.255.250/",
            "http://240.0.0.1/",
            "http://192.0.0.5/",
            "http://192.88.99.1/",
            "http://198.18.0.1/",
            "http://198.19.255.1/",
            "http://192.0.2.1/",
            "http://198.51.100.7/",
            "http://203.0.113.9/",
            // IPv6 embeddings that reach internal IPv4: NAT64, IPv4-compatible, 6to4.
            "http://[64:ff9b::7f00:1]/",
            "http://[64:ff9b::a00:1]/",
            "http://[::127.0.0.1]/",
            "http://[2002:c0a8:0101::]/",
            "http://[2002:7f00:0001::]/",
            // Parser confusion: userinfo and trailing dot.
            "http://real.com@127.0.0.1/",
            "http://127.0.0.1.:80/",
            // Non-HTTP schemes are refused outright, whatever the host.
            "ftp://127.0.0.1/",
        ] {
            let verdict = literal_verdict(&url(u), AddressSpace::Public);
            assert!(verdict.is_some(), "should block {u}");
        }
    }

    #[test]
    fn allows_public_addresses_and_hostnames() {
        for u in [
            "http://93.184.216.34/",
            "http://example.com/",
            "http://8.8.8.8/",
            "http://172.32.0.1/",    // just outside 172.16/12
            "http://100.128.0.1/",   // just outside 100.64/10
            "http://223.255.255.1/", // just below multicast
            "http://198.20.0.1/",    // just outside benchmarking 198.18/15
            "http://[2606:2800:220:1::1]/",
            "http://[64:ff9b::808:808]/",  // NAT64 embedding a public v4 (8.8.8.8)
            "http://[2002:5db8:d822::1]/", // 6to4 embedding a public v4
        ] {
            assert_eq!(literal_verdict(&url(u), AddressSpace::Public), None, "should allow {u}");
        }
    }

    /// A link-local literal with a zone id is classified by its address. The spellings
    /// `parse_ip_literal` reads are tested in gosub_dns.
    #[test]
    fn a_scoped_link_local_literal_is_local() {
        assert_eq!(
            parse_ip_literal("[fe80::1%25eth0]")
                .and_then(classify_ip)
                .map(|(space, _)| space),
            Some(AddressSpace::Local)
        );
    }

    /// A mixed answer places a document in its most public space: anything
    /// else would lift protection off its subresources on the strength of one
    /// private record.
    #[test]
    fn the_most_public_answer_places_a_document() {
        use AddressSpace::{Local, Loopback, Public};
        assert_eq!(space_of([ip("127.0.0.1"), ip("::1")].into_iter()), Loopback);
        assert_eq!(space_of([ip("127.0.0.1"), ip("10.0.0.1")].into_iter()), Local);
        assert_eq!(space_of([ip("10.0.0.1"), ip("93.184.216.34")].into_iter()), Public);
        assert_eq!(space_of([ip("93.184.216.34"), ip("192.168.1.1")].into_iter()), Public);
        assert_eq!(space_of(std::iter::empty()), Public);
    }

    /// Loopback is its own space, in every spelling that reaches it; the rest
    /// of the non-public ranges are local.
    #[test]
    fn loopback_is_set_apart_from_the_local_network() {
        let space = |h: &str| parse_ip_literal(h).and_then(classify_ip).map(|(space, _)| space);
        for h in [
            "127.0.0.1",
            "127.255.0.9",
            "0.0.0.0",
            "2130706433",
            "[::1]",
            "[::]",
            "[::ffff:127.0.0.1]",
            "[64:ff9b::7f00:1]",
            "[::127.0.0.1]",
            "[2002:7f00:0001::]",
        ] {
            assert_eq!(space(h), Some(AddressSpace::Loopback), "{h}");
        }
        for h in [
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "[fc00::1]",
            "[fe80::1]",
            "[::ffff:192.168.1.1]",
            "[2002:c0a8:0101::]",
        ] {
            assert_eq!(space(h), Some(AddressSpace::Local), "{h}");
        }
        assert_eq!(space("93.184.216.34"), None);
    }

    /// A document reaches its own space and the more public ones, never a more
    /// private one: a page from the local network loads its neighbours but not
    /// this machine's services.
    #[test]
    fn a_document_reaches_its_own_space_and_more_public_ones() {
        use AddressSpace::{Local, Loopback, Public};
        let refused = |u: &str, reach| literal_verdict(&url(u), reach).is_some();
        for u in [
            "http://127.0.0.1:9200/",
            "http://0.0.0.0/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
        ] {
            assert!(refused(u, Public), "{u} from a public document");
            assert!(refused(u, Local), "{u} from a local document");
            assert!(!refused(u, Loopback), "{u} from a loopback document");
        }
        for u in [
            "http://10.0.0.5/",
            "http://192.168.1.1/",
            "http://169.254.169.254/",
            "http://[fc00::1]/",
        ] {
            assert!(refused(u, Public), "{u} from a public document");
            assert!(!refused(u, Local), "{u} from a local document");
        }
        assert!(!refused("http://93.184.216.34/", Local));
        assert!(refused("ftp://10.0.0.5/", Local), "a subresource fetch is http(s) only");
        assert!(Loopback.may_reach(Public) && Local.may_reach(Public) && !Public.may_reach(Local));
    }

    /// A response is placed by the address it came from, whatever its host
    /// would resolve to now; without one, only a literal host is placed.
    #[test]
    fn a_response_is_placed_by_its_peer() {
        let peer = |s: &str| Some(SocketAddr::new(ip(s), 80));
        let named = url("http://rebind.example/");
        assert_eq!(space_of_response(&named, peer("127.0.0.1")), AddressSpace::Loopback);
        assert_eq!(space_of_response(&named, peer("::ffff:10.0.0.1")), AddressSpace::Local);
        assert_eq!(space_of_response(&named, peer("93.184.216.34")), AddressSpace::Public);
        // No peer (proxied, synthetic): a name is public, a literal is what it says.
        assert_eq!(space_of_response(&named, None), AddressSpace::Public);
        assert_eq!(space_of_response(&url("http://localhost/"), None), AddressSpace::Public);
        assert_eq!(space_of_response(&url("http://10.1.2.3/"), None), AddressSpace::Local);
        assert_eq!(
            space_of_response(&url("http://[::1]:8080/"), None),
            AddressSpace::Loopback
        );
        assert_eq!(
            space_of_response(&url("http://93.184.216.34/"), None),
            AddressSpace::Public
        );
        assert_eq!(
            space_of_response(&url("file:///tmp/a.html"), None),
            AddressSpace::Public
        );
    }

    fn policy(inner: &Arc<FakeDns>, reach: AddressSpace) -> ReachPolicy {
        ReachPolicy::new(inner.clone(), reach)
    }

    #[tokio::test]
    async fn loopback_names_are_strictly_refused() {
        let inner: Arc<dyn gosub_dns::Resolver> = Arc::new(gosub_dns::System);
        for reach in [AddressSpace::Public, AddressSpace::Local] {
            let err = ReachPolicy::new(inner.clone(), reach)
                .resolve("localhost")
                .await
                .expect_err("loopback must be refused");
            assert!(err.to_string().contains("private network policy"), "{err}");
        }
        let served = ReachPolicy::new(inner, AddressSpace::Loopback)
            .resolve("localhost")
            .await;
        assert!(served.is_ok(), "a loopback document reaches loopback: {served:?}");
    }

    fn proxies(url: &str) -> ProxyNames {
        ProxyNames::of(&gosub_sonar::ProxyConfig::single(url))
    }

    /// A proxy on this machine or the local network is found by its name from every reach,
    /// and only that name is let through.
    #[tokio::test]
    async fn the_proxy_s_own_name_is_not_judged() {
        use gosub_dns::Purpose;
        for address in ["127.0.0.1", "10.0.0.5"] {
            for reach in [AddressSpace::Public, AddressSpace::Local] {
                let inner = FakeDns::ips(&[address], gosub_dns::Source::System);
                let policy = policy(&inner, reach).with_proxies(proxies("http://u:p@Proxy.Test:3128"));
                let addrs = policy.resolve("proxy.test").await.unwrap();
                assert_eq!(addrs, [SocketAddr::new(ip(address), 0)]);
                assert_eq!(inner.asked_for(), [("proxy.test".to_string(), Purpose::Proxy)]);
                if !reach.may_reach(space_of(std::iter::once(ip(address)))) {
                    for page in ["page.test", "a.proxy.test"] {
                        let err = policy.resolve(page).await.unwrap_err();
                        assert!(err.to_string().contains("private network policy"), "{page}: {err}");
                    }
                }
            }
        }
    }

    /// gosub-sonar answers `localhost` itself and asks about the loopback addresses.
    #[tokio::test]
    async fn a_proxy_on_localhost_is_found() {
        let inner = FakeDns::loopback(gosub_dns::Source::System);
        for (proxy, found) in [("socks5h://localhost:9050", true), ("socks5h://127.0.0.1:9050", false)] {
            let policy = policy(&inner, AddressSpace::Public).with_proxies(proxies(proxy));
            for address in ["127.0.0.1", "::1"] {
                assert_eq!(policy.resolve(address).await.is_ok(), found, "{proxy} {address}");
            }
            assert!(policy.resolve("10.0.0.5").await.is_err());
        }
    }

    /// What the policy lets through for the proxy, a page may not ask for by that name.
    #[test]
    fn a_page_may_not_ask_for_the_proxy_s_name() {
        let refused = |u: &str, proxy: &str| {
            url_verdict(&url(u), AddressSpace::Public, &proxies(proxy), &gosub_dns::System).is_some()
        };
        for u in ["http://proxy.test/", "https://PROXY.test.:8443/x"] {
            assert!(refused(u, "http://proxy.test:3128"), "{u}");
        }
        for u in ["http://page.test/", "http://a.proxy.test/"] {
            assert!(!refused(u, "http://proxy.test:3128"), "{u}");
        }
        assert!(!refused("http://page.test/", "socks5h://localhost:9050"));
    }

    /// Blocks `ads.test`, and answers nothing: the verdict makes no lookup.
    struct Blocks;

    impl gosub_dns::Resolver for Blocks {
        fn resolve(&self, name: &gosub_dns::Name, _: gosub_dns::Purpose) -> gosub_dns::Resolving {
            panic!("{} was looked up", name.as_str())
        }

        fn blocks(&self, name: &gosub_dns::Name) -> bool {
            name.as_str() == "ads.test"
        }

        fn flush(&self) {}
    }

    /// A name the user blocked is refused to pages and to the user's own navigations, as its
    /// lookup would be without a proxy.
    #[test]
    fn a_blocked_name_is_refused_whatever_the_reach() {
        for reach in [AddressSpace::Public, AddressSpace::Local, AddressSpace::Loopback] {
            let refused = |u: &str| url_verdict(&url(u), reach, &proxies("http://proxy.test:3128"), &Blocks);
            for u in ["http://ads.test/", "https://ADS.test.:8443/x"] {
                let why = refused(u).unwrap_or_default();
                assert!(why.contains("dns.local.table"), "{u} {reach:?}: {why}");
            }
            assert_eq!(refused("http://page.test/"), None, "{reach:?}");
        }
    }

    /// Wherever the proxy is, `localhost` would be its own machine. A second trailing dot makes
    /// no valid name, but some resolvers read past it.
    #[test]
    fn a_page_may_not_ask_a_proxy_for_localhost() {
        for u in [
            "http://localhost:9200/",
            "http://LocalHost./",
            "http://a.localhost/",
            "http://localhost../",
            "http://proxy.test../",
        ] {
            for proxy in [
                "http://proxy.test:3128",
                "http://192.0.2.1:3128",
                "socks5h://localhost:9050",
            ] {
                for reach in [AddressSpace::Public, AddressSpace::Local] {
                    assert!(
                        url_verdict(&url(u), reach, &proxies(proxy), &gosub_dns::System).is_some(),
                        "{u} {proxy} {reach:?}"
                    );
                }
                let own = url_verdict(&url(u), AddressSpace::Loopback, &proxies(proxy), &gosub_dns::System);
                assert_eq!(own, None, "{u} {proxy}");
            }
        }
    }

    /// The policy judges the answer, not where it came from: an override, the upstream and
    /// the fallback to the system resolver are refused alike.
    #[tokio::test]
    async fn every_source_is_judged_alike() {
        use gosub_dns::Source;
        for source in [Source::Override, Source::Doh, Source::Nameserver, Source::System] {
            let inner = FakeDns::loopback(source);
            for reach in [AddressSpace::Public, AddressSpace::Local] {
                let err = policy(&inner, reach).resolve("a.test").await.unwrap_err();
                assert!(err.to_string().contains("private network policy"), "{source:?}: {err}");
            }
            let addrs = policy(&inner, AddressSpace::Loopback).resolve("a.test").await.unwrap();
            assert_eq!(addrs, [SocketAddr::new(ip("127.0.0.1"), 0)], "{source:?}");
            assert_eq!(inner.asked().len(), 3, "{source:?}");
        }
    }

    /// The private-network check still applies after an override: a public page can't load a
    /// subresource from a name mapped to 127.0.0.1, but a navigation can.
    #[tokio::test]
    async fn an_overridden_name_is_judged_after_the_override() {
        let config = gosub_dns::DnsConfig::from_settings(|key| {
            match key {
                "dns.mode" => "system",
                "dns.local.enabled" => "true",
                "dns.local.table" => "a.test=127.0.0.1",
                _ => "",
            }
            .to_string()
        });
        let dns = gosub_dns::build(&config).cached;
        let refused = ReachPolicy::new(dns.clone(), AddressSpace::Public)
            .lookup("a.test")
            .await
            .unwrap_err();
        assert_eq!(
            refused,
            Refused::Beyond {
                ip: ip("127.0.0.1"),
                category: "loopback (127.0.0.0/8)"
            }
        );
        let answer = ReachPolicy::new(dns, AddressSpace::Loopback)
            .lookup("a.test")
            .await
            .unwrap();
        assert_eq!(answer.source, gosub_dns::Source::Override);
    }

    /// A cached answer is judged as a fresh one: a navigation's lookup puts 127.0.0.1 in the
    /// cache, and a public page's subresource to the same name is still refused.
    #[tokio::test]
    async fn a_cached_answer_is_judged_alike() {
        let upstream = FakeDns::loopback(gosub_dns::Source::Doh);
        let config = gosub_dns::DnsConfig::from_settings(|key| match key {
            "dns.mode" => "system".to_string(),
            "dns.cache.max_entries" => "1000".to_string(),
            _ => String::new(),
        });
        let dns = gosub_dns::build_over(&config, upstream.clone()).cached;
        let answer = ReachPolicy::new(dns.clone(), AddressSpace::Loopback)
            .lookup("a.test")
            .await
            .unwrap();
        assert!(!answer.cached);
        let refused = ReachPolicy::new(dns.clone(), AddressSpace::Public)
            .lookup("a.test")
            .await
            .unwrap_err();
        assert_eq!(
            refused,
            Refused::Beyond {
                ip: ip("127.0.0.1"),
                category: "loopback (127.0.0.0/8)"
            }
        );
        let again = ReachPolicy::new(dns, AddressSpace::Loopback)
            .lookup("a.test")
            .await
            .unwrap();
        assert!(again.cached);
        assert_eq!(upstream.asked(), ["a.test"]);
    }

    /// A name with one answer beyond the reach is refused whole: which answer is connected to
    /// is not the policy's choice.
    #[tokio::test]
    async fn a_mixed_answer_is_refused_whole() {
        let inner = FakeDns::ips(&["93.184.216.34", "127.0.0.1"], gosub_dns::Source::System);
        let refused = policy(&inner, AddressSpace::Public).lookup("a.test").await.unwrap_err();
        assert_eq!(
            refused,
            Refused::Beyond {
                ip: ip("127.0.0.1"),
                category: "loopback (127.0.0.0/8)"
            }
        );
        let answer = policy(&inner, AddressSpace::Loopback).lookup("a.test").await.unwrap();
        assert_eq!(answer.addrs.len(), 2);
    }

    /// gosub-sonar asks about IP literals and the `localhost` addresses as a policy question.
    /// They are answered without the resolver, in every spelling.
    #[tokio::test]
    async fn a_literal_is_judged_without_the_resolver() {
        let inner = FakeDns::ips(&["93.184.216.34"], gosub_dns::Source::System);
        for host in ["127.0.0.1", "::1", "2130706433", "127.1", "10.0.0.5"] {
            let err = policy(&inner, AddressSpace::Public).resolve(host).await.unwrap_err();
            assert!(err.to_string().contains("private network policy"), "{host}: {err}");
        }
        let addrs = policy(&inner, AddressSpace::Public)
            .resolve("93.184.216.34")
            .await
            .unwrap();
        assert_eq!(addrs, [SocketAddr::new(ip("93.184.216.34"), 0)]);
        assert!(inner.asked().is_empty(), "{:?}", inner.asked());
    }

    /// A refusal names the address and its range; a name that does not resolve says so.
    #[tokio::test]
    async fn a_refusal_says_why() {
        let inner = FakeDns::ips(&["10.0.0.5"], gosub_dns::Source::System);
        let refused = policy(&inner, AddressSpace::Public)
            .lookup("A.Test.")
            .await
            .unwrap_err();
        assert_eq!(
            refused,
            Refused::Beyond {
                ip: ip("10.0.0.5"),
                category: "private (10/8, 172.16/12, 192.168/16)"
            }
        );
        let err = policy(&inner, AddressSpace::Public)
            .resolve("b\u{fc}cher.test")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("did not resolve"), "{err}");
        assert_eq!(inner.asked(), ["a.test"]);
    }
}
