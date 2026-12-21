//! `gosub://` internal pages - the engine's own scheme handler.
//!
//! `gosub://<name>` (and the `about:<name>` alias) never touches the network: the tab worker
//! resolves it through the [`InternalPages`] registry, which returns HTML that then flows
//! through the ordinary pipeline (parse, layout, history, title). Every embedder therefore
//! gets the same internal pages, and links to them work like any other link.
//!
//! The registry is seeded with the engine's built-in pages and is open to embedders:
//! [`InternalPages::register`] adds a page or **overrides** a built-in one (a branded
//! `home`, say). Providers are plain closures fed a [`PageRequest`], so a page can be static
//! HTML or rendered from live state - the request carries the settings store and a
//! per-tab [`TabView`] snapshot for that.
//!
//! `gosub://config` edits the settings with plain forms; see the [`config`] module for which
//! submissions it accepts.

mod config;

use crate::tab::HistorySnapshot;
use gosub_config::Config;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use url::Url;

/// What a page provider gets to render from.
pub struct PageRequest<'a> {
    /// Page name: `gosub://version` → `"version"`; also `about:version` → `"version"`.
    pub name: &'a str,
    /// The full URL being navigated to (query string etc. available to providers).
    pub url: &'a Url,
    /// The engine's settings store.
    pub settings: &'a Config,
    /// Snapshot of the requesting tab.
    pub tab: &'a TabView,
    /// The document that started the navigation, by a link or a form on it. `None` when the
    /// user navigated (address bar, reload, back and forward).
    pub initiator: Option<&'a Url>,
    /// The entries of a POSTed `application/x-www-form-urlencoded` form, `None` otherwise.
    pub form: Option<&'a [(String, String)]>,
}

/// Per-tab state exposed to page providers, captured by the worker at request time.
#[derive(Debug, Clone, Default)]
pub struct TabView {
    /// The tab's session history.
    pub history: HistorySnapshot,
    /// Name of the active render backend (`RenderBackend::name`).
    pub render_backend: &'static str,
    /// Rendering diagnostics (drives `gosub://stats`).
    pub stats: TabStats,
}

/// Rendering/layout diagnostics for one tab, as of the moment the page was requested.
#[derive(Debug, Clone, Default)]
pub struct TabStats {
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub scroll_x: f64,
    pub scroll_y: f64,
    pub page_height: f64,
    pub tile_count: usize,
    pub tile_bytes: usize,
    pub scene_epoch: u64,
    pub raster_scale: f64,
}

/// A rendered internal page. Only HTML for now; a `content_type` field is the obvious
/// extension when a page wants to serve e.g. JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageResponse {
    pub html: String,
}

impl PageResponse {
    pub fn html(html: impl Into<String>) -> Self {
        Self { html: html.into() }
    }
}

/// A page provider. Return `None` to fall through (e.g. an override that only handles some
/// query strings and otherwise wants the built-in).
pub type PageProvider = Arc<dyn Fn(&PageRequest<'_>) -> Option<PageResponse> + Send + Sync>;

/// The page for an internal URL no provider answers. Gets the request and the names of
/// every known page (sorted), to list them or suggest one ([`InternalPages::suggest`]).
/// Return `None` to fall back to the built-in.
pub type NotFoundProvider = Arc<dyn Fn(&PageRequest<'_>, &[String]) -> Option<PageResponse> + Send + Sync>;

/// Registry of `gosub://` pages. Cheap to clone (shared); the engine holds one and hands
/// clones down to every tab.
#[derive(Clone, Default)]
pub struct InternalPages {
    inner: Arc<RwLock<Registry>>,
}

#[derive(Default)]
struct Registry {
    /// Embedder-registered providers, consulted first.
    overrides: HashMap<String, PageProvider>,
    /// Engine built-ins.
    builtin: HashMap<String, PageProvider>,
    /// Embedder's page for unknown names, consulted before the built-in one.
    not_found: Option<NotFoundProvider>,
}

impl InternalPages {
    /// A registry seeded with the engine's built-in pages.
    pub fn with_builtins() -> Self {
        let pages = Self::default();
        {
            let mut reg = pages.inner.write();
            for (name, provider) in builtins::all(&new_token()) {
                reg.builtin.insert(name.to_string(), provider);
            }
        }
        pages
    }

    /// Register `provider` for `gosub://<name>`, overriding a built-in of the same name.
    pub fn register(&self, name: impl Into<String>, provider: PageProvider) {
        self.inner.write().overrides.insert(name.into(), provider);
    }

    /// Register a static HTML page.
    pub fn register_html(&self, name: impl Into<String>, html: impl Into<String>) {
        let html = html.into();
        self.register(name, Arc::new(move |_| Some(PageResponse::html(html.clone()))));
    }

    /// Remove an embedder override, restoring the built-in (if any).
    pub fn unregister(&self, name: &str) {
        self.inner.write().overrides.remove(name);
    }

    /// Serve unknown pages with `provider` instead of the built-in "page not found".
    pub fn set_not_found(&self, provider: NotFoundProvider) {
        self.inner.write().not_found = Some(provider);
    }

    /// Restore the built-in "page not found".
    pub fn clear_not_found(&self) {
        self.inner.write().not_found = None;
    }

    /// The known page `name` is most likely a typo of, as the built-in "page not found"
    /// suggests it: `hepl` for `help`. `None` when nothing in `known` is close.
    pub fn suggest<'a>(name: &str, known: &'a [String]) -> Option<&'a str> {
        builtins::closest(name, known)
    }

    /// Names of every known page (overrides and built-ins), sorted.
    pub fn names(&self) -> Vec<String> {
        let reg = self.inner.read();
        let mut names: Vec<String> = reg.overrides.keys().chain(reg.builtin.keys()).cloned().collect();
        names.sort();
        names.dedup();
        names
    }

    /// Whether `url` is an internal-page URL this registry handles (`gosub:` or `about:`).
    pub fn handles(url: &Url) -> bool {
        matches!(url.scheme(), "gosub" | "about")
    }

    /// Page name of an internal URL: `gosub://blank` → `blank` (host form),
    /// `about:blank` → `blank` (opaque-path form). Empty for `gosub://` alone.
    pub fn page_name(url: &Url) -> &str {
        url.host_str().unwrap_or_else(|| url.path()).trim_matches('/')
    }

    /// Resolve `url` to a page. Overrides win over built-ins; a provider returning `None`
    /// falls through to the next candidate. Unknown pages get the embedder's
    /// "page not found" ([`Self::set_not_found`]), or the built-in one.
    pub fn resolve(&self, url: &Url, settings: &Config, tab: &TabView) -> PageResponse {
        self.resolve_from(url, settings, tab, None, None)
    }

    /// [`Self::resolve`] for a navigation a document may have started: `initiator` is that
    /// document's URL, `form` the entries of a form it POSTed.
    pub fn resolve_from(
        &self,
        url: &Url,
        settings: &Config,
        tab: &TabView,
        initiator: Option<&Url>,
        form: Option<&[(String, String)]>,
    ) -> PageResponse {
        let name = Self::page_name(url);
        let req = PageRequest {
            name,
            url,
            settings,
            tab,
            initiator,
            form,
        };
        let (over, built, not_found) = {
            let reg = self.inner.read();
            (
                reg.overrides.get(name).cloned(),
                reg.builtin.get(name).cloned(),
                reg.not_found.clone(),
            )
        };
        for provider in [over, built].into_iter().flatten() {
            if let Some(resp) = provider(&req) {
                return resp;
            }
        }
        let known = self.names();
        not_found
            .and_then(|provider| provider(&req, &known))
            .unwrap_or_else(|| builtins::not_found(&req, &known))
    }
}

/// A random token for the forms of `gosub://config`, one per registry: a form that does not
/// carry it changes no setting.
fn new_token() -> String {
    use rand::distr::{Alphanumeric, SampleString};
    Alphanumeric.sample_string(&mut rand::rng(), 32)
}

/// The engine's built-in pages. Dependency-free (inline CSS and SVG, system fonts) and
/// plain apart from the Gosub submarine on home: embedders override the ones they want
/// to style.
pub mod builtins {
    use super::{PageProvider, PageRequest, PageResponse};
    use std::sync::Arc;

    pub(super) fn all(token: &str) -> Vec<(&'static str, PageProvider)> {
        let token = token.to_string();
        vec![
            ("blank", Arc::new(|_| Some(PageResponse::html(BLANK)))),
            ("home", Arc::new(|r| Some(home(r)))),
            ("help", Arc::new(|r| Some(help(r)))),
            ("version", Arc::new(|r| Some(version(r)))),
            ("history", Arc::new(|r| Some(history(r)))),
            ("stats", Arc::new(|r| Some(stats(r)))),
            ("config", Arc::new(move |r| Some(super::config::config(r, &token)))),
        ]
    }

    pub(super) fn escape(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                _ => out.push(c),
            }
        }
        out
    }

    /// Shared chrome for the built-in pages.
    pub(super) fn page(title: &str, body: &str) -> PageResponse {
        PageResponse::html(format!(
            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>{}</title><style>\
             body{{margin:0;padding:32px 40px;font-family:sans-serif;font-size:14px;color:#1c2333;background:#ffffff}}\
             h1{{font-size:24px;margin:0 0 4px 0}} h2{{font-size:16px;margin:24px 0 8px 0}}\
             .sub{{color:#5c6675;margin:0 0 20px 0}}\
             .gr{{display:flex;flex-wrap:wrap;align-items:flex-start;padding:2px 8px}}\
             .gr.st{{background:#f3f5f9}} .gr.hd{{border-bottom:1px solid #d5dae3}}\
             .gr>span{{flex:none;padding:3px 14px 3px 0;overflow:hidden}}\
             .hd span,.k{{color:#5c6675}} code{{font-family:monospace;font-size:13px}}\
             .url{{letter-spacing:0.03em}}\
             a{{color:#1d5fd1}} .muted{{color:#8a94a6}} .cur{{font-weight:bold}}\
             .hint{{background:#eef4fd;border-left:3px solid #1d5fd1;padding:10px 14px;margin:0 0 8px 0}}\
             .foot{{color:#8a94a6;font-size:12px;margin-top:20px}}\
             .hdr{{display:flex;align-items:center;padding:0 0 20px 0;margin:0 0 20px 0;border-bottom:1px solid #e6e9ef}}\
             .hdr h1{{font-size:30px}} .hdr .sub{{margin:0}} .hdr-text{{padding-left:18px}}\
             .ln{{padding:6px 0}} .ln .muted{{font-size:13px}}\
             .desc{{color:#8a94a6;font-size:12px;padding-top:2px}}\
             .err{{color:#b3261e}} .hint.err{{background:#fdeeee;border-left-color:#b3261e}}\
             .mod{{color:#1d5fd1;font-size:12px}}\
             </style></head><body>{}</body></html>",
            escape(title),
            body
        ))
    }

    /// One row of tabular data. `<table>` markup is avoided for now: the
    /// current auto table layout misplaces columns (tables are being reworked
    /// on the lattice branch), so rows are flex rows of fixed-width cells
    /// instead. A width of 0 gives the cell its natural size.
    pub(super) fn grid_row(cls: &str, cells: &[(u32, String)]) -> String {
        let mut row = format!("<div class=\"gr{cls}\">");
        for (w, html) in cells {
            if *w == 0 {
                row.push_str(&format!("<span>{html}</span>"));
            } else {
                row.push_str(&format!("<span style=\"width:{w}px\">{html}</span>"));
            }
        }
        row.push_str("</div>");
        row
    }

    /// The class that shades every other data row of a table, counting from 0.
    pub(super) fn stripe(i: usize) -> &'static str {
        if i % 2 == 1 {
            " st"
        } else {
            ""
        }
    }

    const BLANK: &str =
        "<!DOCTYPE html><html><head><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title></title></head><body style=\"margin:0;background:#ffffff\"></body></html>";

    /// The submarine from the Gosub logo, in black.
    const SUBMARINE: &str = include_str!("internal_pages/submarine.svg");

    /// Places on the web, for the home page.
    const LINKS: &[(&str, &str, &str)] = &[
        ("https://gosub.io", "gosub.io", "The Gosub project"),
        (
            "https://github.com/gosub-io/gosub-engine",
            "GitHub",
            "Source code, issues and pull requests",
        ),
        ("https://chat.developer.gosub.io", "Zulip", "Developer chat"),
        ("https://chat.gosub.io", "Discord", "Community chat"),
    ];

    /// The top of every page but blank: the submarine, "Gosub", and which page this is.
    pub(super) fn header(what: &str) -> String {
        format!(
            "<div class=\"hdr\">{SUBMARINE}<div class=\"hdr-text\"><h1>Gosub</h1>\
             <p class=\"sub\">{}</p></div></div>",
            escape(what)
        )
    }

    /// A link over its description, one per row, so a phone-width tab needs no columns.
    fn link_row(href: &str, text: &str, desc: &str) -> String {
        format!("<div class=\"ln\"><a href=\"{href}\">{text}</a><div class=\"muted\">{desc}</div></div>")
    }

    /// A row for internal page `name`, with what it is for when it is a built-in.
    fn page_row(name: &str) -> String {
        let name = escape(name);
        let desc = PAGES.iter().find(|(n, _)| *n == name).map_or("", |(_, d)| d);
        link_row(
            &format!("gosub://{name}"),
            &format!("<span class=\"url\">gosub://{name}</span>"),
            desc,
        )
    }

    fn home(_r: &PageRequest<'_>) -> PageResponse {
        let mut body = header("Home");
        body.push_str("<h2>In the browser</h2>");
        for (name, _) in PAGES.iter().filter(|(name, _)| *name != "home") {
            body.push_str(&page_row(name));
        }
        body.push_str("<h2>On the web</h2>");
        for (href, name, desc) in LINKS {
            body.push_str(&link_row(href, name, desc));
        }
        page("Home", &body)
    }

    /// The built-in pages and what each is for, in the order `help` lists them.
    const PAGES: &[(&str, &str)] = &[
        ("home", "New-tab page"),
        ("blank", "Empty page (about:blank)"),
        ("help", "The list of internal pages"),
        ("version", "Engine build, render backend, settings of note"),
        ("history", "This tab's session history tree"),
        ("stats", "Rendering diagnostics and engine timings"),
        ("config", "Engine settings"),
    ];

    fn help(r: &PageRequest<'_>) -> PageResponse {
        let mut body = header("Internal pages");
        body.push_str("<p class=\"sub\">Also reachable as <span class=\"url\">about:&lt;name&gt;</span>.</p>");
        for (name, _) in PAGES {
            body.push_str(&page_row(name));
        }
        let _ = r;
        page("Help", &body)
    }

    fn version(r: &PageRequest<'_>) -> PageResponse {
        let rows = [
            ("Engine", format!("gosub_engine {}", env!("CARGO_PKG_VERSION"))),
            ("Render backend", r.tab.render_backend.to_string()),
            ("User agent", r.settings.get_string("net.user_agent")),
            (
                "Target",
                format!("{} / {}", std::env::consts::OS, std::env::consts::ARCH),
            ),
        ];
        let mut body = header("Version");
        for (i, (k, v)) in rows.into_iter().enumerate() {
            body.push_str(&grid_row(
                stripe(i),
                &[
                    (150, format!("<span class=\"k\">{}</span>", escape(k))),
                    (0, format!("<code>{}</code>", escape(&v))),
                ],
            ));
        }
        page("Version", &body)
    }

    fn history(r: &PageRequest<'_>) -> PageResponse {
        let h = &r.tab.history;
        let mut body = header("Session history");
        body.push_str("<p class=\"sub\">This tab, oldest first. Bold is the current entry; the parent column shows the branch structure.</p>");
        if h.entries.is_empty() {
            body.push_str("<p class=\"muted\">No entries yet.</p>");
        } else {
            body.push_str(&grid_row(
                " hd",
                &[
                    (40, "#".into()),
                    (70, "Parent".into()),
                    (280, "Title".into()),
                    (0, "URL".into()),
                ],
            ));
            for (i, e) in h.entries.iter().enumerate() {
                let cur = if Some(e.id) == h.current { " cur" } else { "" };
                let cls = format!("{}{cur}", stripe(i));
                let title = e.title.as_deref().unwrap_or("");
                let parent = e.parent.map(|p| p.0.to_string()).unwrap_or_else(|| "–".to_string());
                body.push_str(&grid_row(
                    &cls,
                    &[
                        (40, e.id.0.to_string()),
                        (70, parent),
                        (280, escape(title)),
                        (
                            0,
                            format!(
                                "<a href=\"{}\" class=\"url\">{}</a>",
                                escape(e.url.as_str()),
                                escape(e.url.as_str())
                            ),
                        ),
                    ],
                ));
            }
        }
        page("Session history", &body)
    }

    fn stats(r: &PageRequest<'_>) -> PageResponse {
        let s = &r.tab.stats;
        let mut body = header("Stats");
        body.push_str("<p class=\"sub\">This tab's rendering state, and process-wide engine timings since start.</p>");

        body.push_str("<h2>Tab</h2>");
        for (i, (k, v)) in [
            (
                "Viewport",
                format!("{} × {} CSS px", s.viewport_width, s.viewport_height),
            ),
            ("Scroll", format!("{:.0}, {:.0}", s.scroll_x, s.scroll_y)),
            ("Page height", format!("{:.0} px", s.page_height)),
            ("Raster scale", format!("{:.2}", s.raster_scale)),
            (
                "Tile cache",
                format!(
                    "{} tiles, {:.1} MiB",
                    s.tile_count,
                    s.tile_bytes as f64 / (1024.0 * 1024.0)
                ),
            ),
            ("Scene epoch", format!("{}", s.scene_epoch)),
            ("Render backend", r.tab.render_backend.to_string()),
        ]
        .into_iter()
        .enumerate()
        {
            body.push_str(&grid_row(
                stripe(i),
                &[
                    (150, format!("<span class=\"k\">{}</span>", escape(k))),
                    (0, escape(&v)),
                ],
            ));
        }

        let mut timings = gosub_shared::timing::snapshot_stats();
        timings.sort_by_key(|t| std::cmp::Reverse(t.total_us));
        timings.truncate(30);
        body.push_str("<h2>Timings</h2>");
        if timings.is_empty() {
            body.push_str("<p class=\"muted\">No timing data collected.</p>");
        } else {
            body.push_str(&grid_row(
                " hd",
                &[
                    (340, "Namespace".into()),
                    (70, "Count".into()),
                    (90, "Avg".into()),
                    (90, "p95".into()),
                    (90, "Max".into()),
                    (0, "Total".into()),
                ],
            ));
            let ms = |us: u64| format!("{:.2} ms", us as f64 / 1000.0);
            for (i, t) in timings.into_iter().enumerate() {
                body.push_str(&grid_row(
                    stripe(i),
                    &[
                        (340, timing_label(&t.namespace)),
                        (70, t.count.to_string()),
                        (90, ms(t.avg_us)),
                        (90, ms(t.p95_us)),
                        (90, ms(t.max_us)),
                        (0, ms(t.total_us)),
                    ],
                ));
            }
        }
        page("Stats", &body)
    }

    /// The namespace cell of a timings row: the name, and under it what the engine says it
    /// measures. A name the engine does not know, such as an embedder's own, keeps just its
    /// name rather than a guess.
    pub(super) fn timing_label(namespace: &str) -> String {
        let mut cell = format!("<code>{}</code>", escape(namespace));
        if let Some(timing) = gosub_shared::timing::Timing::from_name(namespace) {
            cell.push_str(&format!("<div class=\"desc\">{}</div>", escape(timing.describes())));
        }
        cell
    }

    pub(super) fn not_found(r: &PageRequest<'_>, known: &[String]) -> PageResponse {
        let mut body = header(if r.name.is_empty() {
            "Which page?"
        } else {
            "Page not found"
        });
        if r.name.is_empty() {
            body.push_str(
                "<p class=\"sub\">An internal address needs a page name, \
                 as in <span class=\"url\">gosub://help</span>.</p>",
            );
        } else {
            body.push_str(&format!(
                "<p class=\"sub\"><span class=\"url\">{}</span> is not one of the internal pages.</p>",
                escape(r.url.as_str())
            ));
            if let Some(guess) = closest(r.name, known) {
                body.push_str(&format!(
                    "<p class=\"hint\">Did you mean <a href=\"gosub://{0}\" class=\"url\">gosub://{0}</a>?</p>",
                    escape(guess)
                ));
            }
        }
        body.push_str("<h2>Internal pages</h2>");
        for name in known {
            body.push_str(&page_row(name));
        }
        body.push_str(
            "<p class=\"foot\">Each page is also reachable as <span class=\"url\">about:&lt;name&gt;</span>.</p>",
        );
        page("Page not found", &body)
    }

    /// The known page `name` is most likely a typo of: one edit away for a name of up to
    /// four letters, two for a longer one, or one name containing the other (`hist` for
    /// `history`). `None` when nothing is that close.
    pub(super) fn closest<'a>(name: &str, known: &'a [String]) -> Option<&'a str> {
        use cow_utils::CowUtils;
        let name = name.cow_to_ascii_lowercase();
        let limit = if name.chars().count() <= 4 { 1 } else { 2 };
        known
            .iter()
            .map(|k| (k, edit_distance(&name, k)))
            .filter(|(k, d)| *d <= limit || (name.len() >= 3 && (k.contains(&*name) || name.contains(k.as_str()))))
            .min_by_key(|(_, d)| *d)
            .map(|(k, _)| k.as_str())
    }

    /// Edits between `a` and `b`, by character: insertions, deletions, substitutions and
    /// swaps of two neighbours (`hepl` is one edit from `help`).
    fn edit_distance(a: &str, b: &str) -> usize {
        let a: Vec<char> = a.chars().collect();
        let b: Vec<char> = b.chars().collect();
        let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for (i, row) in d.iter_mut().enumerate() {
            row[0] = i;
        }
        for (j, cell) in d[0].iter_mut().enumerate() {
            *cell = j;
        }
        for i in 1..=a.len() {
            for j in 1..=b.len() {
                let cost = usize::from(a[i - 1] != b[j - 1]);
                let mut best = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + cost);
                if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                    best = best.min(d[i - 2][j - 2] + 1);
                }
                d[i][j] = best;
            }
        }
        d[a.len()][b.len()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::settings_store;

    fn resolve(pages: &InternalPages, url: &str) -> String {
        let url = Url::parse(url).unwrap();
        pages
            .resolve(&url, &settings_store::default_config(), &TabView::default())
            .html
    }

    #[test]
    fn page_name_handles_both_url_forms() {
        assert_eq!(InternalPages::page_name(&Url::parse("gosub://blank").unwrap()), "blank");
        assert_eq!(InternalPages::page_name(&Url::parse("about:blank").unwrap()), "blank");
        assert_eq!(InternalPages::page_name(&Url::parse("gosub://help/").unwrap()), "help");
        assert!(InternalPages::handles(&Url::parse("about:blank").unwrap()));
        assert!(!InternalPages::handles(&Url::parse("https://gosub.io").unwrap()));
    }

    #[test]
    fn builtins_resolve_and_unknown_gets_not_found() {
        let pages = InternalPages::with_builtins();
        assert!(resolve(&pages, "gosub://version").contains("gosub_engine"));
        assert!(resolve(&pages, "about:version").contains("gosub_engine"));
        assert!(resolve(&pages, "gosub://help").contains("gosub://history"));
        let home = resolve(&pages, "gosub://home");
        assert!(home.contains("<svg"), "the submarine");
        assert!(home.contains("href=\"gosub://help\""));
        assert!(home.contains("href=\"https://gosub.io\""));
        let nf = resolve(&pages, "gosub://nope");
        assert!(nf.contains("Page not found"));
        assert!(nf.contains("gosub://nope"));
        assert!(nf.contains("gosub://blank"), "lists the known pages");
        assert!(nf.contains("Engine settings"), "with what each is for");
        assert!(!nf.contains("Did you mean"), "nothing is close to nope");
    }

    #[test]
    fn not_found_suggests_the_page_meant() {
        let pages = InternalPages::with_builtins();
        for (typo, meant) in [
            ("hepl", "help"),
            ("histroy", "history"),
            ("stat", "stats"),
            ("CONFIG", "config"),
        ] {
            let nf = resolve(&pages, &format!("gosub://{typo}"));
            assert!(
                nf.contains(&format!("Did you mean <a href=\"gosub://{meant}\"")),
                "{typo} suggests {meant}"
            );
        }
        // An embedder's page is suggested too, without a description.
        pages.register_html("bookmarks", "<html></html>");
        let nf = resolve(&pages, "about:bookmark");
        assert!(nf.contains("Did you mean <a href=\"gosub://bookmarks\""));
        assert!(
            nf.contains("<span class=\"url\">about:bookmark</span>"),
            "names the address as typed"
        );
    }

    #[test]
    fn an_embedder_can_serve_unknown_pages() {
        let pages = InternalPages::with_builtins();
        pages.set_not_found(Arc::new(|req, known| {
            let guess = InternalPages::suggest(req.name, known).unwrap_or("-");
            Some(PageResponse::html(format!("MINE {} {guess} {}", req.name, known.len())))
        }));
        let known = pages.names().len();
        assert_eq!(resolve(&pages, "gosub://hepl"), format!("MINE hepl help {known}"));
        // Known pages are not its business.
        assert!(resolve(&pages, "gosub://version").contains("gosub_engine"));

        // Declining falls back to the built-in; clearing restores it.
        pages.set_not_found(Arc::new(|_, _| None));
        assert!(resolve(&pages, "gosub://hepl").contains("Page not found"));
        pages.set_not_found(Arc::new(|_, _| Some(PageResponse::html("MINE"))));
        pages.clear_not_found();
        assert!(resolve(&pages, "gosub://hepl").contains("Page not found"));
    }

    #[test]
    fn not_found_without_a_name_asks_for_one() {
        let pages = InternalPages::with_builtins();
        let nf = resolve(&pages, "gosub://");
        assert!(nf.contains("Which page?"));
        assert!(!nf.contains("Did you mean"));
    }

    #[test]
    fn embedder_override_wins_and_can_fall_through() {
        let pages = InternalPages::with_builtins();
        pages.register_html("home", "<html><body>BRANDED</body></html>");
        assert!(resolve(&pages, "gosub://home").contains("BRANDED"));
        // A provider that declines falls through to the built-in.
        pages.register("version", Arc::new(|_| None));
        assert!(resolve(&pages, "gosub://version").contains("gosub_engine"));
        // Unregistering restores the built-in.
        pages.unregister("home");
        assert!(!resolve(&pages, "gosub://home").contains("BRANDED"));
        // New pages can be added.
        pages.register_html("mine", "<html><body>MINE</body></html>");
        assert!(resolve(&pages, "gosub://mine").contains("MINE"));
        assert!(pages.names().iter().any(|n| n == "mine"));
    }

    #[test]
    fn history_page_renders_the_tab_snapshot() {
        use crate::tab::history::History;
        let mut h = History::default();
        h.push(Url::parse("https://a.example/").unwrap(), Some("A".into()));
        h.push(Url::parse("https://b.example/").unwrap(), None);
        let tab = TabView {
            history: h.snapshot(),
            render_backend: "test",
            ..Default::default()
        };
        let pages = InternalPages::with_builtins();
        let html = pages
            .resolve(
                &Url::parse("gosub://history").unwrap(),
                &settings_store::default_config(),
                &tab,
            )
            .html;
        assert!(html.contains("https://a.example/"));
        assert!(html.contains("https://b.example/"));
        assert!(html.contains(">A<"));
    }

    #[test]
    fn stats_page_renders_tab_diagnostics() {
        let tab = TabView {
            render_backend: "test-backend",
            stats: TabStats {
                viewport_width: 1024,
                viewport_height: 768,
                page_height: 4321.0,
                tile_count: 12,
                tile_bytes: 3 * 1024 * 1024,
                ..Default::default()
            },
            ..Default::default()
        };
        let pages = InternalPages::with_builtins();
        let html = pages
            .resolve(
                &Url::parse("gosub://stats").unwrap(),
                &settings_store::default_config(),
                &tab,
            )
            .html;
        assert!(html.contains("1024 × 768"));
        assert!(html.contains("4321 px"));
        assert!(html.contains("12 tiles, 3.0 MiB"));
        assert!(html.contains("test-backend"));
    }

    #[test]
    fn stats_timings_say_what_they_measure() {
        use gosub_shared::timing::Timing;

        let cell = builtins::timing_label("pipeline.rasterize");
        assert!(cell.contains("<code>pipeline.rasterize</code>"));
        assert!(cell.contains(&builtins::escape(Timing::PipelineRasterize.describes())));
    }

    #[test]
    fn stats_timings_leave_an_unknown_name_undescribed() {
        let cell = builtins::timing_label("embedder.<own>");
        assert_eq!(cell, "<code>embedder.&lt;own&gt;</code>");
    }

    #[test]
    fn user_content_is_escaped() {
        let pages = InternalPages::with_builtins();
        let html = resolve(&pages, "gosub://%3Cscript%3E");
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;") || html.contains("%3Cscript%3E"));
    }

    mod config {
        use super::*;
        use gosub_config::settings::{Choice, Constraint, Setting, SettingInfo, SettingKind, Special};

        /// One setting of each control kind, in two sections.
        fn schema() -> Config {
            let flag = SettingInfo::new("ui.flag", "A switch", Setting::Bool(true));
            let mut side = SettingInfo::new("ui.side", "Which side", Setting::String("right".into()));
            side.constraint = Some(Constraint::Enum(vec!["left".into(), "right".into()]));
            side.choices = vec![Choice {
                value: "left".into(),
                label: Some("Left side".into()),
                description: Some("Next to the tabs".into()),
            }];
            let mut retries = SettingInfo::new("net.retries", "How often", Setting::SInt(3));
            retries.constraint = Some(Constraint::Range(vec![(-1, -1), (0, 10)]));
            retries.special = vec![Special {
                value: Setting::SInt(-1),
                name: "forever".into(),
            }];
            retries.unit = Some("times".into());
            let mut zoom = SettingInfo::new("ui.zoom", "How big", Setting::Float(1.0));
            zoom.constraint = Some(Constraint::FloatRange(vec![(0.25, 5.0)]));
            zoom.unit = Some("x".into());
            let mut color = SettingInfo::new("ui.color", "What color", Setting::String("#ff800080".into()));
            color.kind = Some(SettingKind::Color);
            let mut size = SettingInfo::new("net.max_bytes", "How much", Setting::UInt(10 << 20));
            size.kind = Some(SettingKind::Size);
            size.constraint = Some(Constraint::Range(vec![(1024, 1 << 30)]));
            size.restart = true;
            let mut title = SettingInfo::new("ui.title", "The title", Setting::String("New Tab".into()));
            title.label = Some("Default title".into());
            let hosts = SettingInfo::new("net.hosts", "Which hosts", Setting::Map(vec!["a".into(), "b".into()]));
            Config::new([flag, side, retries, zoom, color, size, title, hosts])
        }

        fn render(pages: &InternalPages, settings: &Config, url: &str) -> String {
            pages
                .resolve(&Url::parse(url).unwrap(), settings, &TabView::default())
                .html
        }

        /// POSTs `form` to `gosub://config` as a document at `initiator` would.
        fn post(pages: &InternalPages, settings: &Config, initiator: Option<&str>, form: &[(&str, &str)]) -> String {
            let initiator = initiator.map(|u| Url::parse(u).unwrap());
            let form: Vec<(String, String)> = form.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect();
            pages
                .resolve_from(
                    &Url::parse("gosub://config").unwrap(),
                    settings,
                    &TabView::default(),
                    initiator.as_ref(),
                    Some(&form),
                )
                .html
        }

        /// The token the page's forms carry.
        fn token_of(pages: &InternalPages, settings: &Config) -> String {
            let html = render(pages, settings, "gosub://config");
            let at = html.find("name=\"token\" value=\"").expect("a token field") + 20;
            html[at..at + html[at..].find('"').unwrap()].to_string()
        }

        /// The row of `key`, from its key cell to the next row.
        fn row_of<'a>(html: &'a str, key: &str) -> &'a str {
            let start = html
                .find(&format!("<span style=\"width:340px\"><div><code>{key}</code></div>"))
                .unwrap_or_else(|| panic!("no row {key}"));
            let end = html[start..].find("<div class=\"gr").map_or(html.len(), |e| start + e);
            &html[start..end]
        }

        #[test]
        fn each_setting_gets_the_control_its_schema_asks_for() {
            let pages = InternalPages::with_builtins();
            let settings = schema();
            let html = render(&pages, &settings, "gosub://config");

            assert!(
                row_of(&html, "ui.flag").contains("<input type=\"checkbox\" name=\"value\" value=\"true\" checked>")
            );

            let side = row_of(&html, "ui.side");
            assert!(side.contains("<select name=\"value\">"), "{side}");
            assert!(side.contains("<option value=\"left\">Left side</option>"), "{side}");
            assert!(
                side.contains("<option value=\"right\" selected>right</option>"),
                "{side}"
            );
            assert!(side.contains("Left side: Next to the tabs"), "{side}");

            let retries = row_of(&html, "net.retries");
            assert!(
                retries.contains("<input type=\"number\" name=\"value\" value=\"3\" step=\"1\" min=\"-1\" max=\"10\">"),
                "{retries}"
            );
            assert!(retries.contains("<span class=\"muted\">times</span>"), "{retries}");
            assert!(retries.contains("<code>-1</code> = forever"), "{retries}");
            assert!(retries.contains("Default: <code>3</code>."), "{retries}");
            assert!(retries.contains(">signed<"), "{retries}");

            let zoom = row_of(&html, "ui.zoom");
            assert!(
                zoom.contains("<input type=\"number\" name=\"value\" value=\"1\" step=\"any\" min=\"0.25\" max=\"5\">"),
                "{zoom}"
            );

            let color = row_of(&html, "ui.color");
            assert!(
                color.contains("<input type=\"color\" name=\"value\" value=\"#ff8000\">"),
                "{color}"
            );
            assert!(
                color.contains("name=\"alpha\" value=\"128\""),
                "the alpha survives: {color}"
            );
            assert!(color.contains("string, color"), "{color}");

            let size = row_of(&html, "net.max_bytes");
            assert!(
                size.contains("<input type=\"text\" name=\"value\" value=\"10 MiB\""),
                "{size}"
            );
            assert!(size.contains("Default: <code>10 MiB</code>."), "{size}");
            assert!(size.contains("Restart required."), "{size}");
            assert!(size.contains("unsigned, size"), "{size}");

            let title = row_of(&html, "ui.title");
            assert!(title.contains("<div>Default title</div>"), "the label: {title}");
            assert!(
                title.contains("<input type=\"text\" name=\"value\" value=\"New Tab\""),
                "{title}"
            );
            assert!(!title.contains("Restart required"), "{title}");

            let hosts = row_of(&html, "net.hosts");
            assert!(
                hosts.contains("<input type=\"text\" name=\"value\" value=\"a, b\""),
                "{hosts}"
            );
            assert!(hosts.contains(">map<"), "{hosts}");

            // Each row is a POST form back to this page.
            assert!(html.contains("<form method=\"post\" action=\"gosub://config\">"));
        }

        #[test]
        fn rows_are_grouped_by_section_and_modified_ones_can_be_reset() {
            let pages = InternalPages::with_builtins();
            let settings = schema();
            settings.set("ui.title", Setting::String("Hi".into())).unwrap();
            let html = render(&pages, &settings, "gosub://config");

            let net = html.find("<h2><code>net</code></h2>").expect("a net heading");
            let ui = html.find("<h2><code>ui</code></h2>").expect("a ui heading");
            assert!(net < html.find("<code>net.hosts</code>").unwrap());
            assert!(ui < html.find("<code>ui.flag</code>").unwrap());
            assert!(html.find("<code>net.retries</code>").unwrap() < ui);

            let title = row_of(&html, "ui.title");
            assert!(title.contains("value=\"Hi\""), "{title}");
            assert!(title.contains("<div class=\"mod\">modified</div>"), "{title}");
            assert!(
                title.contains("name=\"action\" value=\"reset\" formnovalidate>Reset</button>"),
                "{title}"
            );
            assert!(html.contains("<div class=\"gr st cur\">") || html.contains("<div class=\"gr cur\">"));
            let flag = row_of(&html, "ui.flag");
            assert!(!flag.contains("Reset"), "{flag}");
            assert!(!flag.contains("modified"), "{flag}");
            assert!(html.contains("8 settings, 1 modified."));
        }

        #[test]
        fn the_filters_are_query_parameters() {
            let pages = InternalPages::with_builtins();
            let settings = schema();
            settings.set("ui.zoom", Setting::Float(2.0)).unwrap();

            // By key, any case.
            let html = render(&pages, &settings, "gosub://config?q=RETR");
            assert!(html.contains("<code>net.retries</code>"));
            assert!(!html.contains("<code>ui.flag</code>"));
            assert!(html.contains("name=\"q\" value=\"RETR\""), "the box keeps the query");
            // By label and by description.
            let html = render(&pages, &settings, "gosub://config?q=default+title");
            assert!(html.contains("<code>ui.title</code>"));
            assert!(!html.contains("<code>net.retries</code>"));
            let html = render(&pages, &settings, "about:config?q=what+color");
            assert!(html.contains("<code>ui.color</code>"));
            assert!(!html.contains("<code>ui.title</code>"));
            // Modified only, and with a query on top.
            let html = render(&pages, &settings, "gosub://config?modified=1");
            assert!(html.contains("<code>ui.zoom</code>"));
            assert!(!html.contains("<code>ui.flag</code>"));
            assert!(html.contains("name=\"modified\" value=\"1\" checked"));
            let html = render(&pages, &settings, "gosub://config?q=retries&modified=1");
            assert!(html.contains("No settings match."));
            // A row's form posts back to the filtered view.
            let html = render(&pages, &settings, "gosub://config?q=zoom&modified=1");
            assert!(html.contains("<form method=\"post\" action=\"gosub://config?q=zoom&amp;modified=1\">"));
        }

        #[test]
        fn a_submission_from_the_page_stores_each_kind_of_value() {
            let pages = InternalPages::with_builtins();
            let settings = schema();
            let token = token_of(&pages, &settings);
            let from = Some("gosub://config?q=x");
            let set = |key: &str, extra: &[(&str, &str)]| {
                let mut form = vec![("token", token.as_str()), ("key", key)];
                form.extend_from_slice(extra);
                let html = post(&pages, &settings, from, &form);
                assert!(html.contains(&format!("Saved <code>{key}</code>.")), "{key}: {html}");
                html
            };

            set("ui.flag", &[]);
            assert_eq!(
                settings.get("ui.flag").unwrap(),
                Some(Setting::Bool(false)),
                "unchecked"
            );
            set("ui.flag", &[("value", "true")]);
            assert_eq!(settings.get("ui.flag").unwrap(), Some(Setting::Bool(true)));
            set("ui.side", &[("value", "left")]);
            assert_eq!(settings.get_string("ui.side"), "left");
            set("net.retries", &[("value", "-1")]);
            assert_eq!(settings.get_sint("net.retries"), -1);
            set("ui.zoom", &[("value", "2.5")]);
            assert_eq!(settings.get_float("ui.zoom"), 2.5);
            set("ui.color", &[("value", "#00ff00"), ("alpha", "128")]);
            assert_eq!(settings.get_string("ui.color"), "#00ff0080");
            let html = set("net.max_bytes", &[("value", "2 MiB")]);
            assert_eq!(settings.get_uint("net.max_bytes"), 2 << 20);
            assert!(html.contains("It takes effect after a restart."));
            assert!(row_of(&html, "net.max_bytes").contains("value=\"2 MiB\""));
            set("ui.title", &[("value", " Two words ")]);
            assert_eq!(
                settings.get_string("ui.title"),
                " Two words ",
                "a string is kept as typed"
            );
            set("net.hosts", &[("value", "x, y ,z")]);
            assert_eq!(settings.get_map("net.hosts"), ["x", "y", "z"]);
            set("net.hosts", &[("value", "")]);
            assert!(settings.get_map("net.hosts").is_empty());
        }

        #[test]
        fn reset_restores_the_default() {
            let pages = InternalPages::with_builtins();
            let settings = schema();
            settings.set("net.retries", Setting::SInt(7)).unwrap();
            let token = token_of(&pages, &settings);
            let html = post(
                &pages,
                &settings,
                Some("gosub://config"),
                &[
                    ("token", &token),
                    ("key", "net.retries"),
                    ("value", "9"),
                    ("action", "reset"),
                ],
            );
            assert!(
                html.contains("Reset <code>net.retries</code> to its default."),
                "{html}"
            );
            assert_eq!(settings.get_sint("net.retries"), 3);
            assert!(!settings.is_overridden("net.retries"));
            assert!(!row_of(&html, "net.retries").contains("modified"));
        }

        #[test]
        fn a_color_that_was_not_stored_keeps_what_was_typed() {
            let pages = InternalPages::with_builtins();
            let settings = schema();
            settings.set("ui.color", Setting::String("#ff800080".into())).unwrap();
            let token = token_of(&pages, &settings);

            for alpha in ["", "256"] {
                let form = [
                    ("token", token.as_str()),
                    ("key", "ui.color"),
                    ("value", "#00ff00"),
                    ("alpha", alpha),
                ];
                let html = post(&pages, &settings, Some("gosub://config"), &form);
                let row = row_of(&html, "ui.color");
                assert!(row.contains("type=\"color\" name=\"value\" value=\"#00ff00\""), "{row}");
                assert!(row.contains(&format!("name=\"alpha\" value=\"{alpha}\"")), "{row}");
            }
            assert_eq!(settings.get_string("ui.color"), "#ff800080");
        }

        #[test]
        fn an_invalid_value_is_shown_and_not_stored() {
            let pages = InternalPages::with_builtins();
            let settings = schema();
            settings.set("ui.title", Setting::String("Kept".into())).unwrap();
            let token = token_of(&pages, &settings);
            let try_set = |key: &str, extra: &[(&str, &str)]| {
                let mut form = vec![("token", token.as_str()), ("key", key)];
                form.extend_from_slice(extra);
                post(&pages, &settings, Some("gosub://config"), &form)
            };

            // Outside its range: the store's error, and the typed value back in the box.
            let html = try_set("net.retries", &[("value", "11")]);
            assert!(html.contains("Not saved: <code>net.retries</code>: "), "{html}");
            assert!(html.contains("not allowed by its constraint"), "{html}");
            let row = row_of(&html, "net.retries");
            assert!(row.contains("value=\"11\""), "{row}");
            assert!(row.contains("<div class=\"err\">"), "{row}");
            assert_eq!(settings.get_sint("net.retries"), 3);

            for (key, value) in [
                ("net.retries", "three"),
                ("net.max_bytes", "10 XB"),
                ("net.max_bytes", "1 GiB 1"),
                ("net.max_bytes", "10"),
                ("ui.zoom", "NaN"),
                ("ui.zoom", "9"),
                ("ui.side", "middle"),
                ("ui.color", "red"),
            ] {
                let html = try_set(key, &[("value", value), ("alpha", "255")]);
                assert!(
                    html.contains(&format!("Not saved: <code>{key}</code>: ")),
                    "{key}={value}"
                );
            }
            let html = try_set("ui.color", &[("value", "#00ff00"), ("alpha", "256")]);
            assert!(html.contains("alpha is not a number from 0 to 255"), "{html}");

            assert_eq!(settings.get_uint("net.max_bytes"), 10 << 20);
            assert_eq!(settings.get_float("ui.zoom"), 1.0);
            assert_eq!(settings.get_string("ui.side"), "right");
            assert_eq!(settings.get_string("ui.color"), "#ff800080");
            assert_eq!(settings.get_string("ui.title"), "Kept", "the rest stays");
            // An unknown key is an error, not a panic.
            let html = try_set("no.such", &[("value", "1")]);
            assert!(html.contains("no such setting"), "{html}");
        }

        /// Writes `ui.title` from `initiator` with `token`; whether it changed.
        fn writes(pages: &InternalPages, settings: &Config, initiator: Option<&str>, token: Option<&str>) -> bool {
            settings.remove("ui.title").unwrap();
            let mut form = vec![("key", "ui.title"), ("value", "Owned")];
            if let Some(token) = token {
                form.push(("token", token));
            }
            let html = post(pages, settings, initiator, &form);
            let changed = settings.get_string("ui.title") == "Owned";
            assert_eq!(
                html.contains("Not saved: the change did not come from this page."),
                !changed,
                "{html}"
            );
            changed
        }

        #[test]
        fn only_a_form_on_the_config_page_writes() {
            let pages = InternalPages::with_builtins();
            let settings = schema();
            let token = token_of(&pages, &settings);
            let token = Some(token.as_str());
            for from in [
                Some("https://evil.test/"),
                Some("http://evil.test/config"),
                Some("file:///home/u/config.html"),
                Some("gosub://history"),
                Some("about:blank"),
                Some("gosub://configx"),
                // The address bar, a reload, back and forward.
                None,
            ] {
                assert!(!writes(&pages, &settings, from, token), "from {from:?}");
            }
            assert!(writes(&pages, &settings, Some("gosub://config"), token));
            assert!(writes(&pages, &settings, Some("about:config?q=title"), token));
        }

        #[test]
        fn a_wrong_or_missing_token_writes_nothing() {
            let pages = InternalPages::with_builtins();
            let settings = schema();
            let token = token_of(&pages, &settings);
            let other = token_of(&InternalPages::with_builtins(), &settings);
            assert_ne!(token, other, "a token per registry");
            assert_eq!(token.len(), 32);
            for wrong in [None, Some(""), Some("x"), Some(other.as_str()), Some(&token[..31])] {
                assert!(!writes(&pages, &settings, Some("gosub://config"), wrong), "{wrong:?}");
            }
            assert!(writes(&pages, &settings, Some("gosub://config"), Some(&token)));
        }

        #[test]
        fn a_query_string_is_not_a_submission() {
            let pages = InternalPages::with_builtins();
            let settings = schema();
            let token = token_of(&pages, &settings);
            let url = format!("gosub://config?token={token}&key=ui.title&value=Owned");
            let html = pages
                .resolve_from(
                    &Url::parse(&url).unwrap(),
                    &settings,
                    &TabView::default(),
                    Some(&Url::parse("gosub://config").unwrap()),
                    None,
                )
                .html;
            assert_eq!(settings.get_string("ui.title"), "New Tab");
            assert!(!html.contains("Saved"));
        }

        #[test]
        fn an_embedder_config_page_still_wins() {
            let pages = InternalPages::with_builtins();
            let settings = schema();
            let token = token_of(&pages, &settings);
            pages.register_html("config", "<html><body>MINE</body></html>");
            let html = post(
                &pages,
                &settings,
                Some("gosub://config"),
                &[("token", &token), ("key", "ui.title"), ("value", "Owned")],
            );
            assert!(html.contains("MINE"));
            assert_eq!(settings.get_string("ui.title"), "New Tab", "the built-in never ran");
            // One that declines hands the request to the built-in.
            pages.register("config", Arc::new(|_| None));
            post(
                &pages,
                &settings,
                Some("gosub://config"),
                &[("token", &token), ("key", "ui.title"), ("value", "Owned")],
            );
            assert_eq!(settings.get_string("ui.title"), "Owned");
        }

        #[test]
        fn the_engine_schema_renders() {
            let pages = InternalPages::with_builtins();
            let html = resolve(&pages, "gosub://config");
            assert_eq!(
                html.matches("<h2><code>useragent.fonts</code></h2>").count(),
                1,
                "one heading, though useragent.fonts.family sorts between its keys"
            );
            assert!(row_of(&html, "net.document.max_bytes").contains("value=\"10 MiB\""));
            assert!(row_of(&html, "renderer.clear_color").contains("type=\"color\""));
            assert!(row_of(&html, "useragent.tab.close_button").contains("<select name=\"value\">"));
        }
    }
}
