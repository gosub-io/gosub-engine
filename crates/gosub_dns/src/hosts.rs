//! The hosts file as a map from name to addresses. A blocklist hosts file has hundreds of
//! thousands of names, so it holds no more than that: hickory's `Hosts` keeps whole DNS messages.

use cow_utils::CowUtils;
use std::borrow::Cow;
use std::collections::HashMap;
use std::net::IpAddr;

/// The addresses of each name, in the order of the file.
#[derive(Debug, Default)]
pub(crate) struct Hosts(HashMap<Box<str>, Vec<IpAddr>>);

impl Hosts {
    /// Reads lines of an address and its names. A line that does not parse is skipped, as the
    /// system's own resolver does.
    pub(crate) fn parse(contents: &[u8]) -> Hosts {
        let contents = String::from_utf8_lossy(contents);
        let contents = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
        let mut hosts = Hosts::default();
        for line in contents.lines() {
            let line = line.split_once('#').map_or(line, |(line, _comment)| line);
            let mut fields = line.split_whitespace();
            let Some(Ok(ip)) = fields.next().map(str::parse::<IpAddr>) else {
                continue;
            };
            for name in fields.filter_map(key) {
                // Most names have one address: `vec!` makes room for just that one.
                hosts
                    .0
                    .entry(name)
                    .and_modify(|ips| ips.push(ip))
                    .or_insert_with(|| vec![ip]);
            }
        }
        hosts
    }

    /// The addresses of `name`, which is normalized ([`Name`](crate::Name)). IPv6 first, as
    /// for an answer from a nameserver.
    pub(crate) fn addresses(&self, name: &str) -> Vec<IpAddr> {
        let ips = self.0.get(name).map_or(&[][..], Vec::as_slice);
        let (v6, v4): (Vec<IpAddr>, Vec<IpAddr>) = ips.iter().partition(|ip| ip.is_ipv6());
        [v6, v4].concat()
    }
}

/// `name` as a lookup has it: lowercase, without its trailing dot, and in punycode where it is
/// not ASCII. An ASCII label is kept as written, whatever it holds.
fn key(name: &str) -> Option<Box<str>> {
    let name = name.cow_to_lowercase();
    let name = name.strip_suffix('.').unwrap_or(&name);
    // Each label on its own: in a whole name, one right-to-left label makes `1.` next to it
    // an error.
    let labels: Option<Vec<Cow<str>>> = name
        .split('.')
        .map(|label| {
            if label.is_ascii() {
                return Some(label.into());
            }
            let label = idna::domain_to_ascii_cow(label.as_bytes(), idna::AsciiDenyList::STD3).ok()?;
            // U+3002 and the like become a dot, which is no part of a label.
            (!label.contains('.')).then_some(label)
        })
        .collect();
    Some(labels?.join(".").into())
}
