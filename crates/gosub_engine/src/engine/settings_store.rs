//! The engine's built-in settings schema.
//!
//! `gosub_config` provides the configuration *machinery* but is agnostic of which settings exist.
//! The engine owns the schema: the set of known keys with their types, defaults, constraints and
//! descriptions. It lives in two embedded files - `settings.json` (engine settings) and
//! `useragent-settings.json` (user-agent settings, merged under the `useragent` namespace) - which
//! are parsed here into the [`SettingInfo`] lists that seed a [`Config`].

use gosub_config::settings::{Choice, Constraint, Replaces, Setting, SettingInfo, SettingKind, Special};
use gosub_config::Config;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::str::FromStr;

/// The engine's own settings schema (network, rendering, …), embedded for easy editing.
const SETTINGS_JSON: &str = include_str!("settings.json");

/// The user-agent / client settings schema. Defined with keys *relative* to the user agent (e.g.
/// `tab.close_button`); merged into the engine config under the `useragent` namespace, becoming
/// `useragent.tab.close_button`. Kept here for now; intended to move to a dedicated client crate,
/// which would then `merge` it in itself.
const USERAGENT_SETTINGS_JSON: &str = include_str!("useragent-settings.json");

/// Namespace the user-agent settings are merged under.
const USERAGENT_NAMESPACE: &str = "useragent";

/// One entry as written in `settings.json`. Unknown fields are refused, so a misspelt one
/// fails the schema test instead of being ignored.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonEntry {
    key: String,
    #[serde(rename = "type")]
    _entry_type: String,
    default: String,
    description: String,
    /// Optional comma-separated list of allowed values or ranges (e.g. `left,right` or `-1,0-9999`).
    #[serde(default)]
    values: Option<String>,
    /// What the value means beyond its type: `color` or `size`.
    #[serde(default)]
    kind: Option<String>,
    /// Label and description per enum value, keyed by the value.
    #[serde(default)]
    choices: HashMap<String, JsonChoice>,
    /// The key this one was renamed from, with the factor an old unsigned value is scaled by.
    #[serde(default)]
    replaces: Option<JsonReplaces>,
    /// A short title for the setting.
    #[serde(default)]
    label: Option<String>,
    /// The unit of a number (`px`, `ms`).
    #[serde(default)]
    unit: Option<String>,
    /// Names for special values, keyed by the value as written after the type prefix (`"0"`).
    #[serde(default)]
    special: HashMap<String, String>,
    /// Read once, so a change needs a restart.
    #[serde(default)]
    restart: bool,
}

/// One entry of `choices`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonChoice {
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

/// The `replaces` field.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonReplaces {
    key: String,
    #[serde(default = "no_scale")]
    scale: usize,
}

fn no_scale() -> usize {
    1
}

/// Builds a [`Config`] (in-memory) seeded with the engine's built-in settings schema.
///
/// The schema is embedded at build time and validated by tests, so parsing never fails in
/// practice; should it ever fail, this logs the error and returns an empty schema rather than
/// aborting engine construction.
#[must_use]
pub fn default_config() -> Config {
    let config = Config::new(schema_from(SETTINGS_JSON, "settings.json"));

    // User-agent settings live in their own schema and are folded in under a namespace.
    let user_agent = Config::new(schema_from(USERAGENT_SETTINGS_JSON, "useragent-settings.json"));
    config.merge(&user_agent, USERAGENT_NAMESPACE);

    config
}

/// Parses an embedded schema file, logging and returning an empty schema on failure (the files are
/// validated by tests, so this never happens in practice).
fn schema_from(json: &str, name: &str) -> Vec<SettingInfo> {
    parse_schema(json).unwrap_or_else(|err| {
        log::error!("built-in {name} is invalid, skipping it: {err}");
        Vec::new()
    })
}

/// Parses the sectioned `settings.json` format into a flat list of [`SettingInfo`]. Each top-level
/// key is a section prefix; the final setting key is `"<section>.<entry.key>"`.
fn parse_schema(json: &str) -> anyhow::Result<Vec<SettingInfo>> {
    let mut schema = Vec::new();

    // Non-object JSON yields an empty schema (not an error).
    let Value::Object(sections) = serde_json::from_str(json)? else {
        return Ok(schema);
    };

    for (section_prefix, entries) in &sections {
        let entries: Vec<JsonEntry> = serde_json::from_value(entries.clone())?;
        for entry in entries {
            schema.push(setting_info(format!("{section_prefix}.{}", entry.key), entry)?);
        }
    }

    Ok(schema)
}

/// Turns one JSON entry into a [`SettingInfo`], refusing a `kind` that does not fit the
/// type and choices for values the setting cannot take.
fn setting_info(key: String, entry: JsonEntry) -> anyhow::Result<SettingInfo> {
    let default = Setting::from_str(&entry.default)?;
    let constraint = entry.values.as_deref().and_then(|v| Constraint::parse_for(v, &default));

    let kind = match entry.kind.as_deref() {
        None => None,
        Some(name) => {
            let kind = SettingKind::parse(name).ok_or_else(|| anyhow::anyhow!("{key}: unknown kind `{name}`"))?;
            anyhow::ensure!(
                kind.fits(&default),
                "{key}: kind `{name}` does not fit {}",
                default.type_name()
            );
            Some(kind)
        }
    };

    let mut choices = Vec::new();
    if !entry.choices.is_empty() {
        let Some(Constraint::Enum(values)) = &constraint else {
            anyhow::bail!("{key}: `choices` needs `values` that list the choices");
        };
        if let Some(stray) = entry.choices.keys().find(|v| !values.contains(v)) {
            anyhow::bail!("{key}: choice `{stray}` is not one of its values");
        }
        let mut given = entry.choices;
        for value in values {
            if let Some(choice) = given.remove(value) {
                choices.push(Choice {
                    value: value.clone(),
                    label: choice.label,
                    description: choice.description,
                });
            }
        }
    }

    // A special value must be one the setting can hold: same type, inside its constraint.
    let prefix = format!("{default}");
    let prefix = &prefix[..prefix.find(':').unwrap_or(0) + 1];
    let mut special = Vec::new();
    for (value, name) in entry.special {
        let parsed = Setting::from_str(&format!("{prefix}{value}"))
            .map_err(|err| anyhow::anyhow!("{key}: special value `{value}`: {err}"))?;
        if let Some(constraint) = &constraint {
            anyhow::ensure!(
                constraint.allows(&parsed),
                "{key}: special value `{value}` is outside its values"
            );
        }
        special.push(Special { value: parsed, name });
    }
    // JSON objects carry no order; keep it stable for the shells.
    special.sort_by(|a, b| a.value.to_float().total_cmp(&b.value.to_float()));

    Ok(SettingInfo {
        key,
        description: entry.description,
        default,
        constraint,
        kind,
        choices,
        replaces: entry.replaces.map(|r| Replaces {
            key: r.key,
            scale: r.scale,
        }),
        label: entry.label,
        unit: entry.unit,
        special,
        restart: entry.restart,
    })
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn schema_parses_and_seeds_config() {
        let cfg = default_config();
        // Engine-owned settings.
        assert!(cfg.has("dns.local.enabled"));
        assert_eq!(cfg.get_uint("dns.cache.max_entries"), 1000);
        assert!(cfg.get_bool("renderer.opengl.enabled"));
        // Shell-facing user-agent settings live under `useragent.`.
        assert_eq!(cfg.get_string("useragent.colorpicker.details"), "full");
        // User-agent settings, merged under the `useragent` namespace.
        assert_eq!(cfg.get_string("useragent.general.default_page"), "about:blank");
        assert!(cfg.has("useragent.tab.close_button"));
    }

    #[test]
    fn schema_constraints_are_applied() {
        let cfg = default_config();
        // `useragent.tab.close_button` is constrained to `left,right` (constraint survives the merge).
        assert!(cfg
            .set("useragent.tab.close_button", Setting::Map(vec!["right".into()]))
            .is_ok());
        assert!(cfg
            .set("useragent.tab.close_button", Setting::Map(vec!["nope".into()]))
            .is_err());
    }

    #[test]
    fn both_schemas_parse_without_fallback() {
        // An empty result would mean a malformed JSON triggered the error fallback.
        assert!(!parse_schema(SETTINGS_JSON).unwrap().is_empty());
        assert!(!parse_schema(USERAGENT_SETTINGS_JSON).unwrap().is_empty());
    }

    #[test]
    fn every_unsigned_default_fits_a_32_bit_usize() {
        // `u:` values parse as `usize`; one past `u32::MAX` fails on a 32-bit target, and
        // `schema_from` then drops the whole schema, every built-in setting with it.
        let cfg = default_config();
        for key in cfg.find("*") {
            if let Setting::UInt(value) = cfg.get_info(&key).unwrap().default {
                assert!(
                    u32::try_from(value).is_ok(),
                    "default for `{key}` ({value}) overflows a 32-bit usize"
                );
            }
        }
    }

    #[test]
    fn every_default_satisfies_its_own_constraint() {
        // Guards against typos in the JSON, e.g. a default value not in its own `values` list.
        let cfg = default_config();
        for key in cfg.find("*") {
            let info = cfg.get_info(&key).unwrap();
            if let Some(constraint) = &info.constraint {
                assert!(
                    constraint.allows(&info.default),
                    "default for `{key}` violates its constraint: {:?} not allowed by {:?}",
                    info.default,
                    constraint
                );
            }
        }
    }

    #[test]
    fn every_number_has_a_range_or_a_list() {
        // A shell builds a number field from the constraint; without one it is unbounded.
        let cfg = default_config();
        for key in cfg.find("*") {
            let info = cfg.get_info(&key).unwrap();
            if matches!(info.default, Setting::UInt(_) | Setting::SInt(_) | Setting::Float(_)) {
                assert!(info.constraint.is_some(), "`{key}` has no `values`");
            }
        }
    }

    #[test]
    fn a_float_setting_gets_a_float_range() {
        let info = default_config().get_info("useragent.fonts.scale").unwrap();
        assert_eq!(info.constraint, Some(Constraint::FloatRange(vec![(0.25, 10.0)])));
    }

    #[test]
    fn msaa_samples_is_a_choice_not_a_range() {
        let cfg = default_config();
        assert!(matches!(
            cfg.get_info("renderer.gpu.msaa_samples").unwrap().constraint,
            Some(Constraint::Enum(_))
        ));
        assert!(cfg.set("renderer.gpu.msaa_samples", Setting::UInt(4)).is_ok());
        assert!(cfg.set("renderer.gpu.msaa_samples", Setting::UInt(3)).is_err());
    }

    #[test]
    fn kinds_are_read_from_the_schema() {
        let cfg = default_config();
        assert_eq!(
            cfg.get_info("renderer.clear_color").unwrap().kind,
            Some(SettingKind::Color)
        );
        assert!(cfg
            .set("renderer.clear_color", Setting::String("#102030".into()))
            .is_ok());
        assert!(cfg.set("renderer.clear_color", Setting::String("blue".into())).is_err());
        for key in [
            "net.http.max_body_bytes",
            "renderer.tile.cache_budget_bytes",
            "scripting.heap_limit_bytes",
        ] {
            assert_eq!(cfg.get_info(key).unwrap().kind, Some(SettingKind::Size), "{key}");
        }
    }

    #[test]
    fn the_mib_settings_are_bytes_now() {
        let cfg = default_config();
        assert_eq!(cfg.get_uint("renderer.tile.cache_budget_bytes"), 128 * 1024 * 1024);
        assert_eq!(cfg.get_uint("scripting.heap_limit_bytes"), 512 * 1024 * 1024);
        assert!(!cfg.has("renderer.tile.cache_budget_mb"));
        assert!(!cfg.has("scripting.heap_limit_mb"));

        let replaces = cfg
            .get_info("renderer.tile.cache_budget_bytes")
            .unwrap()
            .replaces
            .unwrap();
        assert_eq!(replaces.key, "renderer.tile.cache_budget_mb");
        assert_eq!(replaces.scale, 1024 * 1024);
    }

    #[test]
    fn a_stored_mib_value_moves_to_the_bytes_setting() {
        let storage = gosub_config::storage::MemoryStorageAdapter::new();
        gosub_config::StorageAdapter::set(&storage, "scripting.heap_limit_mb", Setting::UInt(64)).unwrap();
        let cfg = default_config();
        cfg.set_storage(Box::new(storage));
        assert_eq!(cfg.get_uint("scripting.heap_limit_bytes"), 64 * 1024 * 1024);
    }

    /// The two DNS switches `dns.mode` replaced are gone from the schema. A store that still
    /// holds them loads as before: nothing reads them, and the mode is the default.
    #[test]
    fn a_stored_value_for_a_removed_dns_switch_does_not_fail_the_load() {
        let storage = gosub_config::storage::MemoryStorageAdapter::new();
        for key in ["dns.remote.doh.enabled", "dns.remote.dot.enabled"] {
            gosub_config::StorageAdapter::set(&storage, key, Setting::Bool(true)).unwrap();
        }
        gosub_config::StorageAdapter::set(&storage, "dns.remote.retries", Setting::UInt(7)).unwrap();
        let cfg = default_config();
        cfg.set_storage(Box::new(storage));
        // The rest of the store came in with them.
        assert_eq!(cfg.get_uint("dns.remote.retries"), 7);
        assert!(cfg.get_info("dns.remote.doh.enabled").is_none());
        assert!(cfg.get_info("dns.remote.dot.enabled").is_none());
        assert_eq!(cfg.get_string("dns.mode"), "system");
    }

    /// Only the modes, and the fallbacks, that are built can be chosen.
    #[test]
    fn dns_mode_and_fallback_take_only_the_values_there_are() {
        let cfg = default_config();
        assert_eq!(cfg.get_string("dns.mode"), "system");
        assert!(cfg.set("dns.mode", Setting::String("doq".into())).is_err());
        assert!(cfg.set("dns.mode", Setting::Bool(true)).is_err());
        let info = cfg.get_info("dns.mode").unwrap();
        let values: Vec<&str> = info.choices.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(values, ["system", "nameservers", "doh", "dot"]);
        for mode in ["nameservers", "doh", "dot"] {
            assert!(cfg.set("dns.mode", Setting::String(mode.into())).is_ok(), "{mode}");
        }
        // `ask` comes with the question it asks.
        assert!(cfg.set("dns.remote.fallback", Setting::String("ask".into())).is_err());
        assert_eq!(cfg.get_string("dns.remote.fallback"), "off");
        assert!(cfg.set("dns.remote.fallback", Setting::String("silent".into())).is_ok());
    }

    #[test]
    fn choices_follow_the_order_of_the_values() {
        let info = default_config().get_info("useragent.colorpicker.details").unwrap();
        let values: Vec<&str> = info.choices.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(values, ["full", "nocss", "packed"]);
        assert_eq!(info.choice("nocss").unwrap().label.as_deref(), Some("No CSS list"));
    }

    /// One `test` section holding `entry`.
    fn one(entry: &str) -> anyhow::Result<Vec<SettingInfo>> {
        parse_schema(&format!("{{\"test\": [{entry}]}}"))
    }

    #[test]
    fn a_choice_for_a_value_the_setting_cannot_take_is_refused() {
        let err = one(
            r#"{"key": "k", "type": "s", "values": "a,b", "default": "s:a", "description": "",
                "choices": {"c": {"label": "C"}}}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("choice `c`"), "{err}");
    }

    #[test]
    fn choices_without_an_enum_are_refused() {
        assert!(one(
            r#"{"key": "k", "type": "u", "values": "0-9", "default": "u:1", "description": "",
                "choices": {"1": {"label": "one"}}}"#
        )
        .is_err());
    }

    #[test]
    fn a_kind_that_does_not_fit_the_type_is_refused() {
        assert!(one(r#"{"key": "k", "type": "u", "kind": "color", "default": "u:1", "description": ""}"#).is_err());
        assert!(one(r#"{"key": "k", "type": "s", "kind": "size", "default": "s:1", "description": ""}"#).is_err());
        assert!(one(r#"{"key": "k", "type": "s", "kind": "colour", "default": "s:#fff", "description": ""}"#).is_err());
    }

    #[test]
    fn a_misspelt_field_is_refused() {
        assert!(one(r#"{"key": "k", "type": "s", "default": "s:a", "description": "", "choises": {}}"#).is_err());
        assert!(one(
            r#"{"key": "k", "type": "s", "values": "a", "default": "s:a", "description": "",
                "choices": {"a": {"lable": "A"}}}"#
        )
        .is_err());
    }

    #[test]
    fn zero_still_turns_the_download_spool_limits_off() {
        let cfg = default_config();
        for key in ["net.download.max_spool_bytes", "net.download.max_total_spool_bytes"] {
            assert!(cfg.set(key, Setting::UInt(0)).is_ok(), "{key}: 0 means no limit");
            assert!(cfg.set(key, Setting::UInt(512)).is_err(), "{key}: below the floor");
            let info = cfg.get_info(key).unwrap();
            assert_eq!(info.special_name(&Setting::UInt(0)), Some("no limit"));
        }
    }

    #[test]
    fn the_color_scheme_is_light_or_dark() {
        let cfg = default_config();
        let key = "renderer.prefers_color_scheme";
        assert!(cfg.set(key, Setting::String("dark".into())).is_ok());
        assert!(cfg.set(key, Setting::String("Dark".into())).is_err());
        assert!(cfg.set(key, Setting::String("sepia".into())).is_err());
        let info = cfg.get_info(key).unwrap();
        let labels: Vec<_> = info.choices.iter().map(|c| c.label.as_deref().unwrap()).collect();
        assert_eq!(labels, ["Light", "Dark"]);
    }

    #[test]
    fn every_setting_has_a_label() {
        let cfg = default_config();
        for key in cfg.find("*") {
            let label = cfg.get_info(&key).unwrap().label;
            assert!(label.is_some_and(|l| !l.is_empty()), "`{key}` has no label");
        }
    }

    #[test]
    fn labels_units_and_special_values_are_read() {
        let cfg = default_config();
        let info = cfg.get_info("useragent.fonts.minimum_size").unwrap();
        assert_eq!(info.label.as_deref(), Some("Minimum size"));
        assert_eq!(info.unit.as_deref(), Some("px"));
        assert_eq!(info.special_name(&Setting::UInt(0)), Some("off"));
        assert_eq!(info.special_name(&Setting::UInt(12)), None);

        let tabs = cfg.get_info("useragent.tab.max_opened").unwrap();
        assert_eq!(tabs.special_name(&Setting::SInt(-1)), Some("unlimited"));
    }

    #[test]
    fn only_settings_read_once_need_a_restart() {
        // `fetcher_config_from` reads the net ones when a zone's fetchers start, the I/O router
        // and the network process `dns.mode`, `dns.local.*` and `dns.remote.*` when they
        // build their resolver, `Engine::start` the process ones, and a new zone
        // `security.storage_service`.
        let cfg = default_config();
        let mut restart: Vec<String> = cfg
            .find("*")
            .into_iter()
            .filter(|k| cfg.get_info(k).unwrap().restart)
            .collect();
        restart.sort();
        assert_eq!(
            restart,
            [
                "dns.local.enabled",
                "dns.local.table",
                "dns.mode",
                "dns.remote.bootstrap",
                "dns.remote.doh.url",
                "dns.remote.dot.server",
                "dns.remote.fallback",
                "dns.remote.nameservers",
                "dns.remote.retries",
                "dns.remote.timeout",
                "dns.remote.use_hosts_file",
                "net.http.global_slots",
                "net.http.per_origin_h1",
                "net.http.per_origin_h2",
                "net.timeout.body_secs",
                "net.timeout.connect_secs",
                "net.timeout.read_idle_secs",
                "net.timeout.request_secs",
                "net.user_agent",
                "security.cookie_vault",
                "security.network_process",
                "security.process_isolation",
                "security.renderer_process",
                "security.storage_service",
            ]
        );
    }

    #[test]
    fn a_special_value_must_fit_the_setting() {
        // Not a number for an unsigned setting.
        assert!(one(r#"{"key": "k", "type": "u", "values": "0-9", "default": "u:1", "description": "", "special": {"x": "off"}}"#).is_err());
        // Outside its range.
        assert!(one(r#"{"key": "k", "type": "u", "values": "1-9", "default": "u:1", "description": "", "special": {"0": "off"}}"#).is_err());
        // A negative number for an unsigned setting.
        assert!(one(r#"{"key": "k", "type": "u", "values": "0-9", "default": "u:1", "description": "", "special": {"-1": "off"}}"#).is_err());
        let ok = one(r#"{"key": "k", "type": "i", "values": "-1,0-9", "default": "i:1", "description": "", "special": {"-1": "unlimited", "0": "none"}}"#).unwrap();
        let names: Vec<&str> = ok[0].special.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["unlimited", "none"], "in value order");
    }

    #[test]
    fn new_settings_are_present_and_typed() {
        let cfg = default_config();
        // Engine settings.
        assert_eq!(cfg.get_uint("renderer.tile.size"), 256);
        assert_eq!(cfg.get_uint("engine.channel_capacity"), 512);
        assert_eq!(cfg.get_string("security.sandbox_mode"), "balanced");
        // User-agent settings (namespaced via merge).
        assert_eq!(cfg.get_float("useragent.zoom.default"), 1.0);
        assert_eq!(cfg.get_float("useragent.scroll.wheel.multiplier"), 12.5);
        assert_eq!(cfg.get_uint("useragent.fonts.default_size"), 16);
    }
}
