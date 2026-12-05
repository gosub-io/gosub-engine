//! `gosub://config`: every setting in the store, grouped by section, each with a form control
//! picked from its schema entry. Plain HTML forms, no script: the engine's JavaScript may be off.
//!
//! The filters (`q`, `modified`) are query parameters, so a filtered view is a URL. A change is
//! a POST of one row's form, and it is applied only when it comes from this page: the
//! navigation's initiator must be `gosub://config` (or `about:config`) itself, and the form must
//! carry the engine's token, which only this page embeds. Web pages cannot navigate to
//! `gosub://` at all; the initiator check also refuses the other internal pages and an
//! address-bar or history navigation, and the token an embedder's own `config` page that
//! falls through to this one.

use super::builtins::{escape, grid_row, header, page, stripe};
use super::{InternalPages, PageRequest, PageResponse};
use cow_utils::CowUtils;
use gosub_config::settings::{format_size, parse_color, parse_size, Constraint, Setting, SettingInfo, SettingKind};
use gosub_config::Error;
use url::Url;

/// The filters, from the page's query string.
#[derive(Debug, Default)]
struct Filter {
    /// Substring of the key, label or description, any case. Empty matches everything.
    query: String,
    /// Only settings that hold a value of their own.
    modified: bool,
}

impl Filter {
    fn from_url(url: &Url) -> Self {
        let mut filter = Filter::default();
        for (name, value) in url.query_pairs() {
            match &*name {
                "q" => filter.query = value.trim().to_string(),
                "modified" => filter.modified = !value.is_empty(),
                _ => {}
            }
        }
        filter
    }

    fn matches(&self, info: &SettingInfo, modified: bool) -> bool {
        if self.modified && !modified {
            return false;
        }
        if self.query.is_empty() {
            return true;
        }
        let query = self.query.cow_to_lowercase();
        [
            Some(info.key.as_str()),
            info.label.as_deref(),
            Some(info.description.as_str()),
        ]
        .into_iter()
        .flatten()
        .any(|text| text.cow_to_lowercase().contains(&*query))
    }
}

/// What a submitted row asked for, and how it went.
#[derive(Debug)]
enum Outcome {
    Saved(String),
    Reset(String),
    /// Nothing stored: `typed` (and a color row's `alpha`) is what was typed, shown again so
    /// it can be fixed.
    Failed {
        key: String,
        typed: Option<String>,
        alpha: Option<String>,
        error: String,
    },
    /// Not from this page, or without its token: nothing looked at, nothing stored.
    Refused,
}

pub(super) fn config(r: &PageRequest<'_>, token: &str) -> PageResponse {
    let filter = Filter::from_url(r.url);
    let outcome = r.form.map(|form| apply(r, form, token));

    // By section first, so a section's rows stay together around a deeper one
    // (`fonts.default_size`, `fonts.family.serif`, `fonts.minimum_size`).
    let mut keys = r.settings.find("*");
    keys.sort_by(|a, b| (section_of(a), a).cmp(&(section_of(b), b)));
    let rows: Vec<(SettingInfo, bool)> = keys
        .iter()
        .filter_map(|key| r.settings.get_info(key))
        .map(|info| {
            let modified = r.settings.is_overridden(&info.key);
            (info, modified)
        })
        .collect();
    let modified_count = rows.iter().filter(|(_, m)| *m).count();

    let mut body = header("Engine settings");
    body.push_str(&format!(
        "<p class=\"sub\">{} settings, {modified_count} modified. Bold rows hold a value of their own.</p>",
        rows.len()
    ));
    body.push_str(&filter_form(&filter));
    if let Some(outcome) = &outcome {
        body.push_str(&banner(r, outcome));
    }

    let failed = match &outcome {
        Some(Outcome::Failed {
            key,
            typed,
            alpha,
            error,
        }) => Some(Failed {
            key,
            typed: typed.as_deref(),
            alpha: alpha.as_deref(),
            error,
        }),
        _ => None,
    };
    let action = escape(r.url.as_str());
    let mut section = None;
    let mut shown = 0;
    for (info, modified) in rows.iter().filter(|(info, m)| filter.matches(info, *m)) {
        let this = section_of(&info.key);
        if section != Some(this) {
            section = Some(this);
            body.push_str(&format!("<h2><code>{}</code></h2>", escape(this)));
            body.push_str(&grid_row(
                " hd",
                &[(340, "Key".into()), (380, "Value".into()), (0, "Type".into())],
            ));
        }
        let current = r
            .settings
            .get(&info.key)
            .ok()
            .flatten()
            .unwrap_or_else(|| info.default.clone());
        let failed = failed.filter(|f| f.key == info.key);
        body.push_str(&row(info, &current, *modified, failed, &action, token, shown));
        shown += 1;
    }
    if shown == 0 {
        body.push_str("<p class=\"muted\">No settings match.</p>");
    }
    page("Engine settings", &body)
}

/// Applies one row's form when it came from this page with its token.
fn apply(r: &PageRequest<'_>, form: &[(String, String)], token: &str) -> Outcome {
    let field = |name: &str| form.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
    let from_here = r
        .initiator
        .is_some_and(|from| InternalPages::handles(from) && InternalPages::page_name(from) == "config");
    if !from_here || token.is_empty() || field("token") != Some(token) {
        log::warn!("gosub://config: refused a settings change that did not come from the page");
        return Outcome::Refused;
    }
    let Some(key) = field("key") else {
        return Outcome::Refused;
    };
    let failed = |typed: Option<&str>, error: String| Outcome::Failed {
        key: key.to_string(),
        typed: typed.map(str::to_string),
        alpha: typed.and(field("alpha")).map(str::to_string),
        error,
    };
    let Some(info) = r.settings.get_info(key) else {
        return failed(None, "no such setting".to_string());
    };

    if field("action") == Some("reset") {
        return match r.settings.remove(key) {
            Ok(()) => Outcome::Reset(key.to_string()),
            Err(err) => failed(None, message(err)),
        };
    }

    let typed = field("value").unwrap_or("");
    let value = match parse_value(&info, typed, field("alpha")) {
        Ok(value) => value,
        Err(error) => return failed(Some(typed), error),
    };
    match r.settings.set(key, value) {
        Ok(()) => Outcome::Saved(key.to_string()),
        Err(err) => failed(Some(typed), message(err)),
    }
}

/// The store's error without its `config error:` prefix.
fn message(err: Error) -> String {
    match err {
        Error::Config(message) => message,
        other => other.to_string(),
    }
}

/// The setting `typed` stands for, as a value of `info`'s type. `alpha` is the alpha field of a
/// color row: a color input has no alpha of its own.
fn parse_value(info: &SettingInfo, typed: &str, alpha: Option<&str>) -> Result<Setting, String> {
    let text = typed.trim();
    match (&info.default, info.kind) {
        // A checkbox sends its value only when it is checked.
        (Setting::Bool(_), _) => Ok(Setting::Bool(!typed.is_empty())),
        (Setting::String(_), Some(SettingKind::Color)) => {
            let Some(alpha) = alpha else {
                return Ok(Setting::String(text.to_string()));
            };
            let alpha: u8 = alpha
                .trim()
                .parse()
                .map_err(|_| "alpha is not a number from 0 to 255".to_string())?;
            Ok(Setting::String(format!("{text}{alpha:02x}")))
        }
        (Setting::UInt(_), Some(SettingKind::Size)) => parse_size(text)
            .and_then(|bytes| usize::try_from(bytes).ok())
            .map(Setting::UInt)
            .ok_or_else(|| "not a size: give bytes, or a number and a unit such as 10 MiB".to_string()),
        (Setting::UInt(_), _) => text
            .parse()
            .map(Setting::UInt)
            .map_err(|_| "not a whole number of 0 or more".to_string()),
        (Setting::SInt(_), _) => text
            .parse()
            .map(Setting::SInt)
            .map_err(|_| "not a whole number".to_string()),
        (Setting::Float(_), _) => text
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(Setting::Float)
            .ok_or_else(|| "not a number".to_string()),
        (Setting::String(_), _) => Ok(Setting::String(typed.to_string())),
        (Setting::Map(_), _) => Ok(Setting::Map(
            text.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
        )),
    }
}

/// The section a key is listed under: everything before its last dot.
fn section_of(key: &str) -> &str {
    key.rfind('.').map_or(key, |dot| &key[..dot])
}

/// The search box and the "modified only" switch, a GET form, so a filter is a link.
fn filter_form(filter: &Filter) -> String {
    format!(
        "<form method=\"get\" action=\"gosub://config\" class=\"ln\">\
         <input type=\"text\" name=\"q\" value=\"{}\" size=\"40\" placeholder=\"Search keys, labels and descriptions\"> \
         <label><input type=\"checkbox\" name=\"modified\" value=\"1\"{}> Modified only</label> \
         <input type=\"submit\" value=\"Filter\"> <a href=\"gosub://config\">Show all</a></form>",
        escape(&filter.query),
        if filter.modified { " checked" } else { "" }
    )
}

fn banner(r: &PageRequest<'_>, outcome: &Outcome) -> String {
    match outcome {
        Outcome::Saved(key) => {
            let restart = r.settings.get_info(key).is_some_and(|info| info.restart);
            format!(
                "<p class=\"hint\">Saved <code>{}</code>.{}</p>",
                escape(key),
                if restart {
                    " It takes effect after a restart."
                } else {
                    ""
                }
            )
        }
        Outcome::Reset(key) => format!(
            "<p class=\"hint\">Reset <code>{}</code> to its default.</p>",
            escape(key)
        ),
        Outcome::Failed { key, error, .. } => format!(
            "<p class=\"hint err\">Not saved: <code>{}</code>: {}</p>",
            escape(key),
            escape(error)
        ),
        Outcome::Refused => "<p class=\"hint err\">Not saved: the change did not come from this page.</p>".to_string(),
    }
}

/// The row a failed submission came from, with what was typed into it.
#[derive(Clone, Copy)]
struct Failed<'a> {
    key: &'a str,
    typed: Option<&'a str>,
    alpha: Option<&'a str>,
    error: &'a str,
}

/// One setting: key, label and what it is for; its form; its type.
fn row(
    info: &SettingInfo,
    current: &Setting,
    modified: bool,
    failed: Option<Failed<'_>>,
    action: &str,
    token: &str,
    i: usize,
) -> String {
    let key = escape(&info.key);
    let mut about = format!("<div><code>{key}</code></div>");
    if let Some(label) = &info.label {
        about.push_str(&format!("<div>{}</div>", escape(label)));
    }
    about.push_str(&format!("<div class=\"desc\">{}", escape(&info.description)));
    about.push_str(&format!(
        " Default: <code>{}</code>.",
        escape(&shown_value(info, &info.default))
    ));
    if info.restart {
        about.push_str(" Restart required.");
    }
    if !info.special.is_empty() {
        let names: Vec<String> = info
            .special
            .iter()
            .map(|s| format!("<code>{}</code> = {}", escape(&s.value.value_string()), escape(&s.name)))
            .collect();
        about.push_str(&format!(" Special: {}.", names.join(", ")));
    }
    about.push_str("</div>");
    for choice in info.choices.iter().filter(|c| c.description.is_some()) {
        about.push_str(&format!(
            "<div class=\"desc\">{}: {}</div>",
            escape(choice.label.as_deref().unwrap_or(&choice.value)),
            escape(choice.description.as_deref().unwrap_or(""))
        ));
    }

    let mut value = format!(
        "<form method=\"post\" action=\"{action}\">\
         <input type=\"hidden\" name=\"token\" value=\"{}\"><input type=\"hidden\" name=\"key\" value=\"{key}\">",
        escape(token)
    );
    value.push_str(&control(
        info,
        current,
        failed.and_then(|f| f.typed),
        failed.and_then(|f| f.alpha),
    ));
    if let Some(unit) = &info.unit {
        value.push_str(&format!(" <span class=\"muted\">{}</span>", escape(unit)));
    }
    if let Some(name) = info.special_name(current) {
        value.push_str(&format!(" <span class=\"muted\">({})</span>", escape(name)));
    }
    value.push_str(" <input type=\"submit\" value=\"Set\">");
    if modified {
        value.push_str(" <button type=\"submit\" name=\"action\" value=\"reset\" formnovalidate>Reset</button>");
    }
    value.push_str("</form>");
    if let Some(f) = failed {
        value.push_str(&format!("<div class=\"err\">{}</div>", escape(f.error)));
    }

    let mut kind = escape(info.default.type_name());
    if let Some(k) = info.kind {
        kind.push_str(&format!(", {}", k.name()));
    }
    if modified {
        kind.push_str("<div class=\"mod\">modified</div>");
    }

    let cls = format!("{}{}", stripe(i), if modified { " cur" } else { "" });
    grid_row(&cls, &[(340, about), (380, value), (0, kind)])
}

/// A value as a person reads it: a size in units, an enum value by its label, a special
/// value with its name.
fn shown_value(info: &SettingInfo, value: &Setting) -> String {
    let plain = match (value, info.kind) {
        (Setting::UInt(bytes), Some(SettingKind::Size)) => format_size(*bytes as u64),
        (Setting::Map(values), _) => values.join(", "),
        (value, _) => value.value_string(),
    };
    if let Some(label) = info.choice(&plain).and_then(|c| c.label.as_deref()) {
        return format!("{label} ({plain})");
    }
    match info.special_name(value) {
        Some(name) => format!("{plain} ({name})"),
        None => plain,
    }
}

/// The form control for `info`'s value. `typed` (and `typed_alpha` for a color) is what the
/// user typed last, when it was not stored, so it can be fixed rather than typed again.
fn control(info: &SettingInfo, current: &Setting, typed: Option<&str>, typed_alpha: Option<&str>) -> String {
    let text_input = |value: &str| {
        format!(
            "<input type=\"text\" name=\"value\" value=\"{}\" size=\"30\">",
            escape(typed.unwrap_or(value))
        )
    };
    let number_input = |min: Option<String>, max: Option<String>, step: &str| {
        let mut input = format!(
            "<input type=\"number\" name=\"value\" value=\"{}\" step=\"{step}\"",
            escape(typed.unwrap_or(&current.value_string()))
        );
        if let Some(min) = min {
            input.push_str(&format!(" min=\"{min}\""));
        }
        if let Some(max) = max {
            input.push_str(&format!(" max=\"{max}\""));
        }
        input.push('>');
        input
    };

    match (current, info.kind, &info.constraint) {
        (Setting::Bool(on), _, _) => format!(
            "<input type=\"checkbox\" name=\"value\" value=\"true\"{}>",
            if *on { " checked" } else { "" }
        ),
        // A color input has no alpha, so the alpha gets a field of its own and survives a
        // change of the color.
        (Setting::String(color), Some(SettingKind::Color), _) => match parse_color(color) {
            Some(stored) => {
                let [r, g, b, _] = typed.and_then(parse_color).unwrap_or(stored);
                let a = typed_alpha.map_or_else(|| stored[3].to_string(), escape);
                format!(
                    "<input type=\"color\" name=\"value\" value=\"#{r:02x}{g:02x}{b:02x}\"> \
                     alpha <input type=\"number\" name=\"alpha\" value=\"{a}\" min=\"0\" max=\"255\" step=\"1\">"
                )
            }
            None => text_input(color),
        },
        (Setting::UInt(bytes), Some(SettingKind::Size), _) => text_input(&format_size(*bytes as u64)),
        (_, _, Some(Constraint::Enum(values))) => {
            let selected = current.value_string();
            let mut select = "<select name=\"value\">".to_string();
            for value in values {
                let text = info.choice(value).and_then(|c| c.label.as_deref()).unwrap_or(value);
                select.push_str(&format!(
                    "<option value=\"{}\"{}>{}</option>",
                    escape(value),
                    if *value == selected { " selected" } else { "" },
                    escape(text)
                ));
            }
            select.push_str("</select>");
            select
        }
        (_, _, Some(Constraint::Range(ranges))) => number_input(
            ranges.iter().map(|(lo, _)| *lo).min().map(|n| n.to_string()),
            ranges.iter().map(|(_, hi)| *hi).max().map(|n| n.to_string()),
            "1",
        ),
        (_, _, Some(Constraint::FloatRange(ranges))) => number_input(
            ranges.iter().map(|(lo, _)| *lo).reduce(f64::min).map(|n| n.to_string()),
            ranges.iter().map(|(_, hi)| *hi).reduce(f64::max).map(|n| n.to_string()),
            "any",
        ),
        (Setting::UInt(_), _, None) => number_input(Some("0".into()), None, "1"),
        (Setting::SInt(_), _, None) => number_input(None, None, "1"),
        (Setting::Float(_), _, None) => number_input(None, None, "any"),
        (Setting::Map(values), _, None) => text_input(&values.join(", ")),
        (other, _, None) => text_input(&other.value_string()),
    }
}
