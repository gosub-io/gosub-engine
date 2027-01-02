//! The proxy in the operating system's settings, read where the http client cannot do it
//! itself: on macOS the sandbox keeps the network process from the service that has them
//! (configd). Elsewhere [`read`] gives `None` and the client reads what there is.
//!
//! Only the HTTP and HTTPS proxy are read, as the client does, and the addresses in the
//! exceptions list. Names in that list, a SOCKS proxy, a proxy configuration file (PAC) and
//! "exclude simple hostnames" are not used.

use crate::net::proxy_vars::Var;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The system's proxies for http and https URLs, and the hosts that go past them as a
/// `NO_PROXY` list.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SystemProxy {
    pub(crate) http: Option<Var>,
    pub(crate) https: Option<Var>,
    pub(crate) bypass: Option<String>,
}

/// A value in the macOS proxy settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Number(i64),
    Text(String),
    List(Vec<String>),
}

/// Settings in place of the system's, for the isolation harness.
#[cfg(feature = "testing")]
static STAND_IN: std::sync::OnceLock<Vec<(&'static str, Value)>> = std::sync::OnceLock::new();

/// Have this process take `settings` for the system's. Only the first call counts.
#[cfg(feature = "testing")]
pub fn stand_in(settings: Vec<(&'static str, Value)>) {
    let _ = STAND_IN.set(settings);
}

/// The system's proxy, `None` where it is left to the http client.
pub(crate) fn read() -> Option<SystemProxy> {
    #[cfg(feature = "testing")]
    if let Some(settings) = STAND_IN.get() {
        return Some(parse(|key| {
            settings.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone())
        }));
    }
    of_the_system()
}

#[cfg(target_os = "macos")]
fn of_the_system() -> Option<SystemProxy> {
    let Some(settings) = gosub_shared::proxy_settings::ProxySettings::read() else {
        log::warn!("the system's proxy settings cannot be read: connecting without a proxy");
        return Some(SystemProxy::default());
    };
    Some(parse(|key| {
        let number = settings.number(key).map(Value::Number);
        number
            .or_else(|| settings.text(key).map(Value::Text))
            .or_else(|| settings.list(key).map(Value::List))
    }))
}

#[cfg(not(target_os = "macos"))]
fn of_the_system() -> Option<SystemProxy> {
    None
}

/// The proxy in the macOS settings `setting` answers, by the keys of
/// `SCDynamicStoreCopyProxies`.
#[cfg_attr(
    not(any(target_os = "macos", feature = "testing")),
    allow(dead_code) // parsed elsewhere by the tests only
)]
fn parse(setting: impl Fn(&str) -> Option<Value>) -> SystemProxy {
    let proxy = |scheme: &str| {
        if setting(&format!("{scheme}Enable")) != Some(Value::Number(1)) {
            return None;
        }
        let Some(Value::Text(host)) = setting(&format!("{scheme}Proxy")) else {
            return None;
        };
        let host = match host.trim() {
            "" => return None,
            host if host.parse::<Ipv6Addr>().is_ok() => format!("[{host}]"),
            host => host.to_string(),
        };
        Some(Var {
            name: format!("the system's {scheme} proxy"),
            value: match setting(&format!("{scheme}Port")) {
                Some(Value::Number(port)) => format!("{host}:{port}"),
                _ => host,
            },
        })
    };
    let entries = match setting("ExceptionsList") {
        Some(Value::List(entries)) => entries,
        _ => Vec::new(),
    };
    let bypass: Vec<String> = entries.iter().filter_map(|entry| bypass_entry(entry.trim())).collect();
    SystemProxy {
        http: proxy("HTTP"),
        https: proxy("HTTPS"),
        bypass: (!bypass.is_empty()).then(|| bypass.join(",")),
    }
}

/// An entry of the exceptions list as a `NO_PROXY` one, which is all the http client takes, for
/// one that means the same there: an address, an address block or `*`. `None` for the others,
/// whose hosts stay on the proxy. A name in `NO_PROXY` covers the names under it too, so
/// `a.test` and `*.a.test` would both send more past the proxy than they say.
fn bypass_entry(entry: &str) -> Option<String> {
    if entry == "*" {
        return Some(entry.to_string());
    }
    let address = entry.parse::<IpAddr>().ok().map(|ip| ip.to_string());
    let listed = address.or_else(|| block(entry));
    if listed.is_none() {
        log::debug!("the system's proxy settings: the exception {entry:?} is not supported, its hosts use the proxy");
    }
    listed
}

/// The address block `entry` names, written out: `169.254/16`, as macOS has it, where the
/// octets left out are zero, or `192.168.*`.
fn block(entry: &str) -> Option<String> {
    if let Some((address, prefix)) = entry.split_once('/') {
        let address = padded(address).map(IpAddr::V4).or_else(|| address.parse().ok())?;
        // Not `+8` or `08`, which `parse` takes.
        let prefix = prefix.parse::<u8>().ok().filter(|bits| bits.to_string() == prefix)?;
        let bits = if address.is_ipv4() { 32 } else { 128 };
        return (prefix <= bits).then(|| format!("{address}/{prefix}"));
    }
    let start = entry.trim_end_matches(".*");
    let is_pattern = start.len() < entry.len() && entry.split('.').count() <= 4;
    let address = padded(start).filter(|_| is_pattern)?;
    Some(format!("{address}/{}", 8 * start.split('.').count()))
}

/// The IPv4 address that starts with the octets in `start`, zeros after them. An octet with a
/// leading zero is none: it can be read as octal.
fn padded(start: &str) -> Option<Ipv4Addr> {
    let missing = 4_usize.checked_sub(start.split('.').count())?;
    format!("{start}{}", ".0".repeat(missing)).parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::protocols::socks::NoProxy;

    fn text(text: &str) -> Value {
        Value::Text(text.into())
    }

    fn parsed(settings: &[(&str, Value)]) -> SystemProxy {
        parse(|key| settings.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone()))
    }

    fn http(settings: &[(&str, Value)]) -> Option<String> {
        parsed(settings).http.map(|var| var.value)
    }

    #[test]
    fn each_scheme_has_its_own_proxy() {
        let on = Value::Number(1);
        let both = parsed(&[
            ("HTTPEnable", on.clone()),
            ("HTTPProxy", text("h.test")),
            ("HTTPPort", Value::Number(3128)),
            ("HTTPSEnable", on.clone()),
            ("HTTPSProxy", text("s.test")),
            ("HTTPSPort", Value::Number(8443)),
        ]);
        assert_eq!(both.http.unwrap().value, "h.test:3128");
        assert_eq!(both.https.unwrap().value, "s.test:8443");
        let one = parsed(&[("HTTPSEnable", on), ("HTTPSProxy", text("s.test"))]);
        assert!(one.http.is_none());
        assert_eq!(one.https.unwrap().value, "s.test");
    }

    /// The settings keep the host of a proxy that was turned off.
    #[test]
    fn a_proxy_that_is_off_or_has_no_host_is_none() {
        let host = ("HTTPProxy", text("h.test"));
        for settings in [
            &[][..],
            std::slice::from_ref(&host),
            &[("HTTPEnable", Value::Number(0)), host.clone()],
            &[("HTTPEnable", text("1")), host.clone()],
            &[("HTTPEnable", Value::Number(1))],
            &[("HTTPEnable", Value::Number(1)), ("HTTPProxy", text(" "))],
            &[("HTTPEnable", Value::Number(1)), ("HTTPProxy", Value::Number(1))],
        ] {
            assert_eq!(http(settings), None, "{settings:?}");
        }
    }

    #[test]
    fn an_ipv6_address_gets_brackets() {
        for (host, value) in [
            ("::1", "[::1]:3128"),
            ("[::1]", "[::1]:3128"),
            ("10.0.0.5", "10.0.0.5:3128"),
        ] {
            let settings = [
                ("HTTPEnable", Value::Number(1)),
                ("HTTPProxy", text(host)),
                ("HTTPPort", Value::Number(3128)),
            ];
            assert_eq!(http(&settings).as_deref(), Some(value));
        }
    }

    fn bypass(entries: &[&str]) -> Option<String> {
        let entries = entries.iter().map(|entry| entry.to_string()).collect();
        parsed(&[("ExceptionsList", Value::List(entries))]).bypass
    }

    #[test]
    fn addresses_in_the_exceptions_list_go_past_the_proxy() {
        for (entry, direct, proxied) in [
            ("127.0.0.1", "127.0.0.1", "127.0.0.2"),
            (" 127.0.0.1 ", "127.0.0.1", "127.0.0.2"),
            ("169.254/16", "169.254.3.4", "169.253.3.4"),
            ("10/8", "10.1.2.3", "11.1.2.3"),
            ("192.168.1.0/24", "192.168.1.9", "192.168.2.9"),
            ("192.168.*", "192.168.7.9", "192.169.7.9"),
            ("10.*.*.*", "10.1.2.3", "11.1.2.3"),
            ("::1", "::1", "::2"),
            ("fe80::/10", "fe80::1", "2001:db8::1"),
        ] {
            let list = NoProxy::parse(&bypass(&[entry]).unwrap());
            assert!(list.covers(direct, 80), "{entry} {direct}");
            for host in [proxied, "a.test"] {
                assert!(!list.covers(host, 80), "{entry} {host}");
            }
        }
        let all = NoProxy::parse(&bypass(&["*"]).unwrap());
        assert!(all.covers("a.test", 80) && all.covers("10.1.2.3", 80));
    }

    /// Left out, so what it stands for stays on the proxy.
    #[test]
    fn an_exception_that_is_no_address_is_left_out() {
        for entry in [
            "",
            "a.test",
            "*.local",
            ".a.test",
            "localhost",
            "*a.test",
            "a.*",
            "*.*",
            "*.",
            "a.test/8",
            "192.168",
            "127.1",
            "127.0.0.1:8080",
            "1.2.3.4.5",
            "1.2.3.4.*",
            "192.168.*.*.*",
            "192.*.1.1",
            "*.168.1.1",
            "256.*",
            "010.0.0.0/8",
            "010.*",
            "192.168.0.0/255.255.0.0",
            "169.254/",
            "/16",
            "169.254/40",
            "169.254/-1",
            "169.254/+16",
            "10/08",
            "fe80::/129",
            "fe80::1%en0",
            "10.0.0.1,*",
            "10/8,*",
            "10.0.0.1 *",
        ] {
            assert_eq!(bypass(&[entry]), None, "{entry}");
        }
        // What macOS has by default.
        assert_eq!(bypass(&["*.local", "169.254/16"]).as_deref(), Some("169.254.0.0/16"));
        assert_eq!(bypass(&[]), None);
        assert_eq!(parsed(&[]).bypass, None);
    }
}
