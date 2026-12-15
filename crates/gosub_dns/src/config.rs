//! What the resolver is built from: plain data read from the `dns.*` settings, the same on
//! both sides of the network process link.

use crate::{Name, OverrideTable, Overrides, Purpose, ResolveError, Resolver, Resolving, System};
use std::sync::Arc;

/// How names are looked up, and what is wrong with the settings it was read from. Plain
/// data, so the network process gets the same one: it has no settings store, and a resolver
/// cannot cross the link.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DnsConfig {
    /// Where names go that nothing on this side answers. With errors it is the default and
    /// means nothing: [`build`] gives a resolver that refuses them all.
    pub mode: Mode,
    /// Asked before the mode's upstream, in every mode; empty when `dns.local.enabled` is off.
    pub overrides: OverrideTable,
    errors: Vec<SettingError>,
    /// Entries left out of the table. They do not stop the rest from working.
    warnings: Vec<SettingError>,
}

/// Where names go that the engine does not answer itself (`dns.mode`).
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Mode {
    /// The operating system's resolver ([`System`]).
    #[default]
    System,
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
    /// The configuration the settings give, with every error in them. `get` reads a setting
    /// as a string, as `gosub_config::Config::get_string` does; this crate does not know the
    /// settings store.
    ///
    /// Only the settings the mode uses are read and checked: a half-typed value for another
    /// mode must not make this one fail.
    pub fn from_settings(get: impl Fn(&str) -> String) -> DnsConfig {
        let mut config = DnsConfig::default();
        // An unset key gives the schema's default, so the store never hands out "" for one;
        // anything but a known mode is a value this engine cannot honour, from a newer one or
        // typed into the store by hand.
        match get("dns.mode").as_str() {
            "system" => config.mode = Mode::System,
            other => config.errors.push(SettingError {
                setting: "dns.mode".to_string(),
                problem: format!("'{other}' is not a mode this engine has"),
            }),
        }
        // Every mode answers from the table first.
        if get("dns.local.enabled") == "true" {
            let (table, warnings) = OverrideTable::parse(&get("dns.local.table"));
            config.overrides = table;
            config.warnings = warnings;
        }
        config
    }

    /// What is wrong with the settings; empty when the configuration can be built.
    pub fn errors(&self) -> &[SettingError] {
        &self.errors
    }

    /// What was left out and why; the configuration works without it.
    pub fn warnings(&self) -> &[SettingError] {
        &self.warnings
    }
}

/// The resolver `config` describes. With errors it is one that refuses every name it is asked
/// with [`ResolveError::Misconfigured`]: never [`System`] instead, or a user who chose an
/// encrypted upstream and mistyped it would resolve in plaintext without knowing. IP literals
/// and `localhost` still answer, as [`lookup`](crate::lookup) never asks a resolver for them,
/// and so do the overrides, which need no upstream either.
pub fn build(config: &DnsConfig) -> Arc<dyn Resolver> {
    // Here, where the resolver is built, so once and not for every name.
    for warning in &config.warnings {
        log::warn!("dns: {warning}");
    }
    let upstream = upstream(config);
    if config.overrides.is_empty() {
        return upstream;
    }
    Arc::new(Overrides::new(config.overrides.clone(), upstream))
}

/// What the names no override answers go to.
fn upstream(config: &DnsConfig) -> Arc<dyn Resolver> {
    if config.errors.is_empty() {
        return match config.mode {
            Mode::System => Arc::new(System),
        };
    }
    let reason = config
        .errors
        .iter()
        .map(SettingError::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    log::error!("dns: the settings cannot be used, names will not resolve: {reason}");
    Arc::new(Misconfigured(reason))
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
            ["dns.mode", "dns.local.enabled", "dns.local.table"]
        );
        // Asked past `lookup`, which answers `localhost` without a resolver.
        let Ok(crate::Host::Name(name)) = crate::Host::parse("localhost") else {
            panic!("localhost is a name");
        };
        let answer = build(&config).resolve(&name, Purpose::Page).await.unwrap();
        assert_eq!(answer.source, Source::System);
    }

    /// A mode this engine does not have, as a newer one could have stored, or a store edited
    /// by hand: the setting is named, and nothing falls back to the system resolver.
    #[tokio::test]
    async fn an_unknown_mode_is_an_error_and_only_upstream_lookups_fail() {
        for mode in ["doh", "", "true", "System"] {
            let config = Settings::new(&[("dns.mode", mode)]).config();
            assert_eq!(
                config.errors(),
                [SettingError {
                    setting: "dns.mode".into(),
                    problem: format!("'{mode}' is not a mode this engine has"),
                }],
                "{mode:?}"
            );
            let resolver = build(&config);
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

    /// The table is read in every mode and answers before the upstream. With errors in the
    /// settings it still answers: it needs no upstream, so local development keeps working.
    #[tokio::test]
    async fn the_overrides_answer_whatever_the_mode() {
        for mode in ["system", "doh"] {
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
            let resolver = build(&config);
            let answer = lookup(&*resolver, "a.test", Purpose::Page).await.unwrap();
            assert_eq!(answer.source, Source::Override, "{mode}");
            let blocked = lookup(&*resolver, "b.test", Purpose::Page).await.unwrap_err();
            assert_eq!(blocked, ResolveError::Blocked, "{mode}");
        }
        let config = Settings::new(&[("dns.mode", "doh"), ("dns.local.table", "a.test=127.0.0.1")]).config();
        let err = lookup(&*build(&config), "other.test", Purpose::Page).await.unwrap_err();
        assert!(matches!(err, ResolveError::Misconfigured(_)), "{err:?}");
        // A bad entry is no error: the configuration is still built as asked.
        assert!(Settings::new(&[("dns.local.table", "junk")])
            .config()
            .errors()
            .is_empty());
    }

    #[tokio::test]
    async fn the_table_is_off_with_dns_local_enabled_off() {
        let settings = Settings::new(&[
            ("dns.local.enabled", "false"),
            ("dns.local.table", "a.test=127.0.0.1,junk"),
        ]);
        let config = settings.config();
        assert!(config.overrides.is_empty());
        assert!(config.warnings().is_empty());
        assert_eq!(*settings.read.lock(), ["dns.mode", "dns.local.enabled"]);
    }

    #[test]
    fn a_setting_error_names_the_setting() {
        let error = SettingError {
            setting: "dns.mode".into(),
            problem: "'doh' is not a mode this engine has".into(),
        };
        assert_eq!(error.to_string(), "dns.mode: 'doh' is not a mode this engine has");
    }
}
