//! What the resolver is built from: plain data read from the `dns.*` settings, the same on
//! both sides of the network process link.

use crate::cache::{Cache, CacheRules};
use crate::{
    AskFallback, Hickory, Name, OverrideTable, Overrides, Purpose, ResolveError, Resolver, Resolving, Secure, System,
};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Read by the broker, never by the network process: its sandbox may not be able to.
const RESOLV_CONF: &str = "/etc/resolv.conf";
/// The hosts file goes to the network process in the same message as the override table,
/// capped at 16 MiB. Blocklist hosts files run to a few MiB. A full hosts file next to a
/// table of very long names can still go over.
const MAX_HOSTS_LEN: usize = 8 * 1024 * 1024;

/// How names are looked up, and what is wrong with the settings it was read from. Plain
/// data, so the network process gets the same one: it has no settings store, and a resolver
/// cannot cross the link.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DnsConfig {
    /// Where names go that nothing on this side answers. With errors it is the default and
    /// means nothing: [`build`] gives a resolver that refuses them all.
    pub mode: Mode,
    /// Checked before the upstream, in every mode. Empty when `dns.local.enabled` is off.
    pub overrides: OverrideTable,
    /// What the `nameservers`, `doh` and `dot` modes use; the default in `system` mode.
    pub(crate) remote: Remote,
    /// What the cache keeps, in every mode (`dns.cache.*`).
    pub(crate) cache: CacheRules,
    errors: Vec<SettingError>,
    /// What was left out: table entries, a hosts file that could not be read or is too big.
    warnings: Vec<SettingError>,
    /// The system files it was read from, to read again when they change. Only the broker
    /// reads them, so they do not cross the link.
    #[serde(skip)]
    watched: Vec<PathBuf>,
    /// A proxy carries the embedder's connections, so a lookup that falls back to the system's
    /// resolver goes past it. Not a setting: the embedder fills it in, and it only goes into
    /// the question `ask` puts to the user.
    pub proxy: bool,
    /// Something answers the question `ask` puts to the user. Not a setting: the embedder
    /// fills it in. Without it `ask` acts as `off`.
    pub prompt: bool,
}

/// Where the system's resolver files are: the real ones, unless a test gives its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemFiles {
    /// The nameservers `nameservers` mode uses when none are set.
    pub resolv_conf: PathBuf,
    /// Asked before the nameservers when `dns.remote.use_hosts_file` is on.
    pub hosts: PathBuf,
}

impl Default for SystemFiles {
    fn default() -> SystemFiles {
        SystemFiles {
            resolv_conf: PathBuf::from(RESOLV_CONF),
            hosts: PathBuf::from(hosts_path()),
        }
    }
}

/// Where names go that the engine does not answer itself (`dns.mode`).
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Mode {
    /// The operating system's resolver ([`System`]).
    #[default]
    System,
    /// The user's nameservers, or those of `/etc/resolv.conf`, asked directly ([`Hickory`]).
    Nameservers,
    /// One server, over HTTPS ([`Secure`]).
    Doh,
    /// One server, over TLS ([`Secure`]).
    Dot,
}

/// The `dns.remote.*` settings, and the system files they need, read by the broker.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Remote {
    /// Never empty once read in `nameservers` mode: an empty setting means the servers of
    /// `/etc/resolv.conf`. Empty in the other modes.
    pub(crate) nameservers: Vec<SocketAddr>,
    /// The contents of the hosts file; `None` when it is not used.
    pub(crate) hosts: Option<Vec<u8>>,
    pub(crate) timeout: Duration,
    /// Tries after the first.
    pub(crate) retries: usize,
    /// The DoH or DoT server; `None` in the other modes.
    pub(crate) server: Option<Server>,
    /// Certificates (DER) trusted instead of the platform's, for tests.
    pub(crate) test_roots: Vec<Vec<u8>>,
}

impl Default for Remote {
    fn default() -> Remote {
        Remote {
            nameservers: Vec::new(),
            hosts: None,
            timeout: Duration::from_secs(2),
            retries: 1,
            server: None,
            test_roots: Vec::new(),
        }
    }
}

/// The DoH or DoT server (`dns.remote.doh.url`, `dns.remote.dot.server`,
/// `dns.remote.bootstrap`, `dns.remote.fallback`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Server {
    /// What the certificate is checked against, and what its addresses are looked up by when
    /// no bootstrap address is given.
    pub(crate) name: String,
    pub(crate) port: u16,
    /// The DoH query path; `None` for DoT.
    pub(crate) path: Option<String>,
    /// Its addresses; empty means look the name up.
    pub(crate) bootstrap: Vec<IpAddr>,
    pub(crate) fallback: Fallback,
}

/// What a lookup does while the DoH or DoT server cannot be reached (`dns.remote.fallback`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Fallback {
    /// It fails.
    Off,
    /// The user is asked whether the system's resolver may answer, once per outage; also when
    /// the server's certificate is rejected.
    Ask,
    /// The system's resolver answers.
    Silent,
}

/// A setting the configuration cannot be built from.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SettingError {
    /// The key, as the settings name it (`dns.mode`).
    pub setting: String,
    /// What is wrong with its value.
    pub problem: String,
}

impl std::fmt::Display for SettingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.setting, self.problem)
    }
}

impl DnsConfig {
    /// The configuration the settings give, with every error in them. `get` returns a
    /// setting's bare value as `gosub_config`'s `Setting::value_string` gives it: a bool as
    /// `true` or `false`, a map as its values joined by `,`, and "" for an unknown key. This
    /// crate does not know the settings store.
    ///
    /// Only the settings the mode uses are read and checked: a half-typed value for another
    /// mode must not make this one fail.
    pub fn from_settings(get: impl Fn(&str) -> String) -> DnsConfig {
        DnsConfig::from_settings_in(get, &SystemFiles::default())
    }

    /// [`DnsConfig::from_settings`], with the system files at `files`.
    pub fn from_settings_in(get: impl Fn(&str) -> String, files: &SystemFiles) -> DnsConfig {
        // One byte past the hosts limit is enough to see a file is over it.
        DnsConfig::read(get, files, |path| read_at_most(path, MAX_HOSTS_LEN + 1))
    }

    /// [`DnsConfig::from_settings`], with `read` in place of reading `/etc/resolv.conf` and
    /// the hosts file from disk.
    pub fn from_settings_and_files(
        get: impl Fn(&str) -> String,
        read: impl Fn(&Path) -> std::io::Result<Vec<u8>>,
    ) -> DnsConfig {
        DnsConfig::read(get, &SystemFiles::default(), read)
    }

    fn read(
        get: impl Fn(&str) -> String,
        files: &SystemFiles,
        read: impl Fn(&Path) -> std::io::Result<Vec<u8>>,
    ) -> DnsConfig {
        let mut config = DnsConfig::default();
        // An unset key gives the schema's default, so the store never hands out "" for one;
        // anything but a known mode is a value this engine cannot honour, from a newer one or
        // typed into the store by hand.
        match get("dns.mode").as_str() {
            "system" => config.mode = Mode::System,
            "nameservers" => {
                config.mode = Mode::Nameservers;
                config.remote = config.read_remote(&get, files, &read);
            }
            "doh" => {
                config.mode = Mode::Doh;
                config.remote = config.read_remote(&get, files, &read);
            }
            "dot" => {
                config.mode = Mode::Dot;
                config.remote = config.read_remote(&get, files, &read);
            }
            other => config.errors.push(SettingError {
                setting: "dns.mode".to_string(),
                problem: format!("'{other}' is not a mode this engine has"),
            }),
        }
        if get("dns.local.enabled") == "true" {
            let (table, warnings) = OverrideTable::parse(&get("dns.local.table"));
            config.overrides = table;
            config.warnings.extend(warnings);
        }
        config.cache = config.read_cache(&get);
        config
    }

    /// The `dns.cache.*` settings. A value outside the schema's range is a warning, and the
    /// cache goes on as without the setting: these say how long names are kept, never where
    /// they go.
    fn read_cache(&mut self, get: &impl Fn(&str) -> String) -> CacheRules {
        let mut rules = CacheRules::default();
        let mut number = |setting: &str, max: u64, instead: &str| {
            let value = get(setting);
            match value.parse::<u64>() {
                Ok(number) if number <= max => Some(number),
                _ => {
                    self.warnings.push(SettingError {
                        setting: setting.to_string(),
                        problem: format!("'{value}' is not a number from 0 to {max}, so {instead}"),
                    });
                    None
                }
            }
        };
        let max_entries = number("dns.cache.max_entries", 1_000_000, "1000 names are kept");
        if let Some(max_entries) = max_entries {
            rules.max_entries = max_entries as usize;
        }
        if get("dns.cache.ttl.override.enabled") == "true" {
            rules.ttl_override =
                number("dns.cache.ttl.override.seconds", 86_400, "the TTL override is off").map(Duration::from_secs);
        }
        rules
    }

    fn read_remote(
        &mut self,
        get: &impl Fn(&str) -> String,
        files: &SystemFiles,
        read: &impl Fn(&Path) -> std::io::Result<Vec<u8>>,
    ) -> Remote {
        let resolv_conf = files.resolv_conf.display().to_string();
        let mut remote = Remote::default();
        let mut skipped = Vec::new();
        let mut error = |setting: &str, problem: String| {
            self.errors.push(SettingError {
                setting: setting.to_string(),
                problem,
            })
        };
        match self.mode {
            Mode::Doh => remote.server = read_server(get, true, &mut error),
            Mode::Dot => remote.server = read_server(get, false, &mut error),
            _ => {}
        }
        let list = match self.mode {
            Mode::Nameservers => get("dns.remote.nameservers"),
            _ => String::new(),
        };
        let entries: Vec<&str> = list.split(',').map(str::trim).filter(|e| !e.is_empty()).collect();
        for entry in &entries {
            match parse_nameserver(entry) {
                Some(addr) => remote.nameservers.push(addr),
                None if matches!(entry.parse(), Ok(SocketAddr::V6(v6)) if v6.scope_id() != 0) => error(
                    "dns.remote.nameservers",
                    format!("'{entry}' has a scope, which a nameserver address cannot keep"),
                ),
                None => error(
                    "dns.remote.nameservers",
                    format!("'{entry}' is not an IP address with an optional port"),
                ),
            }
        }
        if entries.is_empty() && self.mode == Mode::Nameservers {
            // Watched also when it cannot be read: it may come.
            self.watched.push(files.resolv_conf.clone());
            match read(&files.resolv_conf) {
                Err(e) => error(
                    "dns.remote.nameservers",
                    format!("empty, and {resolv_conf} could not be read: {e}"),
                ),
                // Read up to the hosts limit; a cut line could name another server.
                Ok(contents) if contents.len() > MAX_HOSTS_LEN => error(
                    "dns.remote.nameservers",
                    format!("empty, and {resolv_conf} is over 8 MiB"),
                ),
                Ok(contents) => {
                    let (parsed, _) = resolv_conf::Config::parse_with_errors(&contents);
                    for ip in parsed.nameservers {
                        match ip {
                            // Unreachable without its zone, and a nameserver is an IpAddr.
                            resolv_conf::ScopedIp::V6(ip, Some(zone)) => skipped.push(format!("{ip}%{zone}")),
                            ip => remote.nameservers.push(SocketAddr::new(IpAddr::from(ip), 53)),
                        }
                    }
                    if remote.nameservers.is_empty() {
                        error(
                            "dns.remote.nameservers",
                            format!("empty, and {resolv_conf} names no nameserver"),
                        );
                    }
                }
            }
        }
        // The schema's ranges: a value typed into the store by hand can be anything, and a
        // huge timeout overflows hickory's deadline.
        match get("dns.remote.timeout").parse::<u64>() {
            Ok(secs @ 1..=60) => remote.timeout = Duration::from_secs(secs),
            _ => error(
                "dns.remote.timeout",
                format!(
                    "'{}' is not a whole number of seconds from 1 to 60",
                    get("dns.remote.timeout")
                ),
            ),
        }
        match get("dns.remote.retries").parse::<usize>() {
            Ok(retries @ 0..=10) => remote.retries = retries,
            _ => error(
                "dns.remote.retries",
                format!("'{}' is not a number from 0 to 10", get("dns.remote.retries")),
            ),
        }
        for entry in skipped {
            self.warnings.push(SettingError {
                setting: "dns.remote.nameservers".to_string(),
                problem: format!("{resolv_conf} names {entry}, a scoped address that cannot be used, so it is skipped"),
            });
        }
        let hosts = files.hosts.display().to_string();
        if get("dns.remote.use_hosts_file") == "true" {
            self.watched.push(files.hosts.clone());
            match read(&files.hosts) {
                Ok(mut contents) => {
                    if contents.len() > MAX_HOSTS_LEN {
                        // Up to the last whole line that fits.
                        let end = contents[..MAX_HOSTS_LEN]
                            .iter()
                            .rposition(|&b| b == b'\n')
                            .map_or(0, |i| i + 1);
                        contents.truncate(end);
                        self.warnings.push(SettingError {
                            setting: "dns.remote.use_hosts_file".to_string(),
                            problem: format!("{hosts} is over 8 MiB; only its first {end} bytes are used"),
                        });
                    }
                    remote.hosts = Some(contents);
                }
                Err(e) => self.warnings.push(SettingError {
                    setting: "dns.remote.use_hosts_file".to_string(),
                    problem: format!("{hosts} could not be read, so it is not used: {e}"),
                }),
            }
        }
        remote
    }

    /// Trust `der`, a certificate, instead of the platform's trust store when checking the
    /// DoH or DoT server. For tests, whose servers have certificates of their own: on Windows
    /// and macOS the platform verifier still asks the system about an extra root, and rejects
    /// one made by the test.
    #[doc(hidden)]
    pub fn trust_only(&mut self, der: Vec<u8>) {
        self.remote.test_roots.push(der);
    }

    /// The system files this configuration was read from: `/etc/resolv.conf` in `nameservers`
    /// mode without nameservers set, the hosts file when it is used. A change to one of them
    /// changes the configuration.
    pub fn watched(&self) -> &[PathBuf] {
        &self.watched
    }

    /// What is wrong with the settings; empty when the configuration can be built.
    pub fn errors(&self) -> &[SettingError] {
        &self.errors
    }

    /// What was left out, and why: table entries, or (part of) the hosts file.
    pub fn warnings(&self) -> &[SettingError] {
        &self.warnings
    }
}

/// The DoH server from `dns.remote.doh.url`, or the DoT server from `dns.remote.dot.server`,
/// with `dns.remote.bootstrap` and `dns.remote.fallback`. `None` when one of them is wrong;
/// `error` has been told which.
fn read_server(get: &impl Fn(&str) -> String, doh: bool, error: &mut impl FnMut(&str, String)) -> Option<Server> {
    let mut bootstrap = Vec::new();
    let mut ok = true;
    for entry in get("dns.remote.bootstrap")
        .split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        match entry.parse::<IpAddr>() {
            Ok(ip) => bootstrap.push(ip),
            Err(_) => {
                error("dns.remote.bootstrap", format!("'{entry}' is not an IP address"));
                ok = false;
            }
        }
    }
    let fallback = match get("dns.remote.fallback").as_str() {
        "off" => Fallback::Off,
        "ask" => Fallback::Ask,
        "silent" => Fallback::Silent,
        other => {
            error("dns.remote.fallback", format!("'{other}' is not off, ask or silent"));
            ok = false;
            Fallback::Off
        }
    };
    let (setting, value) = if doh {
        ("dns.remote.doh.url", get("dns.remote.doh.url"))
    } else {
        ("dns.remote.dot.server", get("dns.remote.dot.server"))
    };
    let value = value.trim();
    if value.is_empty() {
        let mode = if doh { "doh" } else { "dot" };
        error(setting, format!("empty; {mode} mode needs a server, Gosub picks none"));
        return None;
    }
    // It goes to the network process with the rest of the configuration, in one message.
    if value.len() > MAX_SERVER_LEN {
        error(setting, format!("longer than {MAX_SERVER_LEN} bytes"));
        return None;
    }
    let parsed = if doh { doh_url(value) } else { dot_server(value) };
    let (name, port, path) = match parsed {
        Ok(parsed) => parsed,
        Err(problem) => {
            error(setting, problem);
            return None;
        }
    };
    // A server given as an address needs no lookup.
    if bootstrap.is_empty() {
        if let Ok(ip) = name.parse::<IpAddr>() {
            bootstrap.push(ip);
        }
    }
    ok.then_some(Server {
        name,
        port,
        path: doh.then_some(path),
        bootstrap,
        fallback,
    })
}

/// The longest DoH URL or DoT server name taken.
const MAX_SERVER_LEN: usize = 2048;

/// The server name, port and path of a DoH URL. The errors show only the URL's scheme, host
/// and port: they are logged, and the rest may hold a password or an account's token.
fn doh_url(value: &str) -> Result<(String, u16, String), String> {
    let not_a_url = || "not an https URL with a host".to_string();
    let url = url::Url::parse(value).map_err(|_| not_a_url())?;
    let host = url.host_str().ok_or_else(not_a_url)?;
    let shown = match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    };
    let shown = shown.as_str();
    if url.scheme() != "https" {
        return Err(format!("'{shown}' is not an https URL with a host"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("'{shown}' has a user name or password, which DoH does not use"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(format!("'{shown}' has a query or fragment, which DoH does not use"));
    }
    let name = match url.host() {
        Some(url::Host::Domain(name)) => tls_name(shown, name)?,
        Some(url::Host::Ipv4(ip)) => ip.to_string(),
        // hickory makes the request's authority of the server name, and an IPv6 address
        // there would need brackets that the certificate check cannot take.
        Some(url::Host::Ipv6(_)) => {
            return Err(format!(
                "'{shown}' has an IPv6 address as host, which DoH cannot use: give the server's name, \
                 and its address in dns.remote.bootstrap"
            ))
        }
        None => return Err(not_a_url()),
    };
    match url.port() {
        Some(0) => Err(format!("'{shown}' has port 0")),
        port => Ok((name, port.unwrap_or(443), url.path().to_string())),
    }
}

/// `name`, if TLS can check a certificate against it.
fn tls_name(value: &str, name: &str) -> Result<String, String> {
    match rustls::pki_types::ServerName::try_from(name) {
        Ok(_) => Ok(name.to_string()),
        Err(_) => Err(format!(
            "'{value}' has a host name a certificate cannot be checked against"
        )),
    }
}

/// The server name of a DoT server, which is a host name or an IP address, on port 853.
fn dot_server(value: &str) -> Result<(String, u16, String), String> {
    if let Ok(ip) = value.parse::<IpAddr>() {
        return Ok((ip.to_string(), 853, String::new()));
    }
    let not_a_name = || format!("'{value}' is not a host name or an IP address");
    // The host parser would decode `%` escapes, read `\` as a separator and take a port.
    if value.contains(|c: char| c.is_whitespace() || c.is_control() || "%/\\?#@:[]".contains(c)) {
        return Err(not_a_name());
    }
    match url::Host::parse(value) {
        Ok(url::Host::Domain(name)) => Ok((tls_name(value, &name)?, 853, String::new())),
        Ok(url::Host::Ipv4(ip)) => Ok((ip.to_string(), 853, String::new())),
        _ => Err(not_a_name()),
    }
}

/// The first `limit` bytes of the file at `path`, so a huge file is not read whole.
fn read_at_most(path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut contents = Vec::new();
    std::fs::File::open(path)?
        .take(limit as u64)
        .read_to_end(&mut contents)?;
    Ok(contents)
}

/// The hosts file, where hickory and the system look for it.
fn hosts_path() -> String {
    #[cfg(windows)]
    {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        format!(r"{root}\System32\drivers\etc\hosts")
    }
    #[cfg(not(windows))]
    {
        "/etc/hosts".to_string()
    }
}

/// The two resolvers [`build`] gives, over one upstream: they share its connections and its
/// outage state, which hold no names.
#[derive(Clone)]
pub struct Chains {
    /// Overrides, then the cache, then the upstream.
    pub cached: Arc<dyn Resolver>,
    /// Overrides, then the upstream: nothing it looks up is kept, by this crate. In `system`
    /// mode the operating system may still keep it (systemd-resolved, nscd, the macOS
    /// resolver), and in `doh` and `dot` mode too while their server is unreachable, with a
    /// silent fallback or once the user allowed the fallback.
    pub uncached: Arc<dyn Resolver>,
}

/// The resolvers `config` describes. With errors they refuse every name they are asked with
/// [`ResolveError::Misconfigured`]: never [`System`] instead, or a user who chose an encrypted
/// upstream and mistyped it would resolve in plaintext without knowing. IP literals and
/// `localhost` still answer, as [`lookup`](crate::lookup) never asks a resolver for them. So do
/// the overrides.
pub fn build(config: &DnsConfig) -> Chains {
    build_asking(config, None)
}

/// [`build`], with `ask` to put the question to the user when `dns.remote.fallback` is `ask`
/// and [`DnsConfig::prompt`] is set. Without either, `ask` acts as `off`.
pub fn build_asking(config: &DnsConfig, ask: Option<Arc<dyn AskFallback>>) -> Chains {
    build_asking_with(config, ask, Arc::new(System))
}

/// [`build_asking`], with `system` as the resolver a DoH or DoT lookup falls back to: for tests.
#[doc(hidden)]
pub fn build_asking_with(config: &DnsConfig, ask: Option<Arc<dyn AskFallback>>, system: Arc<dyn Resolver>) -> Chains {
    for warning in &config.warnings {
        log::warn!("dns: {warning}");
    }
    let ask = ask.filter(|_| config.prompt);
    build_over(config, upstream(config, ask, system))
}

/// [`build`], with `upstream` in place of the one `config` names: for tests.
#[doc(hidden)]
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
fn upstream(config: &DnsConfig, ask: Option<Arc<dyn AskFallback>>, system: Arc<dyn Resolver>) -> Arc<dyn Resolver> {
    if config.errors.is_empty() {
        return match config.mode {
            Mode::System => Arc::new(System),
            Mode::Nameservers => match Hickory::new(&config.remote) {
                Ok(hickory) => Arc::new(hickory),
                Err(reason) => {
                    log::error!("dns: the nameservers cannot be used, names will not resolve: {reason}");
                    Arc::new(Misconfigured(reason))
                }
            },
            Mode::Doh | Mode::Dot => {
                match Secure::new(&config.remote, config.mode == Mode::Doh, ask, config.proxy, system) {
                    Ok(secure) => Arc::new(secure),
                    Err(reason) => {
                        log::error!("dns: the DNS server cannot be used, names will not resolve: {reason}");
                        Arc::new(Misconfigured(reason))
                    }
                }
            }
        };
    }
    let reason = config
        .errors
        .iter()
        .map(SettingError::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    // Here, where the resolver is built, so once and not for every name.
    log::error!("dns: the settings cannot be used, names will not resolve: {reason}");
    Arc::new(Misconfigured(reason))
}

/// `1.2.3.4`, `1.2.3.4:5353`, `::1` or `[::1]:5353`; port 53 when none is given. Not port 0,
/// and no scope (`[fe80::1%3]:53`): a nameserver is an IP address, so the scope would be lost.
fn parse_nameserver(entry: &str) -> Option<SocketAddr> {
    if let Ok(ip) = entry.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, 53));
    }
    entry.parse::<SocketAddr>().ok().filter(|addr| {
        let scoped = matches!(addr, SocketAddr::V6(v6) if v6.scope_id() != 0);
        addr.port() != 0 && !scoped
    })
}

/// Refuses every name: the settings it was to be built from are wrong.
struct Misconfigured(String);

impl Resolver for Misconfigured {
    fn resolve(&self, _name: &Name, _purpose: Purpose) -> Resolving {
        let error = ResolveError::Misconfigured(self.0.clone());
        Box::pin(async move { Err(error) })
    }

    fn flush(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lookup, Source};
    use parking_lot::Mutex;
    use std::collections::HashMap;

    /// Settings as a store would give them: what is set, else the schema default, else "".
    /// Records which keys were read.
    struct Settings {
        values: HashMap<&'static str, &'static str>,
        read: Mutex<Vec<String>>,
    }

    impl Settings {
        fn new(values: &[(&'static str, &'static str)]) -> Settings {
            let mut all = HashMap::from([
                ("dns.mode", "system"),
                ("dns.local.enabled", "true"),
                ("dns.local.table", ""),
                ("dns.remote.nameservers", ""),
                ("dns.remote.timeout", "2"),
                ("dns.remote.retries", "1"),
                ("dns.remote.use_hosts_file", "true"),
                ("dns.remote.doh.url", ""),
                ("dns.remote.dot.server", ""),
                ("dns.remote.bootstrap", ""),
                ("dns.remote.fallback", "off"),
                ("dns.cache.max_entries", "1000"),
                ("dns.cache.ttl.override.enabled", "false"),
                ("dns.cache.ttl.override.seconds", "0"),
            ]);
            all.extend(values.iter().copied());
            Settings {
                values: all,
                read: Mutex::default(),
            }
        }

        fn config(&self) -> DnsConfig {
            DnsConfig::from_settings(|key| {
                self.read.lock().push(key.to_string());
                self.values.get(key).copied().unwrap_or_default().to_string()
            })
        }

        /// [`Settings::config`] with these files in place of the real ones; a file not given
        /// cannot be read. Records the paths read.
        fn config_with(&self, files: &[(&str, &str)], opened: &Mutex<Vec<String>>) -> DnsConfig {
            DnsConfig::from_settings_and_files(
                |key| self.values.get(key).copied().unwrap_or_default().to_string(),
                |path| {
                    let path = path.to_string_lossy().into_owned();
                    opened.lock().push(path.clone());
                    files
                        .iter()
                        .find(|(name, _)| *name == path)
                        .map(|(_, contents)| contents.as_bytes().to_vec())
                        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                },
            )
        }
    }

    fn errors(config: &DnsConfig) -> Vec<String> {
        config.errors().iter().map(ToString::to_string).collect()
    }

    #[test]
    fn nameservers_are_addresses_with_an_optional_port() {
        let settings = Settings::new(&[
            ("dns.mode", "nameservers"),
            (
                "dns.remote.nameservers",
                "192.0.2.1, 192.0.2.2:5353,::1,[2001:db8::1]:5353",
            ),
            ("dns.remote.use_hosts_file", "false"),
        ]);
        let opened = Mutex::default();
        let config = settings.config_with(&[], &opened);
        assert!(config.errors().is_empty(), "{:?}", config.errors());
        assert_eq!(config.mode, Mode::Nameservers);
        let want: Vec<SocketAddr> = ["192.0.2.1:53", "192.0.2.2:5353", "[::1]:53", "[2001:db8::1]:5353"]
            .iter()
            .map(|a| a.parse().unwrap())
            .collect();
        assert_eq!(config.remote.nameservers, want);
        assert_eq!(config.remote.timeout, Duration::from_secs(2));
        assert_eq!(config.remote.retries, 1);
        assert!(opened.lock().is_empty(), "{:?}", opened.lock());
    }

    #[test]
    fn a_nameserver_that_is_no_address_is_named() {
        for entry in [
            "dns.example",
            "192.0.2.1:dns",
            "[::1]",
            "192.0.2.1:99999",
            "192.0.2.1:0",
        ] {
            let settings = Settings::new(&[("dns.mode", "nameservers"), ("dns.remote.nameservers", entry)]);
            let config = settings.config_with(&[], &Mutex::default());
            assert_eq!(
                errors(&config),
                [format!(
                    "dns.remote.nameservers: '{entry}' is not an IP address with an optional port"
                )],
                "{entry}"
            );
            let err = futures_util::FutureExt::now_or_never(lookup(&*build(&config).cached, "a.test", Purpose::Page));
            assert!(
                matches!(err, Some(Err(ResolveError::Misconfigured(_)))),
                "{entry}: {err:?}"
            );
        }
    }

    #[test]
    fn a_nameserver_with_a_scope_is_named() {
        let settings = Settings::new(&[
            ("dns.mode", "nameservers"),
            ("dns.remote.nameservers", "[fe80::1%3]:53"),
        ]);
        let config = settings.config_with(&[], &Mutex::default());
        assert_eq!(
            errors(&config),
            ["dns.remote.nameservers: '[fe80::1%3]:53' has a scope, which a nameserver address cannot keep"]
        );
    }

    /// An empty list means the servers of /etc/resolv.conf, as the broker read it.
    #[test]
    fn an_empty_list_takes_the_servers_of_resolv_conf() {
        let settings = Settings::new(&[("dns.mode", "nameservers"), ("dns.remote.use_hosts_file", "false")]);
        let resolv = "# generated\nsearch corp.test\nnameserver 192.0.2.53\nnameserver fe80::1%eth0\nnameserver 2001:db8::53\noptions ndots:2\n";
        let opened = Mutex::default();
        let config = settings.config_with(&[(RESOLV_CONF, resolv)], &opened);
        assert!(config.errors().is_empty(), "{:?}", config.errors());
        let want: Vec<SocketAddr> = ["192.0.2.53:53", "[2001:db8::53]:53"]
            .iter()
            .map(|a| a.parse().unwrap())
            .collect();
        assert_eq!(config.remote.nameservers, want);
        assert_eq!(*opened.lock(), [RESOLV_CONF]);
        // The scoped one is skipped, and said so.
        let warnings: Vec<String> = config.warnings().iter().map(ToString::to_string).collect();
        assert_eq!(
            warnings,
            [format!(
                "dns.remote.nameservers: {RESOLV_CONF} names fe80::1%eth0, a scoped address that cannot be used, so it is skipped"
            )]
        );

        // Only scoped ones: none left.
        let config = settings.config_with(&[(RESOLV_CONF, "nameserver fe80::1%eth0\n")], &Mutex::default());
        assert_eq!(
            errors(&config),
            [format!(
                "dns.remote.nameservers: empty, and {RESOLV_CONF} names no nameserver"
            )]
        );
    }

    #[test]
    fn an_empty_list_without_resolv_conf_servers_is_an_error() {
        let settings = Settings::new(&[("dns.mode", "nameservers")]);
        let config = settings.config_with(&[], &Mutex::default());
        assert_eq!(
            errors(&config),
            [format!(
                "dns.remote.nameservers: empty, and {RESOLV_CONF} could not be read: permission denied"
            )]
        );
        let config = settings.config_with(&[(RESOLV_CONF, "search corp.test\n")], &Mutex::default());
        assert_eq!(
            errors(&config),
            [format!(
                "dns.remote.nameservers: empty, and {RESOLV_CONF} names no nameserver"
            )]
        );
    }

    #[test]
    fn a_resolv_conf_over_the_limit_is_an_error() {
        let settings = Settings::new(&[("dns.mode", "nameservers")]);
        // What from_settings reads of it: one byte past the limit, which ends in 192.0.2.1.
        let mut resolv = "#".repeat(MAX_HOSTS_LEN + 1 - "\nnameserver 192.0.2.1".len());
        resolv.push_str("\nnameserver 192.0.2.10\n");
        let read = &resolv[..MAX_HOSTS_LEN + 1];
        let config = settings.config_with(&[(RESOLV_CONF, read)], &Mutex::default());
        assert_eq!(
            errors(&config),
            [format!(
                "dns.remote.nameservers: empty, and {RESOLV_CONF} is over 8 MiB"
            )]
        );
        assert!(config.remote.nameservers.is_empty());
    }

    #[test]
    fn the_hosts_file_is_read_only_when_it_is_used() {
        let hosts = hosts_path();
        let opened = Mutex::default();
        let on = Settings::new(&[("dns.mode", "nameservers"), ("dns.remote.nameservers", "192.0.2.1")])
            .config_with(&[(hosts.as_str(), "192.0.2.9 h.test\n")], &opened);
        assert_eq!(on.remote.hosts.as_deref(), Some(&b"192.0.2.9 h.test\n"[..]));
        assert_eq!(*opened.lock(), std::slice::from_ref(&hosts));

        let opened = Mutex::default();
        let off = Settings::new(&[
            ("dns.mode", "nameservers"),
            ("dns.remote.nameservers", "192.0.2.1"),
            ("dns.remote.use_hosts_file", "false"),
        ])
        .config_with(&[(hosts.as_str(), "192.0.2.9 h.test\n")], &opened);
        assert_eq!(off.remote.hosts, None);
        assert!(opened.lock().is_empty());

        // Unreadable: a warning, and the nameservers still work.
        let unreadable = Settings::new(&[("dns.mode", "nameservers"), ("dns.remote.nameservers", "192.0.2.1")])
            .config_with(&[], &Mutex::default());
        assert!(unreadable.errors().is_empty());
        assert_eq!(unreadable.remote.hosts, None);
        let warnings: Vec<String> = unreadable.warnings().iter().map(ToString::to_string).collect();
        assert_eq!(
            warnings,
            [format!(
                "dns.remote.use_hosts_file: {hosts} could not be read, so it is not used: permission denied"
            )]
        );
    }

    /// Over the limit only the first whole lines go to the network process.
    #[test]
    fn a_hosts_file_over_the_limit_is_cut_at_a_line() {
        let hosts = hosts_path();
        let line = "192.0.2.9 h.test\n";
        let big = line.repeat(MAX_HOSTS_LEN / line.len() + 10);
        let config = Settings::new(&[("dns.mode", "nameservers"), ("dns.remote.nameservers", "192.0.2.1")])
            .config_with(&[(hosts.as_str(), big.as_str())], &Mutex::default());
        let kept_hosts = config.remote.hosts.as_deref().unwrap();
        let kept = MAX_HOSTS_LEN / line.len() * line.len();
        assert_eq!(kept_hosts.len(), kept);
        assert!(kept_hosts.ends_with(b"\n"));
        let warnings: Vec<String> = config.warnings().iter().map(ToString::to_string).collect();
        assert_eq!(
            warnings,
            [format!(
                "dns.remote.use_hosts_file: {hosts} is over 8 MiB; only its first {kept} bytes are used"
            )]
        );

        // At the limit it is all kept.
        let exact = "#".repeat(MAX_HOSTS_LEN);
        let config = Settings::new(&[("dns.mode", "nameservers"), ("dns.remote.nameservers", "192.0.2.1")])
            .config_with(&[(hosts.as_str(), exact.as_str())], &Mutex::default());
        assert_eq!(config.remote.hosts.as_deref().map(<[u8]>::len), Some(MAX_HOSTS_LEN));
        assert!(config.warnings().is_empty());
    }

    /// Files are read up to the limit only.
    #[test]
    fn a_file_is_read_up_to_the_limit() {
        let path = std::env::temp_dir().join(format!("gosub-dns-read-at-most-{}", std::process::id()));
        std::fs::write(&path, b"0123456789").unwrap();
        let read = read_at_most(&path, 4);
        let whole = read_at_most(&path, 100);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(read.unwrap(), b"0123");
        assert_eq!(whole.unwrap(), b"0123456789");
    }

    #[test]
    fn a_timeout_or_retry_count_that_is_no_number_is_named() {
        let hosts = hosts_path();
        let config = Settings::new(&[
            ("dns.mode", "nameservers"),
            ("dns.remote.nameservers", "192.0.2.1"),
            ("dns.remote.timeout", "0"),
            ("dns.remote.retries", "many"),
            ("dns.remote.use_hosts_file", "false"),
        ])
        .config_with(&[], &Mutex::default());
        assert_eq!(
            errors(&config),
            [
                "dns.remote.timeout: '0' is not a whole number of seconds from 1 to 60",
                "dns.remote.retries: 'many' is not a number from 0 to 10"
            ]
        );
        // Above the range too: a huge timeout would overflow hickory's deadline.
        let config = Settings::new(&[
            ("dns.mode", "nameservers"),
            ("dns.remote.nameservers", "192.0.2.1"),
            ("dns.remote.timeout", "18446744073709551615"),
            ("dns.remote.retries", "11"),
            ("dns.remote.use_hosts_file", "false"),
        ])
        .config_with(&[], &Mutex::default());
        assert_eq!(
            errors(&config),
            [
                "dns.remote.timeout: '18446744073709551615' is not a whole number of seconds from 1 to 60",
                "dns.remote.retries: '11' is not a number from 0 to 10"
            ]
        );
        let config = Settings::new(&[
            ("dns.mode", "nameservers"),
            ("dns.remote.nameservers", "192.0.2.1"),
            ("dns.remote.timeout", "9"),
            ("dns.remote.retries", "0"),
        ])
        .config_with(&[(hosts.as_str(), "")], &Mutex::default());
        assert_eq!(config.remote.timeout, Duration::from_secs(9));
        assert_eq!(config.remote.retries, 0);
    }

    /// `system` mode reads no file and none of the remote settings, so junk there is harmless.
    #[test]
    fn system_mode_reads_no_remote_setting_and_no_file() {
        let settings = Settings::new(&[("dns.remote.nameservers", "junk"), ("dns.remote.timeout", "junk")]);
        let opened = Mutex::default();
        let config = settings.config_with(&[], &opened);
        assert!(config.errors().is_empty());
        assert!(opened.lock().is_empty());
        assert_eq!(config, DnsConfig::default());
    }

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

    #[test]
    fn the_default_settings_give_the_system_resolver() {
        let config = Settings::new(&[]).config();
        assert_eq!(config, DnsConfig::default());
        assert_eq!(config.mode, Mode::System);
        assert!(config.errors().is_empty());
    }

    /// `system` mode reads none of the other modes' settings, so a half-typed DoH URL
    /// leaves it working.
    #[tokio::test]
    async fn system_mode_does_not_check_the_doh_url() {
        let settings = Settings::new(&[("dns.remote.doh.url", "htps:/not a url")]);
        let config = settings.config();
        assert!(config.errors().is_empty(), "{:?}", config.errors());
        assert_eq!(
            *settings.read.lock(),
            [
                "dns.mode",
                "dns.local.enabled",
                "dns.local.table",
                "dns.cache.max_entries",
                "dns.cache.ttl.override.enabled"
            ]
        );
        // Asked past `lookup`, which answers `localhost` without a resolver.
        let Ok(crate::Host::Name(name)) = crate::Host::parse("localhost") else {
            panic!("localhost is a name");
        };
        let answer = build(&config).cached.resolve(&name, Purpose::Page).await.unwrap();
        assert_eq!(answer.source, Source::System);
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

    #[test]
    fn the_table_is_off_with_dns_local_enabled_off() {
        let settings = Settings::new(&[
            ("dns.local.enabled", "false"),
            ("dns.local.table", "a.test=127.0.0.1,junk"),
        ]);
        let config = settings.config();
        assert!(config.overrides.is_empty());
        assert!(config.warnings().is_empty());
        assert_eq!(
            *settings.read.lock(),
            [
                "dns.mode",
                "dns.local.enabled",
                "dns.cache.max_entries",
                "dns.cache.ttl.override.enabled"
            ]
        );
    }

    #[test]
    fn a_setting_error_names_the_setting() {
        let error = SettingError {
            setting: "dns.mode".into(),
            problem: "'doq' is not a mode this engine has".into(),
        };
        assert_eq!(error.to_string(), "dns.mode: 'doq' is not a mode this engine has");
    }

    fn server_of(config: &DnsConfig) -> Server {
        config.remote.server.clone().expect("a server")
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
        // Bound but not listening: the DoH server refuses the connection.
        let closed = tokio::net::TcpSocket::new_v4().unwrap();
        closed.bind((std::net::Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let url: &'static str = format!("https://dns.test:{}/q", closed.local_addr().unwrap().port()).leak();
        let settings = Settings::new(&[
            ("dns.mode", "doh"),
            ("dns.remote.doh.url", url),
            ("dns.remote.bootstrap", "127.0.0.1"),
            ("dns.remote.fallback", "ask"),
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
            let chains = build_asking_with(&config, asker.then(|| ask.clone() as Arc<dyn AskFallback>), system);
            let result = lookup(&*chains.uncached, "a.test", Purpose::Page).await;
            if prompt && asker {
                assert_eq!(result, Err(ResolveError::FallbackPending));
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

    #[test]
    fn doh_takes_the_name_port_and_path_from_the_url() {
        let settings = Settings::new(&[
            ("dns.mode", "doh"),
            ("dns.remote.doh.url", "https://DNS.Example/dns-query"),
            ("dns.remote.bootstrap", "192.0.2.1, 2001:db8::1"),
            ("dns.remote.fallback", "silent"),
        ]);
        let opened = Mutex::default();
        let config = settings.config_with(&[("/etc/hosts", "")], &opened);
        assert!(config.errors().is_empty(), "{:?}", config.errors());
        assert_eq!(config.mode, Mode::Doh);
        assert_eq!(
            server_of(&config),
            Server {
                name: "dns.example".to_string(),
                port: 443,
                path: Some("/dns-query".to_string()),
                bootstrap: vec!["192.0.2.1".parse().unwrap(), "2001:db8::1".parse().unwrap()],
                fallback: Fallback::Silent,
            }
        );
        // resolv.conf is nameservers mode's: not read here.
        assert_eq!(*opened.lock(), [hosts_path()]);

        let settings = Settings::new(&[
            ("dns.mode", "doh"),
            ("dns.remote.doh.url", "https://dns.example:8443/q"),
        ]);
        let config = settings.config();
        assert_eq!(
            (server_of(&config).port, server_of(&config).path),
            (8443, Some("/q".to_string()))
        );
        assert_eq!(server_of(&config).fallback, Fallback::Off);
        assert!(!settings.read.lock().iter().any(|key| key == "dns.remote.nameservers"));
        assert!(!settings.read.lock().iter().any(|key| key == "dns.remote.dot.server"));
    }

    #[test]
    fn dot_takes_a_name_on_port_853() {
        for (value, name) in [
            ("dns.example", "dns.example"),
            ("DNS.Example.", "dns.example."),
            ("2001:db8::1", "2001:db8::1"),
            ("192.0.2.1", "192.0.2.1"),
        ] {
            let settings = Settings::new(&[("dns.mode", "dot"), ("dns.remote.dot.server", value)]);
            let config = settings.config();
            assert!(config.errors().is_empty(), "{value}: {:?}", config.errors());
            assert_eq!(config.mode, Mode::Dot);
            let got = server_of(&config);
            assert_eq!((got.name.as_str(), got.port, got.path), (name, 853, None), "{value}");
            assert!(!settings.read.lock().iter().any(|key| key == "dns.remote.doh.url"));
        }
    }

    /// A server given as an address needs no lookup: it is its own bootstrap address. The
    /// certificate is still checked against what was typed.
    #[test]
    fn a_server_given_as_an_address_is_its_own_bootstrap() {
        let settings = Settings::new(&[
            ("dns.mode", "doh"),
            ("dns.remote.doh.url", "https://192.0.2.7/dns-query"),
        ]);
        let server = server_of(&settings.config());
        assert_eq!(server.name, "192.0.2.7");
        assert_eq!(server.bootstrap, ["192.0.2.7".parse::<IpAddr>().unwrap()]);

        let settings = Settings::new(&[
            ("dns.mode", "dot"),
            ("dns.remote.dot.server", "192.0.2.7"),
            ("dns.remote.bootstrap", "192.0.2.8"),
        ]);
        assert_eq!(
            server_of(&settings.config()).bootstrap,
            ["192.0.2.8".parse::<IpAddr>().unwrap()]
        );
    }

    /// Each wrong value is named with its setting; the resolver then refuses every name, but
    /// the overrides still answer.
    #[tokio::test]
    async fn a_wrong_doh_or_dot_setting_is_named() {
        let long_url: &'static str = format!("https://dns.example/{}", "a".repeat(2029)).leak();
        let cases: &[(&[(&'static str, &'static str)], &str)] = &[
            (
                &[("dns.mode", "doh")],
                "dns.remote.doh.url: empty; doh mode needs a server, Gosub picks none",
            ),
            (
                &[("dns.mode", "dot")],
                "dns.remote.dot.server: empty; dot mode needs a server, Gosub picks none",
            ),
            (
                &[
                    ("dns.mode", "doh"),
                    ("dns.remote.doh.url", "http://dns.example/dns-query"),
                ],
                "dns.remote.doh.url: 'http://dns.example' is not an https URL with a host",
            ),
            (
                &[("dns.mode", "doh"), ("dns.remote.doh.url", "dns.example/dns-query")],
                "dns.remote.doh.url: not an https URL with a host",
            ),
            (
                &[("dns.mode", "doh"), ("dns.remote.doh.url", "https://user@dns.example/q")],
                "dns.remote.doh.url: 'https://dns.example' has a user name or password, which DoH does not use",
            ),
            (
                &[("dns.mode", "doh"), ("dns.remote.doh.url", "https://dns.example/q?x=1")],
                "dns.remote.doh.url: 'https://dns.example' has a query or fragment, which DoH does not use",
            ),
            (
                &[("dns.mode", "doh"), ("dns.remote.doh.url", "https://dns.example:0/q")],
                "dns.remote.doh.url: 'https://dns.example:0' has port 0",
            ),
            (
                &[("dns.mode", "doh"), ("dns.remote.doh.url", "https://[2001:db8::1]/dns-query")],
                "dns.remote.doh.url: 'https://[2001:db8::1]' has an IPv6 address as host, which DoH cannot use: give the server's name, and its address in dns.remote.bootstrap",
            ),
            (
                &[("dns.mode", "doh"), ("dns.remote.doh.url", "https://dns..example/q")],
                "dns.remote.doh.url: 'https://dns..example' has a host name a certificate cannot be checked against",
            ),
            (
                &[("dns.mode", "doh"), ("dns.remote.doh.url", "https://-dns.example/q")],
                "dns.remote.doh.url: 'https://-dns.example' has a host name a certificate cannot be checked against",
            ),
            (
                &[("dns.mode", "dot"), ("dns.remote.dot.server", "dns..example")],
                "dns.remote.dot.server: 'dns..example' has a host name a certificate cannot be checked against",
            ),
            (
                &[("dns.mode", "dot"), ("dns.remote.dot.server", "*.example")],
                "dns.remote.dot.server: '*.example' has a host name a certificate cannot be checked against",
            ),
            (
                &[("dns.mode", "dot"), ("dns.remote.dot.server", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.example")],
                "dns.remote.dot.server: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.example' has a host name a certificate cannot be checked against",
            ),
            (
                &[("dns.mode", "doh"), ("dns.remote.doh.url", long_url)],
                "dns.remote.doh.url: longer than 2048 bytes",
            ),
            (
                &[("dns.mode", "dot"), ("dns.remote.dot.server", "dns.example/x")],
                "dns.remote.dot.server: 'dns.example/x' is not a host name or an IP address",
            ),
            (
                &[("dns.mode", "dot"), ("dns.remote.dot.server", "dns example")],
                "dns.remote.dot.server: 'dns example' is not a host name or an IP address",
            ),
            (
                &[("dns.mode", "dot"), ("dns.remote.dot.server", "dns.example:853")],
                "dns.remote.dot.server: 'dns.example:853' is not a host name or an IP address",
            ),
            (
                &[("dns.mode", "dot"), ("dns.remote.dot.server", "dns.example\\x")],
                "dns.remote.dot.server: 'dns.example\\x' is not a host name or an IP address",
            ),
            (
                &[("dns.mode", "dot"), ("dns.remote.dot.server", "dns.exa%6dple")],
                "dns.remote.dot.server: 'dns.exa%6dple' is not a host name or an IP address",
            ),
            (
                &[("dns.mode", "dot"), ("dns.remote.dot.server", "dns\texample")],
                "dns.remote.dot.server: 'dns\texample' is not a host name or an IP address",
            ),
            (
                &[("dns.mode", "dot"), ("dns.remote.dot.server", "[2001:db8::1]")],
                "dns.remote.dot.server: '[2001:db8::1]' is not a host name or an IP address",
            ),
            (
                &[
                    ("dns.mode", "dot"),
                    ("dns.remote.dot.server", "dns.example"),
                    ("dns.remote.bootstrap", "192.0.2.1,dns.example"),
                ],
                "dns.remote.bootstrap: 'dns.example' is not an IP address",
            ),
            (
                &[
                    ("dns.mode", "doh"),
                    ("dns.remote.doh.url", "https://dns.example/q"),
                    ("dns.remote.fallback", "never"),
                ],
                "dns.remote.fallback: 'never' is not off, ask or silent",
            ),
        ];
        for (values, want) in cases {
            let mut values = values.to_vec();
            values.push(("dns.local.table", "pinned.test=192.0.2.9"));
            let config = Settings::new(&values).config();
            assert_eq!(errors(&config), [want.to_string()], "{values:?}");
            let resolver = build(&config).cached;
            let err = lookup(&*resolver, "a.test", Purpose::Page).await.unwrap_err();
            assert!(matches!(err, ResolveError::Misconfigured(_)), "{values:?}: {err:?}");
            let pinned = lookup(&*resolver, "pinned.test", Purpose::Page).await.unwrap();
            assert_eq!(pinned.source, Source::Override, "{values:?}");
        }
    }

    /// A password or token in a rejected DoH URL, in the path too, is in no error: the errors
    /// are logged.
    #[tokio::test]
    async fn a_rejected_doh_url_does_not_show_its_secret() {
        for url in [
            "https://user:s3cret@dns.example/q",
            "http://user:s3cret@dns.example/q",
            "https://dns.example/q?key=s3cret",
            "https://dns.example/q#s3cret",
            "https://user:s3cret@dns..example/q",
            "https://user:s3cret@[2001:db8::1]/q",
            "https://user:s3cret@dns.example:0/q",
            "https://user:s3cret@dns example/q",
            "http://dns.example/s3cret",
            "https://dns.example/s3cret?x=1",
            "https://dns..example/s3cret",
            "https://dns.example:0/s3cret",
        ] {
            let config = Settings::new(&[("dns.mode", "doh"), ("dns.remote.doh.url", url)]).config();
            let errors = errors(&config);
            assert_eq!(errors.len(), 1, "{url}: {errors:?}");
            assert!(!errors[0].contains("s3cret"), "{url}: {errors:?}");
            let err = lookup(&*build(&config).cached, "a.test", Purpose::Page)
                .await
                .unwrap_err();
            assert!(!err.to_string().contains("s3cret"), "{url}: {err}");
        }
    }

    /// The system files come from where `SystemFiles` says, and `watched` names those the
    /// configuration read: resolv.conf only for nameservers mode without nameservers, the
    /// hosts file only in a mode that asks a server and with `dns.remote.use_hosts_file`.
    #[test]
    fn the_system_files_read_are_the_ones_watched() {
        let dir = std::env::temp_dir().join(format!("gosub-dns-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let files = SystemFiles {
            resolv_conf: dir.join("resolv.conf"),
            hosts: dir.join("hosts"),
        };
        std::fs::write(&files.resolv_conf, "nameserver 192.0.2.53\n").unwrap();
        std::fs::write(&files.hosts, "127.0.0.1 h.test\n").unwrap();
        let config = |values: &[(&'static str, &'static str)]| {
            let settings = Settings::new(values);
            DnsConfig::from_settings_in(
                |key| settings.values.get(key).copied().unwrap_or_default().to_string(),
                &files,
            )
        };
        let both = [files.resolv_conf.clone(), files.hosts.clone()];
        let nameservers = config(&[("dns.mode", "nameservers")]);
        assert_eq!(nameservers.watched(), both);
        assert_eq!(nameservers.remote.nameservers, ["192.0.2.53:53".parse().unwrap()]);
        assert_eq!(nameservers.remote.hosts.as_deref(), Some(&b"127.0.0.1 h.test\n"[..]));
        type Values = &'static [(&'static str, &'static str)];
        let cases: &[(Values, &[PathBuf])] = &[
            (&[("dns.mode", "system")], &[]),
            (
                &[("dns.mode", "nameservers"), ("dns.remote.use_hosts_file", "false")],
                &both[..1],
            ),
            (
                &[("dns.mode", "nameservers"), ("dns.remote.nameservers", "192.0.2.1")],
                &both[1..],
            ),
            (
                &[
                    ("dns.mode", "nameservers"),
                    ("dns.remote.nameservers", "192.0.2.1"),
                    ("dns.remote.use_hosts_file", "false"),
                ],
                &[],
            ),
            (
                &[("dns.mode", "dot"), ("dns.remote.dot.server", "dns.example")],
                &both[1..],
            ),
        ];
        for (values, watched) in cases {
            assert_eq!(config(values).watched(), *watched, "{values:?}");
        }
        // A file that cannot be read yet is watched: it may come.
        std::fs::remove_file(&files.resolv_conf).unwrap();
        let missing = config(&[("dns.mode", "nameservers"), ("dns.remote.use_hosts_file", "false")]);
        assert_eq!(missing.watched(), &both[..1]);
        assert_eq!(missing.errors().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// nameservers mode reads none of the DoH and DoT settings.
    #[test]
    fn nameservers_mode_does_not_read_the_doh_or_dot_settings() {
        let settings = Settings::new(&[
            ("dns.mode", "nameservers"),
            ("dns.remote.nameservers", "192.0.2.1"),
            ("dns.remote.doh.url", "junk"),
            ("dns.remote.bootstrap", "junk"),
            ("dns.remote.fallback", "junk"),
        ]);
        let config = settings.config();
        assert!(config.errors().is_empty(), "{:?}", config.errors());
        assert_eq!(config.remote.server, None);
        for key in [
            "dns.remote.doh.url",
            "dns.remote.dot.server",
            "dns.remote.bootstrap",
            "dns.remote.fallback",
        ] {
            assert!(!settings.read.lock().contains(&key.to_string()), "{key}");
        }
    }

    /// The cache settings are read in every mode, the override's seconds only with the
    /// override on.
    #[test]
    fn the_cache_settings_are_read_in_every_mode() {
        for mode in [
            &[("dns.mode", "system")][..],
            &[("dns.mode", "nameservers"), ("dns.remote.nameservers", "192.0.2.1")],
            &[("dns.mode", "doq")],
        ] {
            let mut values = mode.to_vec();
            values.extend([
                ("dns.cache.max_entries", "5"),
                ("dns.cache.ttl.override.enabled", "true"),
                ("dns.cache.ttl.override.seconds", "10"),
            ]);
            let config = Settings::new(&values).config_with(&[], &Mutex::default());
            assert_eq!(
                config.cache,
                CacheRules {
                    max_entries: 5,
                    ttl_override: Some(Duration::from_secs(10))
                },
                "{mode:?}"
            );
        }
        let settings = Settings::new(&[
            ("dns.cache.ttl.override.enabled", "false"),
            ("dns.cache.ttl.override.seconds", "10"),
        ]);
        assert_eq!(settings.config().cache, CacheRules::default());
        assert!(!settings
            .read
            .lock()
            .contains(&"dns.cache.ttl.override.seconds".to_string()));
    }

    /// A cache setting out of its range keeps the default, with a warning: it is no reason to
    /// stop resolving.
    #[test]
    fn a_cache_setting_out_of_range_is_a_warning() {
        let config = Settings::new(&[
            ("dns.cache.max_entries", "1000001"),
            ("dns.cache.ttl.override.enabled", "true"),
            ("dns.cache.ttl.override.seconds", "-1"),
        ])
        .config();
        assert!(config.errors().is_empty(), "{:?}", config.errors());
        assert_eq!(config.cache, CacheRules::default());
        let warnings: Vec<String> = config.warnings().iter().map(ToString::to_string).collect();
        assert_eq!(
            warnings,
            [
                "dns.cache.max_entries: '1000001' is not a number from 0 to 1000000, so 1000 names are kept",
                "dns.cache.ttl.override.seconds: '-1' is not a number from 0 to 86400, so the TTL override is off"
            ]
        );
    }

    /// Counts what it is asked and how often it is flushed; answers 192.0.2.1 without a TTL.
    #[derive(Default)]
    struct Counting {
        asked: std::sync::atomic::AtomicUsize,
        flushed: std::sync::atomic::AtomicUsize,
    }

    impl Resolver for Counting {
        fn resolve(&self, _name: &Name, _purpose: Purpose) -> Resolving {
            self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                Ok(crate::Answer {
                    addrs: vec!["192.0.2.1:0".parse().unwrap()],
                    valid_until: None,
                    source: Source::Nameserver,
                    cached: false,
                })
            })
        }

        fn flush(&self) {
            self.flushed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl Counting {
        fn asked(&self) -> usize {
            self.asked.load(std::sync::atomic::Ordering::SeqCst)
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
        let upstream = Arc::new(Counting::default());
        let cached = build_over(&config, upstream.clone()).cached;
        lookup(&*cached, "a.test", Purpose::Page).await.unwrap();
        for _ in 0..2 {
            let pinned = lookup(&*cached, "pinned.test", Purpose::Page).await.unwrap();
            assert_eq!(pinned.source, Source::Override);
            assert!(!pinned.cached);
        }
        assert!(lookup(&*cached, "a.test", Purpose::Page).await.unwrap().cached);
        assert_eq!(upstream.asked(), 1);
    }

    /// One upstream under both chains: the cached one asks it once for a name, the other every
    /// time and keeps nothing the cached one could find. The overrides answer in both.
    #[tokio::test]
    async fn build_gives_a_cached_and_an_uncached_chain_over_one_upstream() {
        let config = Settings::new(&[("dns.local.table", "pinned.test=192.0.2.9")]).config();
        let upstream = Arc::new(Counting::default());
        let chains = build_over(&config, upstream.clone());
        for _ in 0..2 {
            let answer = lookup(&*chains.uncached, "a.test", Purpose::Page).await.unwrap();
            assert!(!answer.cached);
        }
        assert_eq!(upstream.asked(), 2);
        assert!(!lookup(&*chains.cached, "a.test", Purpose::Page).await.unwrap().cached);
        assert!(lookup(&*chains.cached, "a.test", Purpose::Page).await.unwrap().cached);
        assert_eq!(upstream.asked(), 3);
        // The uncached chain does not read what the cached one keeps.
        assert!(!lookup(&*chains.uncached, "a.test", Purpose::Page).await.unwrap().cached);
        assert_eq!(upstream.asked(), 4);
        for chain in [&chains.cached, &chains.uncached] {
            let pinned = lookup(&**chain, "pinned.test", Purpose::Page).await.unwrap();
            assert_eq!(pinned.source, Source::Override);
        }
        chains.cached.flush();
        assert_eq!(upstream.flushed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!lookup(&*chains.cached, "a.test", Purpose::Page).await.unwrap().cached);
    }

    /// The overrides sit above the cache: a name the cache holds an upstream answer for is
    /// answered by an override of it.
    #[tokio::test]
    async fn an_override_answers_before_a_cached_answer() {
        let config = Settings::new(&[]).config();
        let upstream = Arc::new(Counting::default());
        let cache = build_over(&config, upstream.clone()).cached;
        lookup(&*cache, "a.test", Purpose::Page).await.unwrap();
        assert!(lookup(&*cache, "a.test", Purpose::Page).await.unwrap().cached);
        let (table, _) = OverrideTable::parse("a.test=192.0.2.9");
        let edited = Overrides::new(table, cache);
        let answer = lookup(&edited, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(answer.source, Source::Override);
        assert_eq!(answer.addrs, ["192.0.2.9:0".parse().unwrap()]);
        assert_eq!(upstream.asked(), 1);
    }
}
