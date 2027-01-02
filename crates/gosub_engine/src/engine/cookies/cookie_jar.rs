//! A cookie jar holds all cookies belonging to a single zone.
//!
//! [`CookieJar`] is the trait; [`DefaultCookieJar`] is the reference implementation,
//! which stores cookies in memory only and parses a subset of RFC 6265 `Set-Cookie`
//! semantics.
//!
//! ## Limitations
//! - `Expires`, `Max-Age`, `Path`, `Domain`, `Secure`, `HttpOnly`, and `SameSite`
//!   are parsed and enforced; expired cookies are filtered on read and removed via
//!   [`CookieJar::purge_expired`], and no cookie lives past 400 days. A
//!   `Set-Cookie` line over 4096 bytes is ignored, and an origin keeps at most
//!   180 cookies: expired ones make room first, then the oldest. Priorities are
//!   not implemented.
//! - Cookies are bucketed by the origin that set them (`url.origin().ascii_serialization()`).
//!   The bucket only says where a cookie came from: a cookie is unique by name, domain,
//!   host-only and path over the whole jar, and a host-only one is sent to its host on any
//!   scheme and port.
//! - This module is not internally synchronized. Use it via a
//!   `CookieJarHandle = Arc<RwLock<dyn CookieJar + Send + Sync>>`.
//!
//! See also: RFC 6265bis (HTTP State Management Mechanism).
//!
use crate::engine::cookies::Cookie;
use cow_utils::CowUtils;
use http::HeaderMap;
use psl::Psl as _;
use serde::{Deserialize, Serialize};
use std::any::Any;
use std::collections::HashMap;
use time::{Date, Month, OffsetDateTime};
use url::Url;

/// Returns `true` if `request_host` may set a cookie scoped to `domain`.
///
/// Enforces two RFC 6265 rules:
/// 1. `domain` must be a registrable-domain suffix of `request_host` (§5.3 step 6).
/// 2. `domain` must not itself be a known public suffix / eTLD such as `"com"` or
///    `"co.uk"` (RFC 6265bis §5.4).  Unknown TLDs (e.g. `localhost`, intranet names)
///    are allowed because the PSL may not list them.
fn is_valid_cookie_domain(request_host: &str, domain: &str) -> bool {
    // RFC 4343: domain comparisons are case-insensitive.
    let req = request_host.cow_to_ascii_lowercase();
    let dom = domain.cow_to_ascii_lowercase();

    // Rule 1: domain must be a registrable-domain suffix of the request host.
    if req != dom && !req.ends_with(&format!(".{dom}")) {
        return false;
    }

    // Rule 2: reject bare public suffixes (eTLDs) using the compiled Mozilla PSL.
    //
    // `psl::List.domain()` returns None when the input has no registrable portion,
    // i.e. the input itself is a bare eTLD ("com", "co.uk", "github.io").
    // We combine this with `suffix().is_known()` to distinguish known eTLDs from
    // labels that are simply absent from the PSL ("localhost", intranet names) -
    // the latter should be allowed even though domain() also returns None for them.
    if psl::List.domain(domain.as_bytes()).is_none()
        && psl::List.suffix(domain.as_bytes()).is_some_and(|s| s.is_known())
    {
        return false;
    }

    true
}

/// The longest a cookie may live, in seconds: 400 days (RFC 6265bis §5.5). Both `Expires`
/// (§5.6.1) and `Max-Age` (§5.6.2) are capped to it.
const MAX_COOKIE_LIFETIME_SECS: i64 = 400 * 24 * 60 * 60;

/// Parse an `Expires` value into a Unix timestamp with the cookie-date algorithm of
/// RFC 6265bis §5.1.1.
///
/// The value is split into tokens on the delimiter characters, and the first token of each
/// shape fills its field: a time, a day of month, a month and a year, in that order of
/// preference. So `Thu, 01 Jan 1970 00:00:01 GMT`, `Thu, 01-Jan-1970 00:00:01 GMT` and
/// `Thursday, 01-Jan-70 00:00:01 GMT` all parse, and any zone name is ignored: the date is
/// read as UTC. A two-digit year from 70 to 99 is 19xx, one from 0 to 69 is 20xx.
///
/// Returns `None` when a field is missing or out of range, or the date does not exist. The
/// cookie is then a session cookie (§5.6.1 ignores the attribute).
fn parse_cookie_date(s: &str) -> Option<i64> {
    let is_delimiter = |b: u8| matches!(b, 0x09 | 0x20..=0x2F | 0x3B..=0x40 | 0x5B..=0x60 | 0x7B..=0x7E);

    let (mut time, mut day, mut month, mut year) = (None, None, None, None);
    for token in s.as_bytes().split(|&b| is_delimiter(b)).filter(|t| !t.is_empty()) {
        if time.is_none() {
            if let Some(hms) = cookie_date_time(token) {
                time = Some(hms);
                continue;
            }
        }
        if day.is_none() {
            if let Some((value, _)) = leading_number(token, 1, 2) {
                day = Some(value);
                continue;
            }
        }
        if month.is_none() {
            if let Some(value) = cookie_date_month(token) {
                month = Some(value);
                continue;
            }
        }
        if year.is_none() {
            if let Some((value, _)) = leading_number(token, 2, 4) {
                year = Some(value);
            }
        }
    }

    let (hour, minute, second) = time?;
    let year = match year? {
        y @ 70..=99 => y + 1900,
        y @ 0..=69 => y + 2000,
        y => y,
    };
    let day = day?;
    if !(1..=31).contains(&day) || year < 1601 || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    // `None` for a day the month does not have, such as 31 April.
    let month = Month::try_from(month? as u8).ok()?;
    let date = Date::from_calendar_date(year as i32, month, day as u8).ok()?;
    let at = date.with_hms(hour as u8, minute as u8, second as u8).ok()?;
    Some(at.assume_utc().unix_timestamp())
}

/// A token starting with `min` to `max` digits, followed by nothing or by a non-digit: the
/// shape of the day-of-month, year and time fields of a cookie date. Returns the number and
/// what follows it.
fn leading_number(token: &[u8], min: usize, max: usize) -> Option<(u32, &[u8])> {
    let len = token.iter().take_while(|b| b.is_ascii_digit()).count();
    if !(min..=max).contains(&len) {
        return None;
    }
    let value = token[..len].iter().fold(0, |n, &b| n * 10 + u32::from(b - b'0'));
    Some((value, &token[len..]))
}

/// The `hh:mm:ss` a cookie-date token starts with, each field one or two digits.
fn cookie_date_time(token: &[u8]) -> Option<(u32, u32, u32)> {
    let (hour, rest) = leading_number(token, 1, 2)?;
    let (minute, rest) = leading_number(rest.strip_prefix(b":")?, 1, 2)?;
    let (second, _) = leading_number(rest.strip_prefix(b":")?, 1, 2)?;
    Some((hour, minute, second))
}

/// The month (1-12) whose English abbreviation a cookie-date token starts with, in any case.
fn cookie_date_month(token: &[u8]) -> Option<u32> {
    const MONTHS: [&[u8]; 12] = [
        b"jan", b"feb", b"mar", b"apr", b"may", b"jun", b"jul", b"aug", b"sep", b"oct", b"nov", b"dec",
    ];
    let prefix = token.get(..3)?;
    let index = MONTHS.iter().position(|month| prefix.eq_ignore_ascii_case(month))?;
    Some(index as u32 + 1)
}

/// Parse a `Max-Age` value as RFC 6265bis §5.6.2 does: digits, optionally after a `-`, read as
/// a base 10 integer. A value too large for an `i64` saturates instead of failing, so it is
/// still capped at 400 days, or still deletes the cookie when negative.
///
/// Returns `None` when the attribute is to be ignored: the value is empty, starts with
/// anything but a digit or `-` and a digit (so `+5` is refused), or has a non-digit later on.
fn parse_max_age(s: &str) -> Option<i64> {
    let (negative, digits) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value = digits
        .bytes()
        .fold(0i64, |n, b| n.saturating_mul(10).saturating_add(i64::from(b - b'0')));
    Some(if negative { -value } else { value })
}

/// Returns `true` when two hostnames share the same registrable domain (eTLD+1).
///
/// Uses the compile-time embedded Mozilla Public Suffix List (`psl` crate) for
/// accurate comparison. Falls back to host equality for IP addresses,
/// `localhost`, and other labels not present in the PSL. Hosts are compared
/// parsed: case does not matter, and an IPv6 address may come with or without
/// its brackets.
pub(crate) fn same_site(host_a: &str, host_b: &str) -> bool {
    let parse = |host: &str| {
        url::Host::parse(host)
            .ok()
            .or_else(|| host.parse().ok().map(url::Host::Ipv6))
    };
    // Only names go through the suffix list: it reads `127.0.0.1` as the domain `0.1`.
    let registrable = |host: &Option<url::Host>| -> Option<String> {
        let Some(url::Host::Domain(name)) = host else {
            return None;
        };
        let d = psl::List.domain(name.as_bytes())?;
        std::str::from_utf8(d.as_bytes()).ok().map(str::to_owned)
    };
    let (a, b) = (parse(host_a), parse(host_b));
    match (registrable(&a), registrable(&b)) {
        (Some(a), Some(b)) => a == b,
        _ => match (a, b) {
            (Some(a), Some(b)) => a == b,
            _ => host_a == host_b,
        },
    }
}

/// Controls how the jar handles cookies in cross-site (third-party) request contexts.
///
/// Applied by [`DefaultCookieJar::get_request_cookies`] and
/// [`DefaultCookieJar::store_response_cookies`] when a `top_level` URL is supplied
/// and its registrable domain differs from the request URL's registrable domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ThirdPartyCookiePolicy {
    /// All cookies are sent/stored regardless of cross-site context. (Default; matches
    /// legacy browser behavior.)
    #[default]
    Allow,
    /// No cookies are sent or stored in third-party context.
    Block,
    /// In third-party context only cookies with `SameSite=None; Secure` are sent or
    /// stored. All others are blocked.
    SameSiteNoneOnly,
}

/// Per-request context for `SameSite` cookie attribute enforcement.
///
/// The HTTP layer computes the correct variant from the navigation type and HTTP
/// method, then passes it to [`CookieJar::get_request_cookies`].
///
/// RFC 6265bis rules applied by [`DefaultCookieJar`]:
///
/// | Cookie attribute | `SameSite` | `CrossSiteNavigation` | `CrossSite` |
/// |---|:---:|:---:|:---:|
/// | `SameSite=Strict`   | ✓ | ✗ | ✗ |
/// | `SameSite=Lax`      | ✓ | ✓ | ✗ |
/// | *(no attribute)*    | ✓ | ✓ | ✗ |
/// | `SameSite=None; Secure` | ✓ | ✓ | ✓ |
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SameSiteContext {
    /// Same-site request. All `SameSite` attribute values are eligible.
    #[default]
    SameSite,
    /// Cross-site top-level navigation initiated by a safe HTTP method (GET, HEAD).
    /// `Lax` and `None` cookies are included; `Strict` cookies are blocked.
    CrossSiteNavigation,
    /// Cross-site subrequest (image, fetch, iframe, etc.) or a cross-site navigation
    /// with an unsafe method (POST, PUT, …).
    /// Only `SameSite=None; Secure` cookies are eligible.
    CrossSite,
}

impl SameSiteContext {
    /// The stricter of two contexts: the one fewer cookies are eligible in.
    /// A redirect chain is only as same-site as its least same-site hop
    /// (RFC 6265bis §5.2), so this is how a chain's context accumulates: the
    /// vault keeps one per ticket, [`hop_context`] folds the hop's URL list.
    pub(crate) fn stricter(self, other: Self) -> Self {
        let rank = |c: Self| match c {
            Self::SameSite => 2,
            Self::CrossSiteNavigation => 1,
            Self::CrossSite => 0,
        };
        if rank(other) < rank(self) {
            other
        } else {
            self
        }
    }

    /// This context for a hop sent with a method that is `safe` or not. A
    /// cross-site navigation by an unsafe method (a `POST`, or a `307`/`308`
    /// that kept one) is a cross-site request: `Lax` cookies stay home, which
    /// is the whole of `Lax`'s CSRF protection. Narrows only.
    pub(crate) fn for_method(self, safe: bool) -> Self {
        match self {
            Self::CrossSiteNavigation if !safe => Self::CrossSite,
            context => context,
        }
    }
}

/// The context one hop of a request is judged in: the stricter of every URL
/// the request has been to, this hop's last, against the document, so a chain
/// that passed through another site stays cross-site when it comes back
/// (RFC 6265bis §5.2); then narrowed by the hop's `method`.
pub(crate) fn hop_context(
    top_level: Option<&Url>,
    url: &Url,
    url_list: &[Url],
    method: &http::Method,
    navigation: bool,
) -> SameSiteContext {
    url_list
        .iter()
        .chain(std::iter::once(url))
        .map(|u| request_context(top_level, u, navigation))
        .fold(SameSiteContext::SameSite, SameSiteContext::stricter)
        .for_method(method.is_safe())
}

/// Classify a request to `url` against the document that caused it, so
/// `SameSite` cookies are withheld from genuinely cross-site loads. "Site" is
/// the registrable domain (eTLD+1) together with the scheme, not the exact
/// host: `api.example.com` under an `example.com` document is same-site, per
/// the jar's own matching. A request with no document behind it is the
/// document load itself. A cross-site `navigation` is a cross-site top-level
/// navigation, where `Lax` cookies still go; anything else cross-site gets
/// `SameSite=None` cookies only.
pub(crate) fn request_context(top_level: Option<&Url>, url: &Url, navigation: bool) -> SameSiteContext {
    let hosts_same_site = |top: &Url| match (top.host_str(), url.host_str()) {
        (Some(a), Some(b)) => same_site(a, b),
        _ => false,
    };
    match top_level {
        None => SameSiteContext::SameSite,
        Some(top) if top.scheme() == url.scheme() && hosts_same_site(top) => SameSiteContext::SameSite,
        Some(_) if navigation => SameSiteContext::CrossSiteNavigation,
        Some(_) => SameSiteContext::CrossSite,
    }
}

/// A cookie jar keeps the cookies for one single zone.
///
/// The optional `top_level` URL on `store_response_cookies` / `get_request_cookies`
/// is the page that initiated the request; implementations use it to apply
/// third-party cookie policy. `as_any` / `as_any_mut` enable downcasting to
/// concrete implementations (e.g. for snapshotting/persistence).
pub trait CookieJar: Send + Sync {
    /// Returns a type-erased reference to the jar.
    fn as_any(&self) -> &dyn Any;

    /// Returns a mutable type-erased reference to the jar.
    fn as_any_mut(&mut self) -> &mut dyn Any;

    /// Stores cookies found in response `headers` for the given `url`; name
    /// collisions are last-write-wins.
    fn store_response_cookies(&mut self, url: &Url, headers: &HeaderMap, top_level: Option<&Url>);

    /// Returns the `Cookie` request header value to send for `url`, or `None` when
    /// no cookies match. `samesite` encodes the request's cross-site context for
    /// `SameSite` attribute enforcement per RFC 6265bis.
    fn get_request_cookies(&self, url: &Url, top_level: Option<&Url>, samesite: SameSiteContext) -> Option<String>;

    /// Removes all cookies from the jar.
    fn clear(&mut self);

    /// All cookies grouped by origin as `"name=value"` pairs; for diagnostics/inspection.
    fn get_all_cookies(&self) -> Vec<(Url, String)>;

    /// Removes a single cookie with `cookie_name` associated with `url`.
    fn remove_cookie(&mut self, url: &Url, cookie_name: &str);

    /// Removes all cookies associated with `url` (bucketed by its origin).
    fn remove_cookies_for_url(&mut self, url: &Url);

    /// Every cookie of a tuple origin with its attributes, paired with the origin it is
    /// bucketed under; sorted by origin. For inspection (`gosub://zones`, devtools).
    /// Fails when the jar lives elsewhere and its listing cannot be had (the cookie vault
    /// refused it or did not answer): not the same as an empty jar.
    fn cookies(&self) -> anyhow::Result<Vec<(Url, Cookie)>>;

    /// Removes the cookies of every origin on the same site as `host`: its registrable
    /// domain, whatever the scheme, port or subdomain. An IP address or a host the public
    /// suffix list does not know is only its own site.
    fn remove_cookies_for_site(&mut self, host: &str);

    /// Removes all cookies whose expiry timestamp is in the past. Session cookies
    /// (`expires == None`) are never removed.
    fn purge_expired(&mut self);
}

/// RFC 6265bis limits: a cookie line over this is ignored, an origin keeps
/// at most this many.
const MAX_COOKIE_BYTES: usize = 4096;
/// An attribute whose value is longer than this is ignored (RFC 6265bis §5.6).
const MAX_ATTRIBUTE_VALUE_BYTES: usize = 1024;
const MAX_COOKIES_PER_ORIGIN: usize = 180;
/// A jar keeps at most this many cookies over all origins (the order
/// browsers use). Origins are unbounded - a page can name one per `<img>` -
/// so the per-origin cap alone bounded nothing; in the vault every change
/// ships the whole jar, and past the link's frame cap nothing persists.
const MAX_COOKIES_TOTAL: usize = 3000;
/// ...and at most this many bytes of them. A count alone does not bound the
/// jar's serialized size: a `Set-Cookie` line is up to 4 KiB and the default
/// path, taken from the URL, is outside that line's limit, so 3000 cookies
/// could outgrow the 16 MiB frame the vault's snapshot travels in. Half of
/// it, with the rest for the framing.
const MAX_JAR_BYTES: usize = 8 * 1024 * 1024;

/// What a cookie costs in the jar's serialized form, near enough: its
/// strings plus a fixed share for the flags and times.
fn cookie_bytes(cookie: &Cookie) -> usize {
    cookie.name.len()
        + cookie.value.len()
        + cookie.path.as_deref().map_or(0, str::len)
        + cookie.domain.as_deref().map_or(0, str::len)
        + cookie.same_site.as_deref().map_or(0, str::len)
        + 64
}

/// Cut `bucket` to its `n` newest cookies, the rest in the order they were.
fn keep_newest(bucket: &mut Vec<Cookie>, n: usize) {
    let mut by_age: Vec<i64> = bucket.iter().map(|c| c.created_at).collect();
    by_age.sort_unstable_by(|a, b| b.cmp(a));
    let cutoff = by_age[n - 1];
    // Ties at the cutoff fill what room is left, in bucket order.
    let mut at_cutoff = n - by_age[..n].iter().filter(|&&t| t > cutoff).count();
    bucket.retain(|c| {
        if c.created_at > cutoff {
            true
        } else if c.created_at == cutoff && at_cutoff > 0 {
            at_cutoff -= 1;
            true
        } else {
            false
        }
    });
}

/// The host in a bucket's key (`scheme://host[:port]`); `None` for an opaque origin (`null`).
fn bucket_host(origin: &str) -> Option<&str> {
    let (_, authority) = origin.split_once("://")?;
    if authority.starts_with('[') {
        // An IPv6 address: its colons are not the port's.
        return authority.find(']').map(|end| &authority[..=end]);
    }
    Some(authority.split_once(':').map_or(authority, |(host, _)| host))
}

/// Whether two buckets are of one host. An opaque origin has none: it is only itself.
fn same_host(a: &str, b: &str) -> bool {
    a == b || bucket_host(a).is_some_and(|host| Some(host) == bucket_host(b))
}

/// RFC 6265bis §5.1.3 domain-match, of canonicalized (lowercase) names.
fn domain_matches(host: &str, domain: &str) -> bool {
    host.strip_suffix(domain)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

/// RFC 6265bis §5.1.4 path-match.
fn path_matches(path: &str, cookie_path: &str) -> bool {
    path.strip_prefix(cookie_path)
        .is_some_and(|rest| rest.is_empty() || cookie_path.ends_with('/') || rest.starts_with('/'))
}

/// Default cookie jar: in-memory only, no persistence. Cookies are stored per
/// origin (`scheme://host:port`) and matched to requests via basic domain/path
/// rules; `third_party_policy` governs cross-site behavior when `top_level` is
/// supplied. If `Path` is absent, a default path is derived from the request URL.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefaultCookieJar {
    /// Cookie records keyed by origin (`Url::origin().ascii_serialization()`).
    pub entries: HashMap<String, Vec<Cookie>>,

    /// Policy applied when a cross-site `top_level` URL is detected.
    pub third_party_policy: ThirdPartyCookiePolicy,
}

impl Default for DefaultCookieJar {
    fn default() -> Self {
        Self::new()
    }
}

impl DefaultCookieJar {
    /// Creates an empty in-memory cookie jar with `ThirdPartyCookiePolicy::Allow`.
    pub fn new() -> Self {
        DefaultCookieJar {
            entries: HashMap::new(),
            third_party_policy: ThirdPartyCookiePolicy::default(),
        }
    }

    /// Returns a new jar with the given third-party cookie policy.
    pub fn with_policy(mut self, policy: ThirdPartyCookiePolicy) -> Self {
        self.third_party_policy = policy;
        self
    }
}

impl DefaultCookieJar {
    /// Whether `cookie`, set by `origin` over an insecure connection, would replace or shadow a
    /// `Secure` one (RFC 6265bis §5.7 step 16). The paths are compared one way only: a cookie
    /// for a path above the secure one's is let in, as the secure one still goes first.
    fn overlays_secure_cookie(&self, origin: &str, cookie: &Cookie, now: i64) -> bool {
        fn domain_of<'a>(origin: &'a str, cookie: &'a Cookie) -> Option<&'a str> {
            cookie.domain.as_deref().or_else(|| bucket_host(origin))
        }
        let Some(domain) = domain_of(origin, cookie) else {
            return false;
        };
        let path = cookie.path.as_deref().unwrap_or("/");
        self.entries.iter().any(|(bucket_origin, bucket)| {
            bucket.iter().any(|c| {
                c.secure
                    && c.name == cookie.name
                    && c.expires.is_none_or(|exp| exp > now)
                    && domain_of(bucket_origin, c)
                        .is_some_and(|d| domain_matches(d, domain) || domain_matches(domain, d))
                    && path_matches(path, c.path.as_deref().unwrap_or("/"))
            })
        })
    }

    /// A jar read back from storage, held to the limits a jar built from
    /// `Set-Cookie` lines keeps. The file is outside the engine's control (an
    /// older build, another tool, damage), and the vault receives the whole jar
    /// in one frame: past the frame cap the zone would open with no cookies,
    /// and every snapshot after would fail to persist. Expired cookies go, as
    /// does any whose name and value outgrow a cookie line; then each origin
    /// and the jar keep their newest. Not the insert path's eviction order,
    /// which costs a scan per cookie evicted: a planted file can hold millions.
    /// An expiry past the 400-day cap is brought down to it: no `Set-Cookie`
    /// this jar took can expire later than that.
    pub(crate) fn enforce_limits(&mut self) {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let latest_expiry = now + MAX_COOKIE_LIFETIME_SECS;
        let keep =
            |c: &Cookie| c.expires.is_none_or(|exp| exp > now) && c.name.len() + c.value.len() <= MAX_COOKIE_BYTES;
        for bucket in self.entries.values_mut() {
            bucket.retain(keep);
            for cookie in bucket.iter_mut() {
                cookie.expires = cookie.expires.map(|exp| exp.min(latest_expiry));
            }
            if bucket.len() > MAX_COOKIES_PER_ORIGIN {
                keep_newest(bucket, MAX_COOKIES_PER_ORIGIN);
            }
        }
        self.entries.retain(|_, bucket| !bucket.is_empty());

        let (count, bytes) = self
            .entries
            .values()
            .flatten()
            .fold((0usize, 0usize), |(n, b), c| (n + 1, b + cookie_bytes(c)));
        if count <= MAX_COOKIES_TOTAL && bytes <= MAX_JAR_BYTES {
            return;
        }
        // Newest first over the whole jar, kept while both budgets hold.
        let mut all: Vec<(i64, String, usize)> = self
            .entries
            .iter()
            .flat_map(|(origin, bucket)| {
                bucket
                    .iter()
                    .enumerate()
                    .map(|(i, c)| (c.created_at, origin.clone(), i))
            })
            .collect();
        all.sort_unstable_by(|a, b| b.cmp(a));
        let mut kept: HashMap<String, Vec<usize>> = HashMap::new();
        let (mut count, mut bytes) = (0usize, 0usize);
        for (_, origin, i) in all {
            let size = cookie_bytes(&self.entries[&origin][i]);
            if count + 1 > MAX_COOKIES_TOTAL || bytes + size > MAX_JAR_BYTES {
                break;
            }
            count += 1;
            bytes += size;
            kept.entry(origin).or_default().push(i);
        }
        self.entries.retain(|origin, bucket| {
            let Some(indices) = kept.get(origin) else {
                return false;
            };
            let indices: std::collections::HashSet<usize> = indices.iter().copied().collect();
            let mut i = 0;
            bucket.retain(|_| {
                i += 1;
                indices.contains(&(i - 1))
            });
            true
        });
    }

    /// Past [`MAX_COOKIES_TOTAL`]: expired cookies go first; then the origin
    /// that was just written gives up its oldest, then the registrable domain
    /// holding the most cookies does, and only then the jar's oldest anywhere
    /// (RFC 6265 §5.3 step 12's order). A page naming thousands of its own
    /// subdomains therefore evicts itself, not every other site's session.
    fn enforce_total_cap(&mut self, now: i64, written: &str) {
        let over = |entries: &HashMap<String, Vec<Cookie>>| {
            let (count, bytes) = entries
                .values()
                .flatten()
                .fold((0usize, 0usize), |(n, b), c| (n + 1, b + cookie_bytes(c)));
            count > MAX_COOKIES_TOTAL || bytes > MAX_JAR_BYTES
        };
        if !over(&self.entries) {
            return;
        }
        for bucket in self.entries.values_mut() {
            bucket.retain(|c| c.expires.is_none_or(|exp| exp > now));
        }
        let site_of = |origin: &str| -> String {
            use psl::Psl as _;
            let Ok(url) = Url::parse(origin) else {
                return origin.to_string();
            };
            match url.host() {
                Some(url::Host::Domain(name)) => psl::List
                    .domain(name.as_bytes())
                    .and_then(|d| std::str::from_utf8(d.as_bytes()).ok())
                    .unwrap_or(name)
                    .to_string(),
                _ => url.host_str().unwrap_or(origin).to_string(),
            }
        };
        while over(&self.entries) {
            // The registrable domain holding the most cookies gives first;
            // within it, the origin being written if that is where it sits
            // (RFC 6265 §5.3 step 12), else the domain's oldest. Never the
            // writer's domain merely because it wrote: at a cap a flooder
            // filled, every write by a victim site would otherwise evict the
            // victim's own session while the flood sat untouched.
            let mut per_site: HashMap<String, usize> = HashMap::new();
            for (origin, bucket) in &self.entries {
                *per_site.entry(site_of(origin)).or_default() += bucket.len();
            }
            let Some(largest) = per_site
                .into_iter()
                .max_by_key(|(site, n)| (*n, site.clone()))
                .map(|(s, _)| s)
            else {
                break;
            };
            let written_is_largest =
                site_of(written) == largest && self.entries.get(written).is_some_and(|b| b.len() > 1);
            let from = if written_is_largest {
                Some(written.to_string())
            } else {
                self.entries
                    .iter()
                    .filter(|(origin, bucket)| !bucket.is_empty() && site_of(origin) == largest)
                    .flat_map(|(origin, bucket)| bucket.iter().map(move |c| (c.created_at, origin.clone())))
                    .min_by_key(|(created_at, origin)| (*created_at, origin.clone()))
                    .map(|(_, origin)| origin)
            };
            let Some(origin) = from else {
                break;
            };
            let Some(bucket) = self.entries.get_mut(&origin) else {
                break;
            };
            let Some(oldest) = bucket
                .iter()
                .enumerate()
                .min_by_key(|(_, c)| c.created_at)
                .map(|(i, _)| i)
            else {
                break;
            };
            bucket.remove(oldest);
        }
        self.entries.retain(|_, bucket| !bucket.is_empty());
    }
}

impl CookieJar for DefaultCookieJar {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn store_response_cookies(&mut self, url: &Url, headers: &HeaderMap, top_level: Option<&Url>) {
        // Determine cross-site context before touching storage.
        let is_third_party = top_level.is_some_and(|tl| {
            let req_host = url.host_str().unwrap_or_default();
            let tl_host = tl.host_str().unwrap_or_default();
            !same_site(req_host, tl_host)
        });
        if is_third_party && self.third_party_policy == ThirdPartyCookiePolicy::Block {
            return;
        }
        // SameSiteNoneOnly is handled per-cookie below.

        let request_host = url.host_str().unwrap_or_default();
        let origin = url.origin().ascii_serialization();
        let default_path = url
            .path()
            .rsplit_once('/')
            .map_or("/", |(a, _)| if a.is_empty() { "/" } else { a });

        for header in headers.get_all("set-cookie") {
            // Use from_utf8 (not to_str) so that non-ASCII cookie values (e.g.
            // UTF-8 encoded characters) are accepted rather than silently dropped.
            let Ok(header_str) = std::str::from_utf8(header.as_bytes()) else {
                continue;
            };
            // RFC 6265bis §5.6: a cookie past 4 KiB is ignored, not truncated.
            if header_str.len() > MAX_COOKIE_BYTES {
                continue;
            }
            let Some((name, rest)) = header_str.split_once('=') else {
                continue;
            };
            let cookie_name = name.trim();
            // RFC 6265 §5.2: the name-value-pair is the portion before the
            // first ';'. If the extracted name is empty or contains ';'
            // (which means the ';' appeared before '='), the header is invalid.
            if cookie_name.is_empty() || cookie_name.contains(';') {
                continue;
            }
            let mut cookie = Cookie {
                name: cookie_name.to_string(),
                value: String::new(),
                path: None,
                domain: None,
                secure: false,
                expires: None,
                same_site: None,
                http_only: false,
                created_at: 0, // set in the dedup/insert block below
            };

            // Collected during attribute parsing; resolved after the loop.
            let mut max_age: Option<i64> = None;
            let mut expires_str: Option<String> = None;
            let mut domain_attribute = None;
            // Separate flag so that an empty value "" doesn't cause the
            // next attribute to be mistakenly treated as the value.
            let mut value_parsed = false;

            for part in rest.split(';') {
                let part = part.trim();
                if !value_parsed {
                    cookie.value = part.to_string();
                    value_parsed = true;
                    continue;
                }

                if let Some((k, v)) = part.split_once('=') {
                    // Ignored, like an invalid value: an earlier attribute of the same name
                    // still applies.
                    if v.trim().len() > MAX_ATTRIBUTE_VALUE_BYTES {
                        continue;
                    }
                    // Trim the attribute name: "Secure =" is equivalent to "Secure".
                    match k.trim().cow_to_ascii_lowercase().as_ref() {
                        "path" => {
                            // Strip surrounding double-quotes - browsers tolerate
                            // quoted path values and the semicolon delimiter inside
                            // them splits the raw header, leaving a stray leading '"'.
                            let p = v.trim().trim_matches('"');
                            if p.starts_with('/') {
                                cookie.path = Some(p.to_string());
                            } else {
                                cookie.path = Some(v.trim().to_string());
                            }
                        }
                        "domain" => {
                            // Validate only the last Domain attribute (RFC 6265bis §5.7).
                            domain_attribute = Some(v.trim());
                        }
                        "expires" => expires_str = Some(v.to_string()),
                        // An invalid Max-Age is ignored, so it does not undo an earlier one.
                        "max-age" => {
                            if let Some(seconds) = parse_max_age(v.trim()) {
                                max_age = Some(seconds);
                            }
                        }
                        "samesite" => {
                            let val = v.trim();
                            if val.eq_ignore_ascii_case("lax") {
                                cookie.same_site = Some("Lax".to_string());
                            } else if val.eq_ignore_ascii_case("strict") {
                                cookie.same_site = Some("Strict".to_string());
                            } else if val.eq_ignore_ascii_case("none") {
                                cookie.same_site = Some("None".to_string());
                            } else {
                                cookie.same_site = Some(val.to_string());
                            }
                        }
                        // "Secure=anything" and "HttpOnly=anything" are treated
                        // as the bare flag form (browsers are lenient here).
                        "secure" => cookie.secure = true,
                        "httponly" => cookie.http_only = true,
                        _ => {}
                    }
                } else if part.eq_ignore_ascii_case("secure") {
                    cookie.secure = true;
                } else if part.eq_ignore_ascii_case("httponly") {
                    cookie.http_only = true;
                } else if part.eq_ignore_ascii_case("domain") {
                    // An attribute without '=' has an empty value (§5.6).
                    domain_attribute = Some("");
                }
            }

            if cookie.path.is_none() {
                cookie.path = Some(default_path.to_string());
            }

            if let Some(domain) = domain_attribute {
                // Ignore exactly one leading dot (§5.6.3). An empty final Domain
                // leaves the cookie host-only, including after an earlier Domain.
                let domain = domain.strip_prefix('.').unwrap_or(domain).cow_to_ascii_lowercase();
                if !domain.is_empty() {
                    if !is_valid_cookie_domain(request_host, &domain) {
                        continue;
                    }
                    cookie.domain = Some(domain.into_owned());
                }
            }

            // Reject Secure cookies over plain HTTP (RFC 6265bis §4.1.2.1).
            // Only HTTPS responses may set cookies with the Secure attribute.
            if cookie.secure && url.scheme() != "https" {
                continue;
            }

            // Enforce cookie name prefixes (RFC 6265bis §4.1.3).
            //
            // __Secure-: cookie must have the Secure attribute.
            if cookie.name.starts_with("__Secure-") && !cookie.secure {
                continue;
            }
            // __Host-: cookie must have Secure, no Domain attribute, and Path=/.
            if cookie.name.starts_with("__Host-")
                && (!cookie.secure || cookie.domain.is_some() || cookie.path.as_deref() != Some("/"))
            {
                continue;
            }

            // In SameSiteNoneOnly mode, drop third-party cookies that don't
            // carry SameSite=None; Secure. Before the expiry check, so a dropped
            // cookie cannot delete one either.
            if is_third_party
                && self.third_party_policy == ThirdPartyCookiePolicy::SameSiteNoneOnly
                && !(matches!(cookie.same_site.as_deref(), Some("None")) && cookie.secure)
            {
                continue;
            }

            let now = OffsetDateTime::now_utc().unix_timestamp();
            // Leave Secure cookies alone (§5.7 step 16): a host's cookies are shared between
            // http and https, so anyone on the network path could otherwise replace, delete or
            // shadow what https set.
            if !cookie.secure && url.scheme() != "https" && self.overlays_secure_cookie(&origin, &cookie, now) {
                continue;
            }

            // Resolve expiry: Max-Age takes precedence over Expires (RFC 6265 §5.2).
            cookie.expires = if let Some(ma) = max_age {
                // Max-Age=0 (or negative) expires at the earliest representable time
                // (RFC 6265bis §5.6.2).
                Some(if ma <= 0 {
                    i64::MIN
                } else {
                    now + ma.min(MAX_COOKIE_LIFETIME_SECS)
                })
            } else {
                expires_str
                    .as_deref()
                    .and_then(parse_cookie_date)
                    .map(|expires| expires.min(now + MAX_COOKIE_LIFETIME_SECS))
            };

            // Cookies are unique by (name, domain, host-only, path) over the whole jar - RFC
            // 6265bis §5.7 step 23 - so this one takes the place of its match in any bucket: a
            // domain cookie is the same one whichever host set it, and a host-only cookie
            // whichever scheme or port of its host did.
            let is_same = |c: &Cookie| c.name == cookie.name && c.domain == cookie.domain && c.path == cookie.path;
            let mut replaced_created_at: Option<i64> = None;
            for (bucket_origin, bucket) in &mut self.entries {
                // The match in this origin's own bucket is replaced in place below.
                if *bucket_origin == origin || (cookie.domain.is_none() && !same_host(bucket_origin, &origin)) {
                    continue;
                }
                bucket.retain(|c| {
                    let replaced = is_same(c);
                    if replaced {
                        replaced_created_at = Some(replaced_created_at.map_or(c.created_at, |at| at.min(c.created_at)));
                    }
                    !replaced
                });
            }
            let bucket = self.entries.entry(origin.clone()).or_default();

            // An expired cookie would be evicted as soon as it is stored (RFC 6265bis §5.7), so
            // it is not stored: it only deletes the cookie it matches. This covers Max-Age=0 and
            // a past Expires alike, and keeps a dead cookie from making a full origin evict a
            // live one. Only the exact match goes, not every same-named cookie in this origin.
            if cookie.expires.is_some_and(|exp| exp <= now) {
                bucket.retain(|c| !is_same(c));
                continue;
            }

            // On update, preserve the original creation time so path-based ordering
            // (RFC 6265bis §5.5) reflects when the cookie was *first* set.
            if let Some(existing) = bucket.iter_mut().find(|c| is_same(c)) {
                cookie.created_at = replaced_created_at.map_or(existing.created_at, |at| at.min(existing.created_at));
                *existing = cookie;
            } else {
                // Per-origin cap: expired cookies go first (they are never sent
                // again), then the oldest live one makes room, as browsers do.
                if bucket.len() >= MAX_COOKIES_PER_ORIGIN {
                    bucket.retain(|c| c.expires.is_none_or(|exp| exp > now));
                }
                // Until there is room, not once: a restored jar may hold more
                // than the limit already.
                while bucket.len() >= MAX_COOKIES_PER_ORIGIN {
                    let Some(oldest) = bucket
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, c)| c.created_at)
                        .map(|(i, _)| i)
                    else {
                        break;
                    };
                    bucket.remove(oldest);
                }
                cookie.created_at = replaced_created_at
                    .unwrap_or_else(|| (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64);
                bucket.push(cookie);
            }
        }
        // Neither a response that only deleted nor a cookie that moved here leaves an empty
        // bucket behind.
        self.entries.retain(|_, bucket| !bucket.is_empty());
        self.enforce_total_cap(OffsetDateTime::now_utc().unix_timestamp(), &origin);
    }

    fn get_request_cookies(&self, url: &Url, top_level: Option<&Url>, samesite: SameSiteContext) -> Option<String> {
        // Apply third-party policy when a top-level URL is provided.
        let is_third_party = top_level.is_some_and(|tl| {
            let req_host = url.host_str().unwrap_or_default();
            let tl_host = tl.host_str().unwrap_or_default();
            !same_site(req_host, tl_host)
        });

        if is_third_party {
            match self.third_party_policy {
                ThirdPartyCookiePolicy::Allow => {}
                ThirdPartyCookiePolicy::Block => return None,
                ThirdPartyCookiePolicy::SameSiteNoneOnly => {} // filtered per-cookie below
            }
        }

        let origin = url.origin().ascii_serialization();
        // RFC 4343: domain comparison is case-insensitive.
        let host_lower = url.host_str().unwrap_or_default().cow_to_ascii_lowercase();
        let path = url.path();
        let is_https = url.scheme() == "https";

        let now = OffsetDateTime::now_utc().unix_timestamp();

        // Scan ALL origin buckets:
        // - Domain cookies (Some(domain)): send if request host matches the domain attribute,
        //   regardless of which origin set the cookie.
        // - Host-only cookies (None domain): send only to the exact host that set them, on any
        //   scheme and port (RFC 6265bis §5.8.3; §8.5 and §8.6: cookies are not isolated by
        //   either).
        let mut matching: Vec<&Cookie> = self
            .entries
            .iter()
            .flat_map(|(bucket_origin, cookies)| cookies.iter().map(move |c| (bucket_origin.as_str(), c)))
            .filter(|(_, cookie)| {
                // Drop expired cookies (session cookies have expires == None).
                cookie.expires.is_none_or(|exp| exp > now)
            })
            .filter(|(_, cookie)| {
                // Third-party policy: SameSiteNoneOnly allows only None+Secure cross-site.
                if is_third_party && self.third_party_policy == ThirdPartyCookiePolicy::SameSiteNoneOnly {
                    return matches!(cookie.same_site.as_deref(), Some("None")) && cookie.secure;
                }
                true
            })
            .filter(|(_, cookie)| {
                // SameSite attribute enforcement (RFC 6265bis).
                // Cookies with no SameSite attribute default to Lax behavior.
                match cookie.same_site.as_deref() {
                    Some("Strict") => samesite == SameSiteContext::SameSite,
                    Some("None") => cookie.secure,
                    // Lax (explicit) or absent (implicit Lax default)
                    _ => matches!(
                        samesite,
                        SameSiteContext::SameSite | SameSiteContext::CrossSiteNavigation
                    ),
                }
            })
            .filter(|(bucket_origin, cookie)| {
                match &cookie.domain {
                    Some(domain) => {
                        // Domain cookie: case-insensitive match against request host.
                        domain_matches(&host_lower, &domain.cow_to_ascii_lowercase())
                    }
                    // Host-only cookie: must originate from the exact same host.
                    None => same_host(bucket_origin, &origin),
                }
            })
            .filter(|(_, cookie)| cookie.path.as_deref().is_none_or(|p| path_matches(path, p)))
            .filter(|(_, cookie)| !cookie.secure || is_https)
            .map(|(_, c)| c)
            .collect::<Vec<_>>();

        // RFC 6265bis §5.5: cookies with longer paths are sent first;
        // ties broken by creation time ascending (earlier = higher priority).
        matching.sort_by(|a, b| {
            let len_a = a.path.as_deref().map_or(0, str::len);
            let len_b = b.path.as_deref().map_or(0, str::len);
            len_b.cmp(&len_a).then_with(|| a.created_at.cmp(&b.created_at))
        });

        let header = matching
            .iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect::<Vec<_>>()
            .join("; ");

        if header.is_empty() {
            None
        } else {
            Some(header)
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn get_all_cookies(&self) -> Vec<(Url, String)> {
        self.entries
            .iter()
            .filter_map(|(origin, cookies)| {
                Url::parse(origin).ok().map(|url| {
                    let str_ = cookies
                        .iter()
                        .map(|c| format!("{}={}", c.name, c.value))
                        .collect::<Vec<_>>()
                        .join("; ");
                    (url, str_)
                })
            })
            .collect()
    }

    fn remove_cookie(&mut self, url: &Url, cookie_name: &str) {
        let origin = url.origin().ascii_serialization();
        if let Some(cookies) = self.entries.get_mut(&origin) {
            cookies.retain(|c| c.name != cookie_name);
        }
    }

    fn remove_cookies_for_url(&mut self, url: &Url) {
        let origin = url.origin().ascii_serialization();
        self.entries.remove(&origin);
    }

    fn cookies(&self) -> anyhow::Result<Vec<(Url, Cookie)>> {
        let mut origins: Vec<&String> = self.entries.keys().collect();
        origins.sort();
        Ok(origins
            .into_iter()
            .filter_map(|origin| Url::parse(origin).ok().map(|url| (url, &self.entries[origin])))
            .flat_map(|(url, cookies)| cookies.iter().map(move |c| (url.clone(), c.clone())))
            .collect())
    }

    fn remove_cookies_for_site(&mut self, host: &str) {
        self.entries.retain(|origin, _| {
            let bucket_host = Url::parse(origin)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned));
            !bucket_host.is_some_and(|bucket| same_site(&bucket, host))
        });
    }

    fn purge_expired(&mut self) {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        for cookies in self.entries.values_mut() {
            cookies.retain(|c| c.expires.is_none_or(|exp| exp > now));
        }
        self.entries.retain(|_, v| !v.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderMap;

    fn headers(set_cookie: &[&str]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for &v in set_cookie {
            map.append("set-cookie", v.parse().unwrap());
        }
        map
    }

    fn url(s: &str) -> Url {
        s.parse().unwrap()
    }

    // ── same_site helper ─────────────────────────────────────────────────────

    #[test]
    fn same_site_identical_hosts() {
        assert!(same_site("example.com", "example.com"));
    }

    #[test]
    fn same_site_subdomains_share_registrable() {
        assert!(same_site("foo.example.com", "bar.example.com"));
    }

    #[test]
    fn same_site_different_registrable_domains() {
        assert!(!same_site("example.com", "other.com"));
    }

    #[test]
    fn same_site_fallback_for_localhost() {
        assert!(same_site("localhost", "localhost"));
        assert!(!same_site("localhost", "127.0.0.1"));
    }

    #[test]
    fn same_site_compares_ip_addresses_whole() {
        assert!(same_site("127.0.0.1", "127.0.0.1"));
        assert!(!same_site("127.0.0.1", "10.0.0.1"));
        assert!(!same_site("[2001:db8::1]", "[2001:db8::2:1]"));
    }

    #[test]
    fn same_site_compares_parsed_hosts() {
        assert!(same_site("::1", "[::1]"));
        assert!(same_site("LOCALHOST", "localhost"));
        assert!(same_site("EXAMPLE.com", "www.example.com"));
    }

    // ── One cookie per (name, domain, host-only, path) in the whole jar ───────

    fn sent(jar: &DefaultCookieJar, to: &str) -> Option<String> {
        jar.get_request_cookies(&url(to), None, SameSiteContext::SameSite)
    }

    /// RFC 6265bis §5.7 step 23: a domain cookie is the same cookie whichever host sets it.
    #[test]
    fn a_domain_cookie_is_replaced_from_another_host() {
        let mut jar = DefaultCookieJar::new();
        let (a, b) = (url("https://a.example.com/"), url("https://b.example.com/"));
        jar.store_response_cookies(&a, &headers(&["sid=1; Domain=example.com; Path=/"]), None);
        jar.store_response_cookies(&b, &headers(&["sid=2; Domain=example.com; Path=/"]), None);

        assert_eq!(sent(&jar, "https://a.example.com/").as_deref(), Some("sid=2"));
        assert_eq!(sent(&jar, "https://b.example.com/").as_deref(), Some("sid=2"));
        assert_eq!(jar.cookies().unwrap().len(), 1);
        assert_eq!(jar.entries.len(), 1, "no empty bucket is left behind");
    }

    /// A logout on one host deletes the domain cookie another host set.
    #[test]
    fn a_domain_cookie_is_deleted_from_another_host() {
        let mut jar = DefaultCookieJar::new();
        let (a, b) = (url("https://a.example.com/"), url("https://b.example.com/"));
        jar.store_response_cookies(&a, &headers(&["sid=1; Domain=example.com; Path=/"]), None);
        jar.store_response_cookies(&b, &headers(&["sid=; Domain=example.com; Path=/; Max-Age=0"]), None);

        assert_eq!(sent(&jar, "https://a.example.com/"), None);
        assert!(jar.entries.is_empty());
    }

    /// What differs in name, domain, host-only or path is another cookie, whoever sets it.
    #[test]
    fn a_cookie_of_another_host_domain_or_path_is_left_alone() {
        let mut jar = DefaultCookieJar::new();
        let (a, b) = (url("https://a.example.com/"), url("https://b.example.com/"));
        let lines = [
            "id=domain; Domain=example.com; Path=/",
            "id=own; Domain=a.example.com; Path=/",
            "id=host; Path=/",
            "id=deep; Domain=example.com; Path=/deep",
        ];
        jar.store_response_cookies(&a, &headers(&lines), None);
        jar.store_response_cookies(
            &b,
            &headers(&["id=b; Path=/", "other=b; Domain=example.com; Path=/"]),
            None,
        );
        assert_eq!(jar.cookies().unwrap().len(), 6);
        jar.store_response_cookies(&b, &headers(&["id=; Path=/; Max-Age=0"]), None);
        assert_eq!(jar.cookies().unwrap().len(), 5, "only b's own host-only cookie goes");
        assert!(sent(&jar, "https://a.example.com/").unwrap().contains("id=host"));
    }

    /// The replacement keeps the creation time of the cookie it replaces, which orders the header.
    #[test]
    fn a_cookie_replaced_from_another_host_keeps_its_creation_time() {
        let mut jar = DefaultCookieJar::new();
        let (a, b) = (url("https://a.example.com/"), url("https://b.example.com/"));
        jar.store_response_cookies(&a, &headers(&["one=1; Domain=example.com; Path=/"]), None);
        jar.store_response_cookies(&a, &headers(&["two=2; Domain=example.com; Path=/"]), None);
        for (i, cookie) in jar.entries.values_mut().flatten().enumerate() {
            cookie.created_at = 1000 + i as i64;
        }
        jar.store_response_cookies(&b, &headers(&["one=3; Domain=example.com; Path=/"]), None);
        assert_eq!(sent(&jar, "https://a.example.com/").as_deref(), Some("one=3; two=2"));
    }

    /// §8.5 and §8.6: cookies give no isolation by port or by scheme, so a host-only cookie
    /// is its host's.
    #[test]
    fn a_host_only_cookie_matches_on_the_host_alone() {
        for host in ["example.com", "127.0.0.1", "[::1]"] {
            let mut jar = DefaultCookieJar::new();
            let page = url(&format!("http://{host}/"));
            jar.store_response_cookies(&page, &headers(&["id=1; Path=/"]), None);
            for to in ["https://H/", "http://H:8080/", "https://H:8443/"] {
                let to = to.cow_replace("H", host);
                assert_eq!(sent(&jar, &to).as_deref(), Some("id=1"), "{to}");
            }
            // One cookie still, when another port sets it.
            let other = url(&format!("http://{host}:8080/"));
            jar.store_response_cookies(&other, &headers(&["id=2; Path=/"]), None);
            assert_eq!(sent(&jar, page.as_str()).as_deref(), Some("id=2"));
        }
        let mut jar = DefaultCookieJar::new();
        jar.store_response_cookies(&url("http://example.com/"), &headers(&["id=1; Path=/"]), None);
        assert_eq!(sent(&jar, "http://www.example.com/"), None);
        assert_eq!(sent(&jar, "http://example.com.evil.test/"), None);
    }

    /// A `Secure` cookie set over https still does not go out over http.
    #[test]
    fn a_secure_host_only_cookie_stays_off_http() {
        let mut jar = DefaultCookieJar::new();
        jar.store_response_cookies(&url("https://example.com/"), &headers(&["id=1; Path=/; Secure"]), None);
        assert_eq!(sent(&jar, "http://example.com/"), None);
        assert_eq!(sent(&jar, "https://example.com:8443/").as_deref(), Some("id=1"));
    }

    /// §5.7 step 16: with one cookie per host, http could otherwise replace, delete or shadow
    /// what https set as `Secure`. The spec's own example, and the deletion.
    #[test]
    fn an_insecure_response_does_not_overlay_a_secure_cookie() {
        let (secure, plain) = (url("https://example.com/"), url("http://example.com/"));
        let after = |set: &str, line: &str| {
            let mut jar = DefaultCookieJar::new();
            jar.store_response_cookies(&secure, &headers(&[set]), None);
            jar.store_response_cookies(&plain, &headers(&[line]), None);
            jar.cookies()
                .unwrap()
                .into_iter()
                .map(|(_, c)| c.value)
                .collect::<Vec<_>>()
        };
        let login = "a=safe; Path=/login; Secure";
        for refused in [
            "a=evil; Path=/login",
            "a=evil; Path=/login/en",
            "a=; Path=/login; Max-Age=0",
            "a=evil; Path=/login; Domain=example.com",
        ] {
            assert_eq!(after(login, refused), ["safe"], "{refused}");
        }
        for taken in ["a=other; Path=/", "a=other; Path=/foo", "b=other; Path=/login"] {
            assert_eq!(after(login, taken).len(), 2, "{taken}");
        }
        // One that is not Secure is anyone's on the host.
        assert_eq!(after("a=plain; Path=/", "a=new; Path=/"), ["new"]);
        // A subdomain's insecure cookie is held back by the parent's Secure domain cookie.
        let mut jar = DefaultCookieJar::new();
        jar.store_response_cookies(&secure, &headers(&["a=safe; Domain=example.com; Path=/; Secure"]), None);
        jar.store_response_cookies(&url("http://www.example.com/"), &headers(&["a=evil; Path=/"]), None);
        assert_eq!(sent(&jar, "https://www.example.com/").as_deref(), Some("a=safe"));
        // An expired one protects nothing.
        for cookie in jar.entries.values_mut().flatten() {
            cookie.expires = Some(1);
        }
        jar.store_response_cookies(&plain, &headers(&["a=new; Path=/"]), None);
        assert_eq!(sent(&jar, "http://example.com/").as_deref(), Some("a=new"));
    }

    // ── ThirdPartyCookiePolicy::Allow (default) ───────────────────────────────

    #[test]
    fn allow_policy_first_party_returns_cookie() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/page");
        let h = headers(&["id=1; Path=/"]);
        jar.store_response_cookies(&req, &h, None);

        assert_eq!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite)
                .as_deref(),
            Some("id=1")
        );
    }

    #[test]
    fn allow_policy_third_party_sends_cookie() {
        let mut jar = DefaultCookieJar::new();
        let resource = url("https://tracker.com/pixel");
        let top = url("https://example.com/");
        // Plain cookie with no SameSite attribute → defaults to Lax.
        // ThirdPartyCookiePolicy::Allow does not add an extra restriction,
        // so the cookie passes on a cross-site navigation (Lax allows that).
        let h = headers(&["uid=x; Path=/"]);
        jar.store_response_cookies(&resource, &h, Some(&top));

        assert_eq!(
            jar.get_request_cookies(&resource, Some(&top), SameSiteContext::CrossSiteNavigation)
                .as_deref(),
            Some("uid=x")
        );
        // The same cookie is still blocked on a cross-site subrequest (Lax default).
        assert!(jar
            .get_request_cookies(&resource, Some(&top), SameSiteContext::CrossSite)
            .is_none());
    }

    // ── ThirdPartyCookiePolicy::Block ─────────────────────────────────────────

    #[test]
    fn block_policy_prevents_third_party_storage() {
        let mut jar = DefaultCookieJar::new().with_policy(ThirdPartyCookiePolicy::Block);
        let resource = url("https://tracker.com/pixel");
        let top = url("https://example.com/");
        let h = headers(&["uid=x; Path=/"]);
        jar.store_response_cookies(&resource, &h, Some(&top));

        assert!(jar
            .get_request_cookies(&resource, None, SameSiteContext::SameSite)
            .is_none());
    }

    #[test]
    fn block_policy_prevents_third_party_sending() {
        let mut jar = DefaultCookieJar::new().with_policy(ThirdPartyCookiePolicy::Block);
        // Store as first-party (no top_level), then try to send as third-party.
        let resource = url("https://tracker.com/pixel");
        let h = headers(&["uid=x; Path=/"]);
        jar.store_response_cookies(&resource, &h, None);

        let top = url("https://example.com/");
        assert!(jar
            .get_request_cookies(&resource, Some(&top), SameSiteContext::CrossSite)
            .is_none());
    }

    /// Two IP addresses are two sites, for the third-party policy and for a
    /// request's `SameSite` context alike.
    #[test]
    fn another_ip_address_is_a_third_party() {
        let mut jar = DefaultCookieJar::new().with_policy(ThirdPartyCookiePolicy::Block);
        let resource = url("http://10.0.0.1/pixel");
        let top = url("http://127.0.0.1/");
        jar.store_response_cookies(&resource, &headers(&["blocked=y; Path=/"]), Some(&top));
        assert!(jar.entries.is_empty(), "not stored as a third party");
        jar.store_response_cookies(&resource, &headers(&["uid=x; Path=/"]), None);
        assert!(jar
            .get_request_cookies(&resource, Some(&top), SameSiteContext::SameSite)
            .is_none());
        assert_eq!(
            request_context(Some(&top), &resource, false),
            SameSiteContext::CrossSite
        );
    }

    #[test]
    fn block_policy_allows_first_party() {
        let mut jar = DefaultCookieJar::new().with_policy(ThirdPartyCookiePolicy::Block);
        let req = url("https://example.com/page");
        let top = url("https://example.com/");
        let h = headers(&["id=1; Path=/"]);
        jar.store_response_cookies(&req, &h, Some(&top));

        assert_eq!(
            jar.get_request_cookies(&req, Some(&top), SameSiteContext::SameSite)
                .as_deref(),
            Some("id=1")
        );
    }

    // ── ThirdPartyCookiePolicy::SameSiteNoneOnly ──────────────────────────────

    #[test]
    fn samesite_none_only_blocks_plain_third_party_cookie() {
        let mut jar = DefaultCookieJar::new().with_policy(ThirdPartyCookiePolicy::SameSiteNoneOnly);
        let resource = url("https://tracker.com/pixel");
        let top = url("https://example.com/");
        // No SameSite=None; Secure - should be blocked.
        let h = headers(&["uid=x; Path=/"]);
        jar.store_response_cookies(&resource, &h, Some(&top));

        assert!(jar
            .get_request_cookies(&resource, Some(&top), SameSiteContext::CrossSite)
            .is_none());
    }

    #[test]
    fn samesite_none_only_allows_samesite_none_secure_cookie() {
        let mut jar = DefaultCookieJar::new().with_policy(ThirdPartyCookiePolicy::SameSiteNoneOnly);
        let resource = url("https://tracker.com/pixel");
        let top = url("https://example.com/");
        let h = headers(&["uid=x; Path=/; SameSite=None; Secure"]);
        jar.store_response_cookies(&resource, &h, Some(&top));

        assert_eq!(
            jar.get_request_cookies(&resource, Some(&top), SameSiteContext::CrossSite)
                .as_deref(),
            Some("uid=x")
        );
    }

    #[test]
    fn samesite_none_without_secure_is_blocked() {
        let mut jar = DefaultCookieJar::new().with_policy(ThirdPartyCookiePolicy::SameSiteNoneOnly);
        let resource = url("https://tracker.com/pixel");
        let top = url("https://example.com/");
        // SameSite=None but missing Secure flag.
        let h = headers(&["uid=x; Path=/; SameSite=None"]);
        jar.store_response_cookies(&resource, &h, Some(&top));

        assert!(jar
            .get_request_cookies(&resource, Some(&top), SameSiteContext::CrossSite)
            .is_none());
    }

    // ── SameSite attribute enforcement ────────────────────────────────────────

    #[test]
    fn strict_cookie_only_sent_same_site() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(&req, &headers(&["s=1; Path=/; SameSite=Strict"]), None);

        assert_eq!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite)
                .as_deref(),
            Some("s=1"),
            "Strict cookie must be sent on same-site requests"
        );
        assert!(
            jar.get_request_cookies(&req, None, SameSiteContext::CrossSiteNavigation)
                .is_none(),
            "Strict cookie must not be sent on cross-site navigation"
        );
        assert!(
            jar.get_request_cookies(&req, None, SameSiteContext::CrossSite)
                .is_none(),
            "Strict cookie must not be sent on cross-site subrequest"
        );
    }

    #[test]
    fn lax_cookie_sent_same_site_and_navigation_only() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(&req, &headers(&["l=1; Path=/; SameSite=Lax"]), None);

        assert_eq!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite)
                .as_deref(),
            Some("l=1"),
            "Lax cookie must be sent on same-site requests"
        );
        assert_eq!(
            jar.get_request_cookies(&req, None, SameSiteContext::CrossSiteNavigation)
                .as_deref(),
            Some("l=1"),
            "Lax cookie must be sent on cross-site top-level navigation"
        );
        assert!(
            jar.get_request_cookies(&req, None, SameSiteContext::CrossSite)
                .is_none(),
            "Lax cookie must not be sent on cross-site subrequest"
        );
    }

    #[test]
    fn no_samesite_attribute_defaults_to_lax() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        // No SameSite attribute - RFC 6265bis defaults to Lax.
        jar.store_response_cookies(&req, &headers(&["n=1; Path=/"]), None);

        assert_eq!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite)
                .as_deref(),
            Some("n=1")
        );
        assert_eq!(
            jar.get_request_cookies(&req, None, SameSiteContext::CrossSiteNavigation)
                .as_deref(),
            Some("n=1")
        );
        assert!(
            jar.get_request_cookies(&req, None, SameSiteContext::CrossSite)
                .is_none(),
            "Cookie with no SameSite must be blocked on cross-site subrequest (Lax default)"
        );
    }

    #[test]
    fn samesite_none_secure_sent_in_all_contexts() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(&req, &headers(&["x=1; Path=/; SameSite=None; Secure"]), None);

        for ctx in [
            SameSiteContext::SameSite,
            SameSiteContext::CrossSiteNavigation,
            SameSiteContext::CrossSite,
        ] {
            assert_eq!(
                jar.get_request_cookies(&req, None, ctx).as_deref(),
                Some("x=1"),
                "SameSite=None; Secure must be sent in all contexts"
            );
        }
    }

    // ── hop_context ──────────────────────────────────────────────────────────

    #[test]
    fn cross_site_navigation_hop_by_post_is_a_cross_site_request() {
        let top = url("https://a.example/");
        let to = url("https://b.example/");
        let ctx = |method: http::Method| hop_context(Some(&top), &to, &[], &method, true);
        assert_eq!(ctx(http::Method::GET), SameSiteContext::CrossSiteNavigation);
        assert_eq!(ctx(http::Method::HEAD), SameSiteContext::CrossSiteNavigation);
        assert_eq!(ctx(http::Method::POST), SameSiteContext::CrossSite);
    }

    #[test]
    fn same_site_hop_by_post_stays_same_site() {
        let top = url("https://a.example/");
        let to = url("https://www.a.example/form");
        assert_eq!(
            hop_context(Some(&top), &to, &[], &http::Method::POST, true),
            SameSiteContext::SameSite
        );
    }

    #[test]
    fn chain_through_another_site_stays_cross_site_on_the_way_back() {
        let top = url("https://a.example/");
        let back = url("https://a.example/landing");
        let chain = [url("https://a.example/start"), url("https://b.example/bounce")];
        assert_eq!(
            hop_context(Some(&top), &back, &chain, &http::Method::GET, true),
            SameSiteContext::CrossSiteNavigation
        );
        assert_eq!(
            hop_context(Some(&top), &back, &chain, &http::Method::GET, false),
            SameSiteContext::CrossSite
        );
        assert_eq!(
            hop_context(Some(&top), &back, &chain[..1], &http::Method::GET, false),
            SameSiteContext::SameSite
        );
    }

    #[test]
    fn lax_cookie_withheld_from_cross_site_post_navigation() {
        let mut jar = DefaultCookieJar::new();
        let site = url("https://b.example/");
        jar.store_response_cookies(&site, &headers(&["lax=1; Path=/; SameSite=Lax; Secure"]), None);
        let top = url("https://a.example/");
        let get = hop_context(Some(&top), &site, &[], &http::Method::GET, true);
        let post = hop_context(Some(&top), &site, &[], &http::Method::POST, true);
        assert_eq!(
            jar.get_request_cookies(&site, Some(&top), get).as_deref(),
            Some("lax=1")
        );
        assert_eq!(jar.get_request_cookies(&site, Some(&top), post), None);
    }

    // ── Domain validation ─────────────────────────────────────────────────────

    /// Canary for the `psl` crate: pins the public-suffix behaviors that `same_site`
    /// and `is_valid_cookie_domain` rely on, so a `psl` upgrade that changes them
    /// fails loudly here instead of silently altering cookie scoping.
    #[test]
    fn psl_dependency_assumptions() {
        let reg = |h: &str| -> Option<String> {
            psl::List
                .domain(h.as_bytes())
                .and_then(|d| std::str::from_utf8(d.as_bytes()).ok().map(str::to_owned))
        };
        // Known registrable domains - psl::List must return the eTLD+1.
        assert_eq!(reg("a.com"), Some("a.com".into()));
        assert_eq!(reg("a.co.uk"), Some("a.co.uk".into())); // co.uk IS a PSL entry
        assert_eq!(reg("a.github.io"), Some("a.github.io".into())); // github.io is a private PSL entry
        assert_eq!(reg("example.com"), Some("example.com".into()));
        // Bare eTLDs - PSL must return None (no registrable portion above the suffix).
        assert_eq!(reg("com"), None);
        assert_eq!(reg("co.uk"), None);
        assert_eq!(reg("github.io"), None);
        // Unknown labels - PSL must also return None (not in the list).
        assert_eq!(reg("localhost"), None);
    }

    #[test]
    fn valid_domain_suffix_is_accepted() {
        assert!(is_valid_cookie_domain("foo.example.com", "example.com"));
        assert!(is_valid_cookie_domain("example.com", "example.com"));
        assert!(is_valid_cookie_domain("a.b.example.com", "example.com"));
    }

    #[test]
    fn domain_not_a_suffix_is_rejected() {
        assert!(!is_valid_cookie_domain("example.com", "other.com"));
        assert!(!is_valid_cookie_domain("foo.example.com", "bar.example.com"));
        assert!(!is_valid_cookie_domain("example.com", "www.example.com")); // more specific
    }

    #[test]
    fn public_suffix_domain_is_rejected() {
        assert!(!is_valid_cookie_domain("foo.com", "com"));
        assert!(!is_valid_cookie_domain("foo.co.uk", "co.uk"));
        assert!(!is_valid_cookie_domain("foo.github.io", "github.io")); // private PSL entry
    }

    #[test]
    fn localhost_domain_is_allowed() {
        assert!(is_valid_cookie_domain("localhost", "localhost"));
    }

    #[test]
    fn invalid_domain_causes_cookie_to_be_dropped() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");

        // Domain is a public suffix - entire cookie must be dropped.
        jar.store_response_cookies(&req, &headers(&["id=1; Path=/; Domain=com"]), None);
        assert!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite).is_none(),
            "cookie with Domain=com must be silently dropped"
        );
    }

    #[test]
    fn cross_domain_cookie_is_dropped() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");

        jar.store_response_cookies(&req, &headers(&["id=1; Path=/; Domain=other.com"]), None);
        assert!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite).is_none(),
            "cookie with Domain=other.com set from example.com must be dropped"
        );
    }

    #[test]
    fn valid_subdomain_cookie_is_stored() {
        let mut jar = DefaultCookieJar::new();
        // Server at foo.example.com sets Domain=example.com - that's valid.
        let req = url("https://foo.example.com/");
        jar.store_response_cookies(&req, &headers(&["s=1; Path=/; Domain=example.com"]), None);

        assert_eq!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite)
                .as_deref(),
            Some("s=1"),
            "cookie with valid Domain superdomain must be stored and returned"
        );
    }

    #[test]
    fn domain_ignores_only_one_leading_dot() {
        let req = url("https://example.com/");
        for (domain, expected) in [
            ("example.com", Some("id=1")),
            (".EXAMPLE.COM", Some("id=1")),
            ("..example.com", None),
        ] {
            let mut jar = DefaultCookieJar::new();
            jar.store_response_cookies(&req, &headers(&[&format!("id=1; Domain={domain}")]), None);
            assert_eq!(
                jar.get_request_cookies(&req, None, SameSiteContext::SameSite)
                    .as_deref(),
                expected,
                "Domain={domain}",
            );
        }
    }

    #[test]
    fn only_the_last_domain_attribute_is_validated() {
        let req = url("https://example.com/");
        for (attributes, expected) in [
            ("Domain=other.com; Domain=example.com", Some("id=1")),
            ("Domain=example.com; Domain=other.com", None),
            (
                "Domain=example.com; Domain=other.com; Domain=.EXAMPLE.COM",
                Some("id=1"),
            ),
            ("Domain=com; Domain=example.com", Some("id=1")),
        ] {
            let mut jar = DefaultCookieJar::new();
            jar.store_response_cookies(&req, &headers(&[&format!("id=1; {attributes}")]), None);
            assert_eq!(
                jar.get_request_cookies(&req, None, SameSiteContext::SameSite)
                    .as_deref(),
                expected,
                "{attributes}",
            );
        }

        // Oversized attributes are ignored, so the previous Domain still applies.
        let mut jar = DefaultCookieJar::new();
        let header = format!(
            "id=1; Domain=example.com; Domain={}",
            "x".repeat(MAX_ATTRIBUTE_VALUE_BYTES + 1)
        );
        jar.store_response_cookies(&req, &headers(&[&header]), None);
        assert_eq!(
            jar.get_request_cookies(&url("https://sub.example.com/"), None, SameSiteContext::SameSite)
                .as_deref(),
            Some("id=1"),
        );
    }

    #[test]
    fn an_empty_last_domain_makes_the_cookie_host_only() {
        let req = url("https://home.example.com/");
        for attributes in [
            "Domain=",
            "Domain=example.com; Domain=",
            "Domain=other.com; Domain=",
            "Domain=example.com; Domain",
            "Domain=example.com; Domain=.",
        ] {
            let mut jar = DefaultCookieJar::new();
            jar.store_response_cookies(&req, &headers(&[&format!("id=1; {attributes}")]), None);
            assert_eq!(
                jar.get_request_cookies(&req, None, SameSiteContext::SameSite)
                    .as_deref(),
                Some("id=1"),
                "{attributes}",
            );
            for other_host in ["https://sibling.example.com/", "https://sub.home.example.com/"] {
                assert!(
                    jar.get_request_cookies(&url(other_host), None, SameSiteContext::SameSite)
                        .is_none(),
                    "{attributes} must not send to {other_host}",
                );
            }
        }
    }

    // ── Secure attribute / HTTP rejection ────────────────────────────────────

    #[test]
    fn secure_cookie_over_http_is_dropped() {
        let mut jar = DefaultCookieJar::new();
        let req = url("http://example.com/"); // plain HTTP
        jar.store_response_cookies(&req, &headers(&["s=1; Path=/; Secure"]), None);
        // Cookie with Secure flag MUST NOT be stored from an HTTP response.
        assert!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite).is_none(),
            "Secure cookie from HTTP must be dropped"
        );
    }

    #[test]
    fn secure_cookie_over_https_is_stored() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(&req, &headers(&["s=1; Path=/; Secure"]), None);
        assert_eq!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite)
                .as_deref(),
            Some("s=1")
        );
    }

    #[test]
    fn non_secure_cookie_over_http_is_stored() {
        let mut jar = DefaultCookieJar::new();
        let req = url("http://example.com/");
        jar.store_response_cookies(&req, &headers(&["n=1; Path=/"]), None);
        assert_eq!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite)
                .as_deref(),
            Some("n=1"),
            "Plain cookie (no Secure flag) must be accepted over HTTP"
        );
    }

    // ── Cookie name prefix enforcement ────────────────────────────────────────

    #[test]
    fn secure_prefix_accepted_with_secure_flag() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(&req, &headers(&["__Secure-tok=x; Path=/; Secure"]), None);
        assert_eq!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite)
                .as_deref(),
            Some("__Secure-tok=x")
        );
    }

    #[test]
    fn secure_prefix_without_secure_flag_is_dropped() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(&req, &headers(&["__Secure-tok=x; Path=/"]), None);
        assert!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite).is_none(),
            "__Secure- without Secure flag must be dropped"
        );
    }

    #[test]
    fn host_prefix_accepted_when_all_conditions_met() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        // Secure + no Domain + Path=/
        jar.store_response_cookies(&req, &headers(&["__Host-sid=1; Path=/; Secure"]), None);
        assert_eq!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite)
                .as_deref(),
            Some("__Host-sid=1")
        );
    }

    #[test]
    fn host_prefix_without_secure_is_dropped() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(&req, &headers(&["__Host-sid=1; Path=/"]), None);
        assert!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite).is_none(),
            "__Host- without Secure must be dropped"
        );
    }

    #[test]
    fn host_prefix_with_domain_attribute_is_dropped() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(
            &req,
            &headers(&["__Host-sid=1; Secure; Path=/; Domain=example.com"]),
            None,
        );
        assert!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite).is_none(),
            "__Host- with Domain attribute must be dropped"
        );
    }

    #[test]
    fn host_prefix_with_non_root_path_is_dropped() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/app/");
        jar.store_response_cookies(&req, &headers(&["__Host-sid=1; Secure; Path=/app"]), None);
        assert!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite).is_none(),
            "__Host- with Path != / must be dropped"
        );
    }

    // ── Expiry / Max-Age ──────────────────────────────────────────────────────

    #[test]
    fn expired_cookie_not_sent() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        // Store a cookie with an expiry in the past (Unix epoch = 1970).
        let h = headers(&["old=1; Path=/; Max-Age=-1"]);
        jar.store_response_cookies(&req, &h, None);

        assert!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite).is_none(),
            "expired cookie must not be sent"
        );
    }

    #[test]
    fn max_age_zero_deletes_existing_cookie() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(&req, &headers(&["tok=abc; Path=/"]), None);
        assert!(jar.get_request_cookies(&req, None, SameSiteContext::SameSite).is_some());

        // Max-Age=0 means delete.
        jar.store_response_cookies(&req, &headers(&["tok=abc; Path=/; Max-Age=0"]), None);
        assert!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite).is_none(),
            "Max-Age=0 must delete the cookie"
        );
    }

    #[test]
    fn future_max_age_cookie_is_sent() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        let h = headers(&["sess=x; Path=/; Max-Age=3600"]);
        jar.store_response_cookies(&req, &h, None);

        assert_eq!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite)
                .as_deref(),
            Some("sess=x"),
            "cookie with future Max-Age must be sent"
        );
    }

    #[test]
    fn session_cookie_is_sent() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        let h = headers(&["s=1; Path=/"]);
        jar.store_response_cookies(&req, &h, None);

        assert_eq!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite)
                .as_deref(),
            Some("s=1"),
            "session cookie (no expires) must always be sent"
        );
    }

    #[test]
    fn max_age_takes_precedence_over_expires() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        // Expires is in the past, but Max-Age is 1 hour from now - Max-Age wins.
        let h = headers(&["t=1; Path=/; Expires=Thu, 01 Jan 1970 00:00:01 GMT; Max-Age=3600"]);
        jar.store_response_cookies(&req, &h, None);

        assert_eq!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite)
                .as_deref(),
            Some("t=1"),
            "Max-Age must override a past Expires date"
        );
    }

    /// RFC 6265bis §5.1.1: the first token of each shape fills its field, whatever the
    /// separators, and the zone is not read.
    #[test]
    fn expires_is_read_with_the_cookie_date_algorithm() {
        for date in [
            "Thu, 01 Jan 1970 00:00:01 GMT",
            "Thu, 01-Jan-1970 00:00:01 GMT",
            "Thursday, 01-Jan-70 00:00:01 GMT",
            "Thu Jan  1 00:00:01 1970",
            "1 jan 1970 0:0:1",
            "Thu, 01 Jan 1970 00:00:01 +0200",
        ] {
            assert_eq!(parse_cookie_date(date), Some(1), "{date}");
        }
        assert_eq!(parse_cookie_date("Sun, 18-Apr-2027 21:06:29 GMT"), Some(1_808_082_389));
        assert_eq!(
            parse_cookie_date("01 Jan 69 00:00:00 GMT"),
            Some(3_124_224_000),
            "69 is 2069"
        );
        assert_eq!(parse_cookie_date("01 Jan 70 00:00:00 GMT"), Some(0), "70 is 1970");
        assert_eq!(parse_cookie_date("Sat, 29 Feb 2020 00:00:00 GMT"), Some(1_582_934_400));
        assert_eq!(parse_cookie_date("Tue, 29 Feb 2000 00:00:00 GMT"), Some(951_782_400));

        for date in [
            "not-a-date",
            "Thu, 01 Jan 1970",
            "Thu, 00 Jan 1970 00:00:00 GMT",
            "Thu, 31 Apr 2025 00:00:00 GMT",
            "Sat, 29 Feb 2025 00:00:00 GMT",
            "Wed, 29 Feb 2100 00:00:00 GMT",
            "Thu, 01 Foo 1970 00:00:00 GMT",
            "Thu, 01 Jan 1600 00:00:00 GMT",
            "Thu, 01 Jan 123 00:00:00 GMT",
            "Thu, 01 Jan 1970 24:00:00 GMT",
        ] {
            assert_eq!(parse_cookie_date(date), None, "{date}");
        }
    }

    /// The usual logout, an `Expires` in the past with dashes and a four-digit year, deletes
    /// the cookie instead of leaving a session cookie behind.
    #[test]
    fn a_past_expires_with_dashes_deletes_the_cookie() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(&req, &headers(&["a=1"]), None);
        jar.store_response_cookies(&req, &headers(&["a=; expires=Thu, 01-Jan-1970 00:00:01 GMT"]), None);

        assert!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite).is_none(),
            "a past Expires must delete the cookie"
        );
    }

    /// A past Expires removes the cookie it matches, as Max-Age=0 does, instead of storing an
    /// expired copy, and stores nothing when no cookie matches.
    #[test]
    fn a_past_expires_stores_no_expired_cookie() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(&req, &headers(&["a=1; Path=/", "b=1; Path=/"]), None);
        jar.store_response_cookies(
            &req,
            &headers(&[
                "a=; Path=/; Expires=Thu, 01 Jan 1970 00:00:01 GMT",
                "never=; Path=/; Expires=Thu, 01 Jan 1970 00:00:01 GMT",
            ]),
            None,
        );

        let names: Vec<&str> = jar.entries["https://example.com"]
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, ["b"], "only the untouched live cookie is left");

        // An origin the response stored nothing for keeps no empty bucket.
        let other = url("https://other.example/");
        jar.store_response_cookies(
            &other,
            &headers(&["gone=; Expires=Thu, 01 Jan 1970 00:00:01 GMT"]),
            None,
        );
        assert!(!jar.entries.contains_key("https://other.example"));
    }

    /// In SameSiteNoneOnly mode a third-party cookie the policy drops cannot delete the
    /// cookie it matches either; one the policy lets through still can.
    #[test]
    fn a_dropped_third_party_cookie_deletes_nothing() {
        let mut jar = DefaultCookieJar::new().with_policy(ThirdPartyCookiePolicy::SameSiteNoneOnly);
        let resource = url("https://tracker.com/pixel");
        let top = url("https://example.com/");
        jar.store_response_cookies(
            &resource,
            &headers(&["uid=x; Path=/; SameSite=None; Secure"]),
            Some(&top),
        );

        let past = "Expires=Thu, 01 Jan 1970 00:00:01 GMT";
        jar.store_response_cookies(&resource, &headers(&[&format!("uid=; Path=/; {past}")]), Some(&top));
        assert_eq!(
            jar.get_request_cookies(&resource, Some(&top), SameSiteContext::CrossSite)
                .as_deref(),
            Some("uid=x"),
            "a cookie the policy drops must not delete uid"
        );

        jar.store_response_cookies(
            &resource,
            &headers(&[&format!("uid=; Path=/; SameSite=None; Secure; {past}")]),
            Some(&top),
        );
        assert!(
            jar.get_request_cookies(&resource, Some(&top), SameSiteContext::CrossSite)
                .is_none(),
            "a cookie the policy allows still deletes uid"
        );
    }

    /// The issue's repro: at the per-origin cap, a logout for a cookie the origin does not
    /// have must not evict the oldest live cookie to make room for a dead one.
    #[test]
    fn a_past_expires_at_the_cap_evicts_no_live_cookie() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        for i in 0..MAX_COOKIES_PER_ORIGIN {
            jar.store_response_cookies(&req, &headers(&[&format!("c{i}=1; Path=/")]), None);
        }
        jar.store_response_cookies(
            &req,
            &headers(&["gone=; Path=/; Expires=Thu, 01 Jan 1970 00:00:01 GMT"]),
            None,
        );

        let cookies = &jar.entries["https://example.com"];
        assert_eq!(cookies.len(), MAX_COOKIES_PER_ORIGIN);
        assert!(cookies.iter().any(|c| c.name == "c0"), "c0 was evicted");
        assert!(!cookies.iter().any(|c| c.name == "gone"), "the dead cookie was stored");
    }

    /// Neither `Expires` nor `Max-Age` keeps a cookie for more than 400 days (RFC 6265bis §5.5).
    #[test]
    fn a_cookie_lives_at_most_400_days() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(
            &req,
            &headers(&[
                "far=1; Expires=Fri, 31 Dec 9999 23:59:59 GMT",
                "long=1; Max-Age=9223372036854775807",
            ]),
            None,
        );

        let limit = OffsetDateTime::now_utc().unix_timestamp() + MAX_COOKIE_LIFETIME_SECS;
        let cookies = &jar.entries["https://example.com"];
        assert_eq!(cookies.len(), 2);
        for cookie in cookies {
            let expires = cookie.expires.expect("a persistent cookie");
            assert!(
                (limit - 60..=limit).contains(&expires),
                "{} expires at {expires}, the limit is {limit}",
                cookie.name
            );
        }
    }

    /// RFC 6265bis §5.6.2: digits, optionally after a `-`, and nothing else. Too many digits
    /// saturate instead of failing.
    #[test]
    fn max_age_is_read_as_delta_seconds() {
        assert_eq!(parse_max_age("3600"), Some(3600));
        assert_eq!(parse_max_age("-1"), Some(-1));
        assert_eq!(parse_max_age("0"), Some(0));
        assert_eq!(parse_max_age("-0"), Some(0));
        assert_eq!(parse_max_age("007"), Some(7));
        assert_eq!(parse_max_age("99999999999999999999"), Some(i64::MAX));
        assert_eq!(parse_max_age("-99999999999999999999"), Some(-i64::MAX));

        for value in ["", "-", "+5", "5x", "5 5", "--5", "5-", "0x10", "1.5", " 5"] {
            assert_eq!(parse_max_age(value), None, "{value:?}");
        }
    }

    /// A Max-Age too large for an `i64` is capped at 400 days, not dropped.
    #[test]
    fn a_huge_max_age_is_capped_at_400_days() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(&req, &headers(&["big=1; Max-Age=99999999999999999999"]), None);

        let limit = OffsetDateTime::now_utc().unix_timestamp() + MAX_COOKIE_LIFETIME_SECS;
        let expires = jar.entries["https://example.com"][0]
            .expires
            .expect("a persistent cookie, not a session one");
        assert!(
            (limit - 60..=limit).contains(&expires),
            "expires at {expires}, the limit is {limit}"
        );
    }

    /// A Max-Age too negative for an `i64` still deletes the cookie.
    #[test]
    fn a_huge_negative_max_age_deletes_the_cookie() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(&req, &headers(&["tok=abc; Path=/"]), None);
        jar.store_response_cookies(
            &req,
            &headers(&["tok=abc; Path=/; Max-Age=-99999999999999999999"]),
            None,
        );

        assert!(
            jar.get_request_cookies(&req, None, SameSiteContext::SameSite).is_none(),
            "a huge negative Max-Age must delete the cookie"
        );
    }

    /// An invalid Max-Age is ignored: the cookie falls back to Expires, or is a session
    /// cookie, and an earlier valid Max-Age still applies.
    #[test]
    fn an_invalid_max_age_is_ignored() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(
            &req,
            &headers(&[
                "plus=1; Max-Age=+5",
                "suffix=1; Max-Age=5x",
                "empty=1; Max-Age=",
                "dash=1; Max-Age=-",
            ]),
            None,
        );
        for cookie in &jar.entries["https://example.com"] {
            assert_eq!(cookie.expires, None, "{} must be a session cookie", cookie.name);
        }

        // The ignored Max-Age does not override the past Expires, so the cookie is deleted.
        jar.store_response_cookies(
            &req,
            &headers(&["plus=1; Max-Age=+5; Expires=Thu, 01 Jan 1970 00:00:01 GMT"]),
            None,
        );
        let cookies = jar
            .get_request_cookies(&req, None, SameSiteContext::SameSite)
            .unwrap_or_default();
        assert!(
            !cookies.contains("plus=1"),
            "Expires must apply when Max-Age is ignored: {cookies}"
        );

        jar.store_response_cookies(&req, &headers(&["kept=1; Max-Age=3600; Max-Age=x"]), None);
        let kept = jar.entries["https://example.com"]
            .iter()
            .find(|c| c.name == "kept")
            .expect("kept is stored");
        assert!(
            kept.expires.is_some(),
            "a later invalid Max-Age must not undo Max-Age=3600"
        );
    }

    /// RFC 6265bis §5.6: an attribute value over 1024 bytes is ignored, whatever the
    /// attribute, and an earlier one of the same name still applies.
    #[test]
    fn an_attribute_value_over_1024_bytes_is_ignored() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/dir/page");
        let digits = "9".repeat(MAX_ATTRIBUTE_VALUE_BYTES + 1);
        let long_path = format!("/{}", "p".repeat(MAX_ATTRIBUTE_VALUE_BYTES));
        jar.store_response_cookies(
            &req,
            &headers(&[
                &format!("a=1; Max-Age=3600; Max-Age={digits}"),
                &format!("b=1; Path=/; Path={long_path}"),
            ]),
            None,
        );
        let cookie = |jar: &DefaultCookieJar, name: &str| {
            jar.entries["https://example.com"]
                .iter()
                .find(|c| c.name == name)
                .cloned()
        };

        let now = OffsetDateTime::now_utc().unix_timestamp();
        let expires = cookie(&jar, "a").and_then(|c| c.expires).expect("a keeps Max-Age=3600");
        assert!(
            (now + 3540..=now + 3600).contains(&expires),
            "expires at {expires}, now is {now}"
        );
        let path = cookie(&jar, "b").and_then(|c| c.path);
        assert_eq!(path.as_deref(), Some("/"), "the long Path must not replace Path=/");

        jar.store_response_cookies(&req, &headers(&[&format!("a=1; Max-Age=-{digits}")]), None);
        assert!(
            cookie(&jar, "a").is_some(),
            "a long negative Max-Age must not delete the cookie"
        );

        // At exactly 1024 bytes the value is still read.
        let value = format!("-{}", "9".repeat(MAX_ATTRIBUTE_VALUE_BYTES - 1));
        jar.store_response_cookies(&req, &headers(&[&format!("a=1; Max-Age={value}")]), None);
        assert!(
            cookie(&jar, "a").is_none(),
            "a 1024-byte Max-Age must still delete the cookie"
        );
    }

    /// A count is not a size: big cookies hit the byte budget first, and the
    /// jar stays well inside the frame its snapshot travels in.
    #[test]
    fn the_jar_is_bounded_in_bytes_too() {
        let mut jar = DefaultCookieJar::new();
        // Part of the bulk sits in an unrecognised SameSite value, which is
        // kept verbatim, so every string the snapshot carries has to count.
        let value = "v".repeat(2000);
        let same_site = "s".repeat(MAX_ATTRIBUTE_VALUE_BYTES);
        for i in 0..MAX_COOKIES_TOTAL {
            let req = url(&format!("https://o{i}.test/"));
            let header = format!("c={value}; Path=/; SameSite={same_site}");
            jar.store_response_cookies(&req, &headers(&[&header]), None);
        }
        let strings: usize = jar
            .entries
            .values()
            .flatten()
            .map(|c| {
                c.name.len()
                    + c.value.len()
                    + c.path.as_deref().map_or(0, str::len)
                    + c.domain.as_deref().map_or(0, str::len)
                    + c.same_site.as_deref().map_or(0, str::len)
            })
            .sum();
        let bytes: usize = jar.entries.values().flatten().map(cookie_bytes).sum();
        let count: usize = jar.entries.values().map(Vec::len).sum();
        assert!(bytes <= MAX_JAR_BYTES, "{bytes} bytes kept");
        assert!(strings <= MAX_JAR_BYTES, "{strings} bytes of strings kept");
        assert!(count < MAX_COOKIES_TOTAL, "the byte budget bit first: {count} kept");
        assert!(count > 1000, "and still holds a jar's worth: {count}");
    }

    fn stored(name: &str, value: &str, created_at: i64) -> Cookie {
        Cookie {
            name: name.into(),
            value: value.into(),
            path: Some("/".into()),
            domain: None,
            secure: false,
            expires: None,
            same_site: None,
            http_only: false,
            created_at,
        }
    }

    /// A jar read back from a file that no `Set-Cookie` could have built:
    /// one origin far past its limit, an expired cookie, and one too big for
    /// a cookie line. The origin keeps its newest; the other two go.
    #[test]
    fn a_restored_origin_is_held_to_its_limits() {
        let mut jar = DefaultCookieJar::new();
        let big: Vec<Cookie> = (0..500).map(|i| stored(&format!("c{i}"), "v", i)).collect();
        jar.entries.insert("https://big.test".into(), big);
        let mut expired = stored("old", "v", 1_000);
        expired.expires = Some(1);
        jar.entries.insert(
            "https://odd.test".into(),
            vec![expired, stored("huge", &"v".repeat(MAX_COOKIE_BYTES), 1_001)],
        );

        jar.enforce_limits();

        let big = &jar.entries["https://big.test"];
        assert_eq!(big.len(), MAX_COOKIES_PER_ORIGIN);
        assert!(big.iter().all(|c| c.created_at >= 500 - MAX_COOKIES_PER_ORIGIN as i64));
        assert!(
            !jar.entries.contains_key("https://odd.test"),
            "expired and oversized both go"
        );
    }

    /// A file from a build without the 400-day cap: a later expiry is brought down to it, an
    /// earlier one and a session cookie are left alone.
    #[test]
    fn a_restored_cookie_lives_at_most_400_days() {
        let mut jar = DefaultCookieJar::new();
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let mut far = stored("far", "v", 0);
        far.expires = Some(4_102_444_800); // 2100-01-01
        let mut near = stored("near", "v", 1);
        near.expires = Some(now + 3600);
        jar.entries
            .insert("https://example.com".into(), vec![far, near, stored("session", "v", 2)]);

        jar.enforce_limits();

        let limit = OffsetDateTime::now_utc().unix_timestamp() + MAX_COOKIE_LIFETIME_SECS;
        let expires: HashMap<&str, Option<i64>> = jar.entries["https://example.com"]
            .iter()
            .map(|c| (c.name.as_str(), c.expires))
            .collect();
        assert!(expires["far"].is_some_and(|exp| (limit - 60..=limit).contains(&exp)));
        assert_eq!(expires["near"], Some(now + 3600));
        assert_eq!(expires["session"], None);
    }

    /// More origins than a jar holds, and more bytes than its snapshot frame
    /// takes: the jar keeps its newest within both budgets.
    #[test]
    fn a_restored_jar_keeps_its_newest_within_both_budgets() {
        let mut jar = DefaultCookieJar::new();
        jar.entries.insert(
            "https://old.test".into(),
            vec![stored("c", "v", 0), stored("d", "v", 1)],
        );
        for i in 0..MAX_COOKIES_TOTAL {
            jar.entries
                .insert(format!("https://o{i}.test"), vec![stored("c", "v", 10 + i as i64)]);
        }
        jar.enforce_limits();
        let count: usize = jar.entries.values().map(Vec::len).sum();
        assert_eq!(count, MAX_COOKIES_TOTAL);
        assert!(!jar.entries.contains_key("https://old.test"), "the oldest go");

        let mut jar = DefaultCookieJar::new();
        let value = "v".repeat(MAX_COOKIE_BYTES - 1);
        for i in 0..MAX_COOKIES_TOTAL {
            jar.entries
                .insert(format!("https://o{i}.test"), vec![stored("c", &value, i as i64)]);
        }
        jar.enforce_limits();
        let bytes: usize = jar.entries.values().flatten().map(cookie_bytes).sum();
        let count: usize = jar.entries.values().map(Vec::len).sum();
        assert!(bytes <= MAX_JAR_BYTES, "{bytes} bytes kept");
        assert!(count < MAX_COOKIES_TOTAL, "the byte budget bit: {count} kept");
        let oldest_kept = jar.entries.values().flatten().map(|c| c.created_at).min().unwrap();
        assert_eq!(oldest_kept, (MAX_COOKIES_TOTAL - count) as i64, "and kept the newest");
    }

    /// A restored origin already past the per-origin limit comes down to it
    /// on the next store, not down by one.
    #[test]
    fn an_over_full_origin_shrinks_to_the_limit() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        let bucket = jar.entries.entry(req.origin().ascii_serialization()).or_default();
        for i in 0..MAX_COOKIES_PER_ORIGIN + 40 {
            bucket.push(crate::engine::cookies::Cookie {
                name: format!("old{i}"),
                value: "1".into(),
                path: Some("/".into()),
                domain: None,
                secure: false,
                expires: None,
                same_site: None,
                http_only: false,
                created_at: i as i64,
            });
        }
        jar.store_response_cookies(&req, &headers(&["fresh=1; Path=/"]), None);
        let bucket = &jar.entries[&req.origin().ascii_serialization()];
        assert_eq!(bucket.len(), MAX_COOKIES_PER_ORIGIN);
        assert!(bucket.iter().any(|c| c.name == "fresh"));
        assert!(
            bucket.iter().all(|c| c.name == "fresh" || c.created_at >= 41),
            "the oldest went"
        );
    }

    /// Origins are unbounded, so the jar is capped as a whole: past the cap
    /// the oldest cookie anywhere goes, whichever origin it belongs to.
    /// Origins are unbounded, so the jar is capped as a whole - and a page
    /// naming thousands of its own subdomains evicts its own cookies, not
    /// every other site's session.
    #[test]
    fn the_jar_is_capped_over_all_origins_and_a_flooder_evicts_itself() {
        let mut jar = DefaultCookieJar::new();
        let bank = url("https://bank.test/");
        jar.store_response_cookies(&bank, &headers(&["session=1; Path=/"]), None);
        // Creation times are milliseconds: let the session be strictly older.
        std::thread::sleep(std::time::Duration::from_millis(3));
        for i in 0..MAX_COOKIES_TOTAL + 20 {
            let req = url(&format!("https://s{i}.flood.test/"));
            jar.store_response_cookies(&req, &headers(&["c=1; Path=/"]), None);
        }
        let total: usize = jar.entries.values().map(Vec::len).sum();
        assert_eq!(total, MAX_COOKIES_TOTAL, "the jar holds at most the cap");
        assert_eq!(
            jar.get_request_cookies(&bank, None, SameSiteContext::SameSite)
                .as_deref(),
            Some("session=1"),
            "the older session of another site survived the flood"
        );
        let last = url(&format!("https://s{}.flood.test/", MAX_COOKIES_TOTAL + 19));
        assert_eq!(
            jar.get_request_cookies(&last, None, SameSiteContext::SameSite)
                .as_deref(),
            Some("c=1"),
            "the flooder keeps its newest"
        );

        // The victim keeps writing at the cap: its own cookies stay, the
        // flood pays for each one.
        jar.store_response_cookies(&bank, &headers(&["pref=dark; Path=/", "lang=nl; Path=/"]), None);
        let banks = jar
            .get_request_cookies(&bank, None, SameSiteContext::SameSite)
            .unwrap_or_default();
        for name in ["session=1", "pref=dark", "lang=nl"] {
            assert!(
                banks.contains(name),
                "{name} missing from {banks:?} after writing at the cap"
            );
        }
        let total: usize = jar.entries.values().map(Vec::len).sum();
        assert_eq!(total, MAX_COOKIES_TOTAL);
    }

    /// A full origin makes room from its expired cookies before it evicts a
    /// live one.
    #[test]
    fn a_full_origin_drops_expired_cookies_before_live_ones() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        for i in 0..MAX_COOKIES_PER_ORIGIN - 1 {
            jar.store_response_cookies(&req, &headers(&[&format!("live{i}=1; Path=/")]), None);
        }
        // The newest cookie, and already expired.
        jar.entries
            .entry(req.origin().ascii_serialization())
            .or_default()
            .push(crate::engine::cookies::Cookie {
                name: "stale".into(),
                value: "old".into(),
                path: Some("/".into()),
                domain: None,
                secure: false,
                expires: Some(1),
                same_site: None,
                http_only: false,
                created_at: i64::MAX,
            });
        jar.store_response_cookies(&req, &headers(&["fresh=1; Path=/"]), None);

        let cookies = jar
            .get_request_cookies(&req, None, SameSiteContext::SameSite)
            .unwrap_or_default();
        assert!(
            cookies.contains("live0=1"),
            "a live cookie was evicted while an expired one stayed"
        );
        assert!(cookies.contains("fresh=1"));
    }

    #[test]
    fn purge_expired_removes_stale_cookies() {
        let mut jar = DefaultCookieJar::new();
        let req = url("https://example.com/");
        jar.store_response_cookies(&req, &headers(&["good=1; Path=/; Max-Age=3600"]), None);
        // Manually insert an already-expired cookie to simulate time passing.
        jar.entries
            .entry(req.origin().ascii_serialization())
            .or_default()
            .push(crate::engine::cookies::Cookie {
                name: "stale".into(),
                value: "old".into(),
                path: Some("/".into()),
                domain: None,
                secure: false,
                expires: Some(1), // 1970
                same_site: None,
                http_only: false,
                created_at: 0,
            });

        jar.purge_expired();

        let cookies = jar
            .get_request_cookies(&req, None, SameSiteContext::SameSite)
            .unwrap_or_default();
        assert!(cookies.contains("good=1"), "non-expired cookie must survive purge");
        assert!(
            !cookies.contains("stale=old"),
            "expired cookie must be removed by purge"
        );
    }

    #[test]
    fn samesite_none_without_secure_blocked_everywhere() {
        let mut jar = DefaultCookieJar::new();
        let req = url("http://example.com/"); // HTTP, not HTTPS
        jar.store_response_cookies(&req, &headers(&["x=1; Path=/; SameSite=None"]), None);

        for ctx in [
            SameSiteContext::SameSite,
            SameSiteContext::CrossSiteNavigation,
            SameSiteContext::CrossSite,
        ] {
            assert!(
                jar.get_request_cookies(&req, None, ctx).is_none(),
                "SameSite=None without Secure must be blocked everywhere"
            );
        }
    }

    #[test]
    fn cookies_are_listed_with_their_attributes() {
        let mut jar = DefaultCookieJar::new();
        jar.store_response_cookies(
            &url("https://www.example.com/app/page"),
            &headers(&[
                "sid=abc; Domain=example.com; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=3600",
                "theme=dark",
            ]),
            None,
        );
        jar.store_response_cookies(&url("http://other.test/"), &headers(&["a=1"]), None);

        let listed = jar.cookies().unwrap();
        let origins: Vec<&str> = listed.iter().map(|(u, _)| u.as_str()).collect();
        assert_eq!(
            origins,
            [
                "http://other.test/",
                "https://www.example.com/",
                "https://www.example.com/"
            ],
            "sorted by origin"
        );
        let sid = &listed.iter().find(|(_, c)| c.name == "sid").unwrap().1;
        assert_eq!(sid.value, "abc");
        assert_eq!(sid.domain.as_deref(), Some("example.com"));
        assert_eq!(sid.path.as_deref(), Some("/"));
        assert!(sid.secure && sid.http_only);
        assert_eq!(sid.same_site.as_deref(), Some("Strict"));
        assert!(sid.expires.is_some());
        let theme = &listed.iter().find(|(_, c)| c.name == "theme").unwrap().1;
        assert_eq!(theme.domain, None, "host-only");
        assert_eq!(theme.path.as_deref(), Some("/app"), "the default path");
        assert!(!theme.secure && !theme.http_only);
        assert_eq!(theme.expires, None, "a session cookie");
    }

    fn jar_with(origins: &[&str]) -> DefaultCookieJar {
        let mut jar = DefaultCookieJar::new();
        for origin in origins {
            jar.store_response_cookies(&url(origin), &headers(&["k=v"]), None);
        }
        jar
    }

    fn origins_of(jar: &DefaultCookieJar) -> Vec<String> {
        let mut origins: Vec<String> = jar.entries.keys().cloned().collect();
        origins.sort();
        origins
    }

    #[test]
    fn a_site_clear_takes_every_origin_of_the_registrable_domain() {
        let mut jar = jar_with(&[
            "https://example.com/",
            "http://example.com/",
            "https://example.com:8443/",
            "https://a.b.example.com/",
            "https://example.org/",
            "https://notexample.com/",
        ]);
        jar.remove_cookies_for_site("www.example.com");
        assert_eq!(origins_of(&jar), ["https://example.org", "https://notexample.com"]);
    }

    #[test]
    fn a_site_clear_stops_at_a_public_suffix() {
        let mut jar = jar_with(&["https://a.github.io/", "https://b.github.io/", "https://x.a.github.io/"]);
        jar.remove_cookies_for_site("a.github.io");
        assert_eq!(origins_of(&jar), ["https://b.github.io"]);
    }

    #[test]
    fn a_site_clear_of_an_ip_or_localhost_takes_that_host_only() {
        let mut jar = jar_with(&[
            "http://127.0.0.1:8080/",
            "http://127.0.0.2/",
            "http://10.0.0.1/",
            "http://[::1]/",
            "http://localhost:3000/",
            "http://foo.localhost/",
        ]);
        jar.remove_cookies_for_site("127.0.0.1");
        jar.remove_cookies_for_site("localhost");
        assert_eq!(
            origins_of(&jar),
            [
                "http://10.0.0.1",
                "http://127.0.0.2",
                "http://[::1]",
                "http://foo.localhost"
            ]
        );
    }
}
