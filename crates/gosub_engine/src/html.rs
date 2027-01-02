//! HTML parsing entry points and the render-side configuration traits.
mod parser;
pub use parser::read_document_source;

pub use parser::parse_main_document_stream;
pub(crate) use parser::policy_token;
pub use parser::{
    document_referrer_policy, header_referrer_policy, DocumentError, DocumentParse, HtmlParseConfig, PageFetcher,
    ResourceHint, ScriptHostSource,
};

use gosub_css3::system::Css3System;
use gosub_fontmanager::ParleyFontSystem;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::parser::Html5Parser;
use gosub_interface::config::ModuleConfiguration;
use gosub_interface::document::Document as _;
use gosub_interface::font_system::FontSystem;
use gosub_interface::node::NodeType;
use gosub_interface::render::backend::{CompositorSink, RenderBackend};
use gosub_render_pipeline::render::backends::null::NullBackend;
use gosub_render_pipeline::render::DefaultCompositor;
use gosub_shared::node::NodeId;
use std::marker::PhantomData;

/// The engine's default config, wiring the gosub_html5 document implementation together with the
/// gosub_css3 style system, parameterized over the render backend `B`, font system `F`, and
/// compositor sink `S` - in that order, so the rarely-changed compositor falls off as a default.
///
/// Embedders that use the default parse stack pick a backend (and optionally a font system):
/// `DefaultRenderConfig<CairoBackend, PangoFontSystem>`. With no parameters, `DefaultRenderConfig` is the
/// headless `DefaultRenderConfig<NullBackend, ParleyFontSystem, DefaultCompositor>`. Embedders that also
/// want a custom CSS/DOM/parser stack implement [`ModuleConfiguration`] + [`RenderConfiguration`] on their
/// own type instead.
#[allow(clippy::type_complexity)] // PhantomData marker carrying the three config type params
pub struct DefaultRenderConfig<B = NullBackend, F = ParleyFontSystem, S = DefaultCompositor>(
    PhantomData<fn() -> (B, F, S)>,
);

// `DefaultRenderConfig` is a zero-sized marker; its Clone/Debug/PartialEq are independent of `B`/`S`/`F`
// (which are never instantiated), so we impl them by hand rather than deriving bounds on them.
impl<B, F, S> Clone for DefaultRenderConfig<B, F, S> {
    fn clone(&self) -> Self {
        Self(PhantomData)
    }
}
impl<B, F, S> std::fmt::Debug for DefaultRenderConfig<B, F, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DefaultRenderConfig")
    }
}
impl<B, F, S> PartialEq for DefaultRenderConfig<B, F, S> {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl<B, F, S> ModuleConfiguration for DefaultRenderConfig<B, F, S>
where
    B: RenderBackend + Send + Sync + 'static,
    S: CompositorSink + 'static,
    F: FontSystem + Default,
{
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

/// A [`ModuleConfiguration`] this engine can actually drive: it pins `Document = DocumentImpl<Self>`
/// (the HTML parser produces that concrete type) and names the runtime render components.
///
/// `RenderBackend`/`CompositorSink` live here rather than on `ModuleConfiguration` so that
/// parse-only configs (parser test harnesses, fuzz targets) - which never render and must not
/// depend on the renderer crates - only implement `ModuleConfiguration`. Engine code bounds on
/// `C: RenderConfiguration`; the public `ModuleConfiguration` stays render-agnostic.
pub trait RenderConfiguration: ModuleConfiguration<Document = DocumentImpl<Self>> {
    /// Low-level render backend (Cairo, Skia, Vello, null, …).
    type RenderBackend: RenderBackend + Send + Sync;
    /// Receives finished frames from the render backend.
    type CompositorSink: CompositorSink;
    /// Font system used for text measurement (layout) and shared with the renderer for drawing.
    /// The engine owns one instance, created via `Default`, and hands it to both.
    type FontSystem: FontSystem + Default;

    /// A stage-6 tile rasterizer for a forked renderer process, or `None`
    /// if forked renderers should stop after painting. The broker uses it too,
    /// on the zone's font system, for the engine's own pages when the backend
    /// has no rasterizer of its own: they are rendered there, not in a renderer.
    fn forked_tile_rasterizer(
        font_system: std::sync::Arc<parking_lot::Mutex<dyn gosub_interface::font_system::FontSystem>>,
    ) -> Option<Box<dyn gosub_render_pipeline::rasterizer::Rasterable + Send + Sync>> {
        let _ = font_system;
        None
    }
}

impl<B, F, S> RenderConfiguration for DefaultRenderConfig<B, F, S>
where
    B: RenderBackend + Send + Sync + 'static,
    S: CompositorSink + 'static,
    F: FontSystem + Default,
{
    type RenderBackend = B;
    type CompositorSink = S;
    type FontSystem = F;

    /// A CPU tile rasterizer for forked renderers, when one is compiled in
    /// (`cairo-tiles`, else `skia-tiles`). Independent of `B`: a GPU backend in
    /// the broker still receives isolated tiles as CPU pixels.
    fn forked_tile_rasterizer(
        font_system: std::sync::Arc<parking_lot::Mutex<dyn gosub_interface::font_system::FontSystem>>,
    ) -> Option<Box<dyn gosub_render_pipeline::rasterizer::Rasterable + Send + Sync>> {
        #[cfg(feature = "cairo-tiles")]
        {
            Some(Box::new(gosub_renderer_cairo::CairoRasterizer::with_font_system(
                font_system,
            )))
        }
        #[cfg(all(feature = "skia-tiles", not(feature = "cairo-tiles")))]
        {
            Some(Box::new(gosub_renderer_skia::SkiaRasterizer::with_font_system(
                1.0,
                font_system,
            )))
        }
        #[cfg(not(any(feature = "cairo-tiles", feature = "skia-tiles")))]
        {
            let _ = font_system;
            None
        }
    }
}

/// The parsed document type used by the engine for a given config (defaults to [`DefaultRenderConfig`]).
pub type EngineDocument<C = DefaultRenderConfig> = DocumentImpl<C>;

/// Extract the text content of the first `<title>` element in the document.
pub fn document_title<C: RenderConfiguration>(doc: &EngineDocument<C>) -> Option<String> {
    find_title(doc, doc.root())
}

/// The `content` of the document's viewport `<meta>`: the last `<meta name="viewport">` with a
/// `content`, wherever it sits, as Blink and WebKit take it (css-viewport-1 does not say which
/// one counts when there are several).
pub fn viewport_meta_content<C: RenderConfiguration>(doc: &EngineDocument<C>) -> Option<String> {
    let mut found = None;
    for node in tree_order(doc, doc.root()) {
        if doc.tag_name(node).is_some_and(|t| t.eq_ignore_ascii_case("meta"))
            && doc
                .attribute(node, "name")
                .is_some_and(|n| n.eq_ignore_ascii_case("viewport"))
        {
            if let Some(content) = doc.attribute(node, "content") {
                found = Some(content.to_string());
            }
        }
    }
    found
}

/// Whether `node_id` is a text-editable control: `<textarea>`, a text-like
/// `<input>`, or `contenteditable`.
pub fn is_text_input<C: RenderConfiguration>(doc: &EngineDocument<C>, node_id: NodeId) -> bool {
    match doc.tag_name(node_id) {
        Some("textarea") => true,
        Some("input") => !doc.attribute(node_id, "type").is_some_and(|t| {
            [
                "button", "submit", "reset", "checkbox", "radio", "range", "color", "file", "image", "hidden",
            ]
            .iter()
            .any(|k| t.eq_ignore_ascii_case(k))
        }),
        _ => crate::engine::focus::is_contenteditable(doc, node_id),
    }
}

/// Every `#fragment` target of a laid-out page - elements with an `id`, and
/// `<a name>`s - with where each starts, in document order (layout ids are
/// handed out in tree order), so the first match is the one the spec wants.
/// A remotely rendered page ships these to the broker, which has no layout;
/// the renderer caps that payload, a local lookup sees every target.
pub(crate) fn collect_fragment_targets<C: RenderConfiguration>(
    layer_list: &gosub_render_pipeline::layering::layer::LayerList,
    doc: &EngineDocument<C>,
) -> Vec<crate::fork_server::protocol::FragmentTarget> {
    use crate::fork_server::protocol::FragmentTarget;

    let mut nodes: Vec<_> = layer_list.layout_tree.arena.values().collect();
    nodes.sort_by_key(|n| n.id.as_u64());
    let mut targets = Vec::new();
    for node in nodes {
        let dom = node.dom_node_id;
        let y = layer_list.to_page(node.id, node.box_model.border_box).y;
        if let Some(id) = doc.attribute(dom, "id") {
            targets.push(FragmentTarget {
                name: id.to_string(),
                by_id: true,
                y,
            });
        }
        if doc.tag_name(dom) == Some("a") {
            if let Some(name) = doc.attribute(dom, "name") {
                targets.push(FragmentTarget {
                    name: name.to_string(),
                    by_id: false,
                    y,
                });
            }
        }
    }
    targets
}

/// The referrer policy a link or form asks for the navigation it starts, over its document's
/// (HTML, "follow the hyperlink" and "plan to navigate"): `no-referrer` when its `rel` has
/// `noreferrer`, which wins, else what an `<a>`'s `referrerpolicy` attribute names. A form has
/// no `referrerpolicy`. `None` leaves the document's policy.
pub fn link_referrer_policy<C: RenderConfiguration>(
    doc: &EngineDocument<C>,
    id: NodeId,
) -> Option<gosub_sonar::ReferrerPolicy> {
    let tag = doc.tag_name(id)?;
    let is_a = tag.eq_ignore_ascii_case("a");
    if !is_a && !tag.eq_ignore_ascii_case("form") {
        return None;
    }
    let noreferrer = doc.attribute(id, "rel").is_some_and(|rel| {
        rel.split_ascii_whitespace()
            .any(|t| t.eq_ignore_ascii_case("noreferrer"))
    });
    if noreferrer {
        return Some(gosub_sonar::ReferrerPolicy::NoReferrer);
    }
    if !is_a {
        return None;
    }
    doc.attribute(id, "referrerpolicy").and_then(parser::policy_token)
}

/// The document's icon: the first `<link rel="icon">` (or `shortcut icon`,
/// `apple-touch-icon*`) resolved against `base_url`, else `/favicon.ico` for
/// http(s) documents.
pub fn favicon_url<C: RenderConfiguration>(doc: &EngineDocument<C>, base_url: &url::Url) -> Option<url::Url> {
    let is_icon = |node: NodeId| {
        doc.tag_name(node).is_some_and(|t| t.eq_ignore_ascii_case("link"))
            && doc.attribute(node, "rel").is_some_and(|rel| {
                rel.split_ascii_whitespace().any(|t| {
                    // Compared as bytes: slicing the `str` at 16 panics when a
                    // page puts a multi-byte character across that offset.
                    t.eq_ignore_ascii_case("icon")
                        || t.as_bytes()
                            .get(..16)
                            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"apple-touch-icon"))
                })
            })
    };

    tree_order(doc, doc.root())
        .filter(|&node| is_icon(node))
        .find_map(|node| doc.attribute(node, "href").and_then(|h| base_url.join(h).ok()))
        .or_else(|| {
            matches!(base_url.scheme(), "http" | "https")
                .then(|| base_url.join("/favicon.ico").ok())
                .flatten()
        })
}

/// The nodes below `root`, in tree order. With a stack, not by recursion: a script can nest
/// elements deeper than the thread's stack allows.
fn tree_order<C: RenderConfiguration>(doc: &EngineDocument<C>, root: NodeId) -> impl Iterator<Item = NodeId> + '_ {
    let mut stack: Vec<NodeId> = doc.children(root).iter().rev().copied().collect();
    std::iter::from_fn(move || {
        let node = stack.pop()?;
        stack.extend(doc.children(node).iter().rev());
        Some(node)
    })
}

fn find_title<C: RenderConfiguration>(doc: &EngineDocument<C>, node_id: NodeId) -> Option<String> {
    // a stack, not recursion, as in `tree_order`; no <title> is looked for inside another
    let mut stack: Vec<NodeId> = doc.children(node_id).iter().rev().copied().collect();
    while let Some(child) = stack.pop() {
        if doc.node_type(child) != NodeType::ElementNode {
            continue;
        }

        let is_title = doc.tag_name(child).is_some_and(|t| t.eq_ignore_ascii_case("title"));
        if !is_title {
            stack.extend(doc.children(child).iter().rev());
            continue;
        }

        let mut text = String::new();
        for &t in doc.children(child) {
            if doc.node_type(t) != NodeType::TextNode {
                continue;
            }
            if let Some(v) = doc.text_value(t) {
                text.push_str(v);
            }
        }
        let trimmed = text.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
        // Empty <title>: keep scanning siblings (an empty title is not recursed into).
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use gosub_sonar::ReferrerPolicy;

    fn policy_of(html: &str) -> Option<ReferrerPolicy> {
        let doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
        let id = doc.node_by_named_id("x").expect("an element with id x");
        link_referrer_policy::<DefaultRenderConfig>(&doc, id)
    }

    /// `rel="noreferrer"` wins over the attribute; the attribute is matched whole and without
    /// the meta's legacy keywords; a form takes only `rel`.
    #[test]
    fn a_link_or_form_asks_for_its_own_referrer_policy() {
        let a = |attrs: &str| policy_of(&format!(r#"<a id="x" href="/t" {attrs}>t</a>"#));
        assert_eq!(a(""), None);
        assert_eq!(a(r#"referrerpolicy="Origin""#), Some(ReferrerPolicy::Origin));
        assert_eq!(a(r#"rel="nofollow NoReferrer""#), Some(ReferrerPolicy::NoReferrer));
        assert_eq!(
            a(r#"rel="noreferrer" referrerpolicy="unsafe-url""#),
            Some(ReferrerPolicy::NoReferrer)
        );
        for invalid in ["never", " origin", "origin no-referrer", ""] {
            assert_eq!(a(&format!(r#"referrerpolicy="{invalid}""#)), None, "{invalid:?}");
        }

        let form = |attrs: &str| policy_of(&format!(r#"<form id="x" action="/s" {attrs}></form>"#));
        assert_eq!(form(r#"rel="noreferrer""#), Some(ReferrerPolicy::NoReferrer));
        assert_eq!(form(r#"referrerpolicy="origin""#), None);
        assert_eq!(policy_of(r#"<img id="x" src="/i.png" referrerpolicy="origin">"#), None);
    }

    /// A script can nest elements as deep as it likes. The document's title, viewport and icon
    /// are still found, without running out of stack, below 100 000 levels.
    #[test]
    fn a_deep_tree_is_searched_without_running_out_of_stack() {
        use gosub_shared::attributes::Attributes;
        use gosub_shared::byte_stream::Location;

        let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>("<!doctype html><body id=b>");
        let element = |doc: &mut EngineDocument<DefaultRenderConfig>, name: &str, attrs: &[(&str, &str)]| {
            let mut attributes = Attributes::new();
            for (name, value) in attrs {
                attributes.insert((*name).to_string(), (*value).to_string());
            }
            doc.create_element(
                name,
                Some(gosub_html5::node::HTML_NAMESPACE),
                attributes,
                Location::default(),
            )
        };
        let mut parent = doc.node_by_named_id("b").expect("a body");
        for _ in 0..100_000 {
            let div = element(&mut doc, "div", &[]);
            doc.attach_node(div, parent, None).expect("attached");
            parent = div;
        }
        let title = element(&mut doc, "title", &[]);
        let text = doc.create_text("deep", Location::default());
        let meta = element(&mut doc, "meta", &[("name", "viewport"), ("content", "width=1")]);
        let link = element(&mut doc, "link", &[("rel", "icon"), ("href", "/deep.png")]);
        for node in [title, meta, link] {
            doc.attach_node(node, parent, None).expect("attached");
        }
        doc.attach_node(text, title, None).expect("attached");

        let base = url::Url::parse("https://example.com/").expect("a url");
        assert_eq!(document_title(&doc).as_deref(), Some("deep"));
        assert_eq!(viewport_meta_content(&doc).as_deref(), Some("width=1"));
        assert_eq!(
            favicon_url(&doc, &base).map(String::from).as_deref(),
            Some("https://example.com/deep.png")
        );
    }
}
