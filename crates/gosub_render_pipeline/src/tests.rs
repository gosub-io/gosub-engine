//! Integration tests: parse real HTML+CSS through the gosub parsers and verify
//! the pipeline's RenderTree is built correctly.

#[cfg(test)]
mod rendertree_from_engine {
    use std::sync::Arc;

    use gosub_css3::system::Css3System;
    use gosub_html5::document::document_impl::DocumentImpl;
    use gosub_html5::html_compile;
    use gosub_html5::parser::Html5Parser;
    use gosub_interface::config::ModuleConfiguration;
    use gosub_interface::css3::CssSystem as _;
    use gosub_interface::document::Document as _;

    use crate::common::document::pipeline_doc::GosubDocumentAdapter;
    use crate::rendertree_builder::tree::RenderTree;
    use gosub_interface::style::{LengthPercentage, LengthPercentageAuto, LetterSpacing, LineHeight};

    // Minimal config wiring gosub_html5 + gosub_css3 together.
    #[derive(Clone, Debug, PartialEq)]
    struct Config;

    impl ModuleConfiguration for Config {
        type CssSystem = Css3System;
        type Document = DocumentImpl<Self>;
        type HtmlParser = Html5Parser<'static, Self>;
    }

    /// Parse HTML (with optional inline `<style>`), add the UA stylesheet, and
    /// return a RenderTree built from `GosubDocumentAdapter`.
    fn parse_to_rendertree(html: &str) -> RenderTree {
        let mut doc = html_compile::<Config>(html);

        // Add the browser UA stylesheet so default display values are available.
        let ua = Css3System::load_default_useragent_stylesheet();
        doc.add_stylesheet(ua);

        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let mut rt = RenderTree::new(Arc::new(adapter));
        rt.parse().expect("failed to build render tree");
        rt
    }

    /// Inline SVG is handed to an XML parser. HTML's `&nbsp;`, raw script text, and open-only
    /// `<br>` must not leak into that handoff, including inside `foreignObject`.
    #[test]
    fn inline_svg_serialization_reaches_layout_as_svg() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::{CanLayout, ElementContext};

        let tree = parse_to_rendertree(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10">
              <desc data-value="&amp;&quot;&lt;&gt;&nbsp;">A &amp; B &lt; C &gt; D &nbsp;</desc>
              <foreignObject><div><br><script>if (a < b && b > c) "&nbsp;";</script></div></foreignObject>
              <rect width="20" height="10"/>
            </svg>"#,
        );
        let layout = TaffyLayouter::new().layout(tree, Some(Dimension::new(800.0, 600.0)), 1.0);
        assert!(
            layout
                .arena
                .values()
                .any(|el| matches!(&el.context, ElementContext::Svg(_))),
            "inline SVG failed to decode and fell back to ordinary element layout"
        );
    }

    /// The SVG decoder never sees the page's CSS, so the root `<svg>` carries its computed
    /// `fill`, `stroke` and `color` (GOS-360). They replace the root's own attributes, which the
    /// cascade already weighed as presentation attributes.
    #[test]
    fn inline_svg_root_takes_the_computed_paint() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_shared::node::NodeId;
        use resvg::usvg;

        fn find(a: &GosubDocumentAdapter<Config>, node: NodeId) -> Option<NodeId> {
            if a.doc.tag_name(node) == Some("svg") {
                return Some(node);
            }
            a.doc.children(node).iter().find_map(|&child| find(a, child))
        }
        let xml = |html: &str| {
            let mut doc = html_compile::<Config>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
            let svg = find(&adapter, adapter.doc.root()).expect("an svg");
            adapter.svg_xml(svg)
        };
        let path_fill = |xml: &str| {
            let tree = usvg::Tree::from_str(xml, &usvg::Options::default()).expect("the svg decodes");
            let usvg::Node::Path(path) = &tree.root().children()[0] else {
                panic!("not a path");
            };
            match path.fill().map(usvg::Fill::paint) {
                Some(usvg::Paint::Color(c)) => Some((c.red, c.green, c.blue)),
                _ => None,
            }
        };

        // Apple's nav: no fill in the SVG that counts, the colour comes from the link.
        let apple = xml(r#"<style>a { color: #fff } svg { fill: currentColor }</style>
            <a><svg viewBox="0 0 10 10" fill="black"><path d="M0 0H10V10z"/></svg></a>"#);
        assert!(
            apple.starts_with(r##"<svg viewBox="0 0 10 10" fill="currentColor" stroke="none" color="#ffffff""##),
            "{apple}"
        );
        assert_eq!(path_fill(&apple), Some((255, 255, 255)));

        // Without CSS the root's own attribute stands, and a path's own fill still wins.
        let own = xml(r#"<svg viewBox="0 0 10 10" fill="red"><path d="M0 0H10V10z"/></svg>"#);
        assert_eq!(path_fill(&own), Some((255, 0, 0)));
        let path = xml(
            r#"<style>svg { fill: red }</style><svg viewBox="0 0 10 10"><path fill="blue" d="M0 0H10V10z"/></svg>"#,
        );
        assert_eq!(path_fill(&path), Some((0, 0, 255)));
    }

    /// Elements inside an inline SVG take the SVG properties their own rules declared, as a
    /// `style` attribute the decoder reads (GOS-362). Inherited values stay out of it, so a
    /// `<use>` still hands its paint down to what it references.
    #[test]
    fn inline_svg_descendants_take_their_declared_css() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_shared::node::NodeId;
        use resvg::usvg;

        fn find(a: &GosubDocumentAdapter<Config>, node: NodeId) -> Option<NodeId> {
            if a.doc.tag_name(node) == Some("svg") {
                return Some(node);
            }
            a.doc.children(node).iter().find_map(|&child| find(a, child))
        }
        let tree = |html: &str| {
            let mut doc = html_compile::<Config>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
            let svg = find(&adapter, adapter.doc.root()).expect("an svg");
            let xml = adapter.svg_xml(svg);
            usvg::Tree::from_str(&xml, &usvg::Options::default()).unwrap_or_else(|e| panic!("{e}: {xml}"))
        };
        let rgb = |paint: &usvg::Paint| match paint {
            usvg::Paint::Color(c) => Some((c.red, c.green, c.blue)),
            _ => None,
        };
        let path = |tree: &usvg::Tree, id: &str| match tree.node_by_id(id) {
            Some(usvg::Node::Path(path)) => Some(path.clone()),
            _ => None,
        };
        let fill = |tree: &usvg::Tree, id: &str| path(tree, id).and_then(|p| p.fill().and_then(|f| rgb(f.paint())));
        let d = r#"d="M0 0H10V10z""#;

        // demo.wireleaf.org: `var()` in the presentation attributes.
        let leaf = tree(&format!(
            r#"<style>:root {{ --leaf: #3f8f63; --stem: #5b4a36 }}</style>
            <svg viewBox="0 0 24 24"><path id="s" fill="none" stroke="var(--stem)" stroke-width="1.2" {d}/><path id="l" fill="var(--leaf)" {d}/></svg>"#
        ));
        assert_eq!(fill(&leaf, "l"), Some((63, 143, 99)));
        let stem = path(&leaf, "s")
            .and_then(|p| p.stroke().cloned())
            .expect("the stem is stroked");
        assert_eq!(rgb(stem.paint()), Some((91, 74, 54)));

        // GOV.UK: a class rule on an element inside the SVG, with the rest of the SVG white.
        let gov = tree(&format!(
            r#"<style>svg {{ fill: #fff }} .dot {{ fill: #00ffe0 }}</style>
            <svg viewBox="0 0 24 24"><path id="a" {d}/><path id="b" class="dot" {d}/></svg>"#
        ));
        assert_eq!(fill(&gov, "a"), Some((255, 255, 255)));
        assert_eq!(fill(&gov, "b"), Some((0, 255, 224)));

        // Properties outside the typed style, `display: none`, and the element's own `style`.
        let more = tree(&format!(
            r#"<style>.w {{ stroke: blue; stroke-width: 3px }} .gone {{ display: none }} .own {{ fill: red }}</style>
            <svg viewBox="0 0 24 24"><path id="w" class="w" {d}/><path id="gone" class="gone" {d}/><path id="own" class="own" style="stroke: lime" {d}/></svg>"#
        ));
        assert_eq!(
            path(&more, "w").and_then(|p| p.stroke().map(|s| s.width().get())),
            Some(3.0)
        );
        assert!(path(&more, "gone").is_none(), "display: none still painted");
        assert_eq!(fill(&more, "own"), Some((255, 0, 0)));
        let own_stroke = path(&more, "own").and_then(|p| p.stroke().and_then(|s| rgb(s.paint())));
        assert_eq!(own_stroke, Some((0, 255, 0)));

        // Colours the decoder cannot read are written as ones it can, and `currentcolor` keeps
        // following `color`.
        let colors = tree(&format!(
            r#"<style>.ok {{ fill: oklch(62.8% 0.2577 29.23) }} .cur {{ fill: currentcolor; color: blue }}</style>
            <svg viewBox="0 0 24 24"><path id="ok" class="ok" {d}/><path id="cur" class="cur" {d}/></svg>"#
        ));
        let (r, g, b) = fill(&colors, "ok").expect("oklch red");
        assert!(r > 240 && g < 20 && b < 20, "{:?}", (r, g, b));
        assert_eq!(fill(&colors, "cur"), Some((0, 0, 255)));

        // An `!important` in the element's own `style` would beat its resolved copy in the decoder.
        // A custom property ends the decoder's parse of the attribute.
        let important = tree(&format!(
            r#"<svg viewBox="0 0 24 24"><path id="i" style="--ink: red; fill: var(--ink) !important" {d}/></svg>"#
        ));
        assert_eq!(fill(&important, "i"), Some((255, 0, 0)));

        // A comment in the element's own `style` does not swallow the declaration after it.
        let commented = tree(&format!(
            r#"<svg viewBox="0 0 24 24"><path id="c" style="--note: /* ( */ 0; transform: matrix(1,0,0,1,10,0)" {d}/></svg>"#
        ));
        assert_eq!(path(&commented, "c").map(|p| p.abs_transform().tx), Some(10.0));
        let url = tree(&format!(
            r#"<svg viewBox="0 0 24 24"><path id="u" style="--note: url(https://example.org/*); transform: matrix(1,0,0,1,10,0)" {d}/></svg>"#
        ));
        assert_eq!(path(&url, "u").map(|p| p.abs_transform().tx), Some(10.0));

        // The root's opacity fades its box as a layer, so the decoder must not apply it again.
        fn opacities(group: &usvg::Group, out: &mut Vec<(String, f32)>) {
            out.push((group.id().to_string(), group.opacity().get()));
            for node in group.children() {
                if let usvg::Node::Group(group) = node {
                    opacities(group, out);
                }
            }
        }
        let faded = tree(&format!(
            r#"<style>svg {{ opacity: 0.5 }} .half {{ opacity: 0.5 }}</style>
            <svg viewBox="0 0 24 24" style="opacity: 0.5"><g id="g" class="half"><path {d}/></g></svg>"#
        ));
        let mut groups = Vec::new();
        opacities(faded.root(), &mut groups);
        assert_eq!(
            groups.iter().filter(|(_, opacity)| *opacity < 1.0).collect::<Vec<_>>(),
            [&("g".to_string(), 0.5)]
        );

        // A sprite: nothing declared on the referenced path, so the `<use>` paints it.
        let sprite = tree(&format!(
            r##"<style>svg {{ fill: black }}</style>
            <svg viewBox="0 0 24 24"><defs><path id="p" {d}/></defs><use href="#p" fill="red"/></svg>"##
        ));
        let used = sprite.root().children().iter().find_map(|node| match node {
            usvg::Node::Group(group) => group.children().iter().find_map(|node| match node {
                usvg::Node::Path(path) => path.fill().and_then(|f| rgb(f.paint())),
                _ => None,
            }),
            _ => None,
        });
        assert_eq!(used, Some((255, 0, 0)));
    }

    /// Range and meter attributes are read with HTML's rules for parsing floating-point numbers
    /// (#1392). `NaN` used to reach `f64::clamp` as a bound and panic layout; `inf` and `1e999`
    /// were taken as numbers. Each is an error now, and the attribute's default applies.
    #[test]
    fn non_numeric_range_and_meter_attributes_fall_back_to_their_defaults() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::{CanLayout, ElementContext, FormControl};

        let html = r#"<html><body>
          <input id="nan-min" type="range" min="NaN">
          <input id="inf" type="range" max="1e999" value="inf">
          <input id="lenient" type="range" value=" +25px">
          <input id="huge" type="range" min="-1e308" max="1e308" value="1e308">
          <meter id="nan-low" low="nan" value="0.5"></meter>
          <meter id="meter-nan-min" min="NaN" value="0.25"></meter>
        </body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = Arc::new(GosubDocumentAdapter::<Config>::new(Arc::new(doc)));
        let ids = ["nan-min", "inf", "lenient", "huge", "nan-low", "meter-nan-min"];
        let nodes: Vec<_> = ids
            .iter()
            .map(|id| find_node_by_id_attr(&adapter.doc, adapter.doc.root(), id).expect(id))
            .collect();
        let mut render_tree = RenderTree::new(adapter);
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        let fraction = |index: usize| {
            let control = layout_tree
                .arena
                .values()
                .find_map(|el| match &el.context {
                    ElementContext::FormControl(fc) if el.dom_node_id == nodes[index] => Some(fc.control.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{} is a form control", ids[index]));
            match control {
                FormControl::Range { fraction, .. } | FormControl::Meter { fraction, .. } => fraction,
                other => panic!("{}: unexpected {other:?}", ids[index]),
            }
        };
        // min 0, max 100, value halfway.
        assert_eq!(fraction(0), 0.5, "NaN min");
        assert_eq!(fraction(1), 0.5, "1e999 max and inf value");
        assert_eq!(fraction(2), 0.25, "leading whitespace, + and a trailing unit");
        // max - min overflows a double; the fraction must not turn into inf / inf.
        assert_eq!(fraction(3), 1.0, "bounds near the largest double");
        // min 0, max 1.
        assert_eq!(fraction(4), 0.5, "NaN low");
        assert_eq!(fraction(5), 0.25, "NaN meter min");
    }

    /// `border-top: 3px dashed red` (a per-side shorthand) must set that side's width, style
    /// and color - from a stylesheet and from an inline `style=""` alike.
    #[test]
    fn border_side_shorthand_sets_width_style_color() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::{BorderStyle, Color};

        let html = r#"<html><head><style>
          #sheet { border-top: 3px dashed red }
          #multi { border-top: 3px dashed #c00; border-bottom: 6px double #06c; border-left: 4px dotted #080; border-right: 2px solid #000 }
        </style></head>
        <body><div id="sheet">a</div><div id="multi">m</div><div id="inline" style="border-left: 4px dotted green">b</div></body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();

        let sheet = adapter.computed_style(find_node_by_id_attr(&adapter.doc, root, "sheet").expect("#sheet"));
        assert!((sheet.border.top_width - 3.0).abs() < 0.01, "sheet width");
        assert_eq!(sheet.border.top_style, BorderStyle::Dashed);
        assert_eq!(sheet.border.top_color, Color::rgba(255, 0, 0, 255));
        // Untouched sides keep the initial (none -> 0 width).
        assert_eq!(sheet.border.left_width, 0.0, "sheet untouched side");

        let multi = adapter.computed_style(find_node_by_id_attr(&adapter.doc, root, "multi").expect("#multi"));
        assert_eq!(multi.border.top_style, BorderStyle::Dashed);
        assert_eq!(multi.border.right_style, BorderStyle::Solid);
        assert_eq!(multi.border.bottom_style, BorderStyle::Double);
        assert_eq!(multi.border.left_style, BorderStyle::Dotted);
        assert!((multi.border.bottom_width - 6.0).abs() < 0.01, "multi bottom width");

        let inline = adapter.computed_style(find_node_by_id_attr(&adapter.doc, root, "inline").expect("#inline"));
        assert!((inline.border.left_width - 4.0).abs() < 0.01, "inline width");
        assert_eq!(inline.border.left_style, BorderStyle::Dotted);
        assert_eq!(inline.border.left_color, Color::rgba(0, 128, 0, 255));
    }

    /// The CSS-wide keywords are cascade instructions, not values (css-cascade-4 §7), and every
    /// property takes all of them. They used to reach the value converters, which read a keyword
    /// they did not recognise as "nothing declared" - so `width: inherit` silently behaved like
    /// `width: initial`, and `revert` did nothing at all.
    #[test]
    fn the_css_wide_keywords_resolve_against_the_cascade() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::{Color, LengthPercentageAuto};

        let html = r#"<html><head><style>
          #parent { width: 300px; color: rgb(1, 2, 3) }
          #width-inherit { width: inherit }
          #width-unset { width: 50px; width: unset }
          #color-unset { color: rgb(9, 9, 9); color: unset }
          #deep-color { color: inherit }
          #reverted { margin-left: 40px; margin-left: revert }
        </style></head>
        <body><div id="parent">
          <div id="width-inherit">a</div>
          <div id="width-unset">b</div>
          <div id="color-unset">c</div>
          <div><div id="deep-color">d</div></div>
          <div id="reverted">e</div>
        </div></body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let node = |id: &str| find_node_by_id_attr(&adapter.doc, root, id).unwrap_or_else(|| panic!("#{id}"));

        // `inherit` names the parent's computed value, for a property that does not inherit too.
        let width = adapter.computed_style(node("width-inherit")).size.width;
        assert_eq!(
            width,
            LengthPercentageAuto::Px(300.0),
            "width: inherit should be the parent's 300px"
        );

        // `unset` is `initial` for a property that does not inherit, so the earlier 50px goes.
        let width = adapter.computed_style(node("width-unset")).size.width;
        assert_ne!(
            width,
            LengthPercentageAuto::Px(50.0),
            "width: unset should drop the earlier 50px"
        );

        // `unset` is `inherit` for a property that does inherit.
        let color = adapter.computed_style(node("color-unset")).inherited.color;
        assert_eq!(color, Color::rgba(1, 2, 3, 255), "color: unset");

        // Inheritance travels through an element that declares nothing itself.
        let color = adapter.computed_style(node("deep-color")).inherited.color;
        assert_eq!(color, Color::rgba(1, 2, 3, 255), "color: inherit");

        // `revert` drops its own origin's declarations, leaving the user-agent sheet's value.
        let margin = adapter.computed_style(node("reverted")).margin.left;
        assert_ne!(
            margin,
            LengthPercentageAuto::Px(40.0),
            "margin-left: revert should drop the author 40px"
        );
    }

    /// A shorthand resets the longhands it does not mention (css-cascade-5 §2.5). An earlier
    /// `border-color: red` must not survive a later `border: 1px solid`, an earlier
    /// `font-weight: bold` must not survive `font: 12px serif`, and a `border` without a width
    /// gets `medium`, which is 3px and not nothing.
    #[test]
    fn a_shorthand_resets_the_longhands_it_leaves_out() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::{Color, FontWeight};

        let html = r#"<html><head><style>
          #b { border-color: red; border: 1px solid }
          #f { font-weight: bold; font: 12px serif }
          #w { border: solid red }
        </style></head>
        <body><div id="b">b</div><div id="f">f</div><div id="w">w</div></body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();

        // `currentColor`, which resolves to the text colour: black, not red.
        let b = find_node_by_id_attr(&adapter.doc, root, "b").expect("#b");
        assert_eq!(
            adapter.computed_style(b).border.top_color,
            Color::BLACK,
            "border reset colour"
        );

        let f = find_node_by_id_attr(&adapter.doc, root, "f").expect("#f");
        assert_eq!(
            adapter.computed_style(f).inherited.font_weight,
            FontWeight::Normal,
            "font reset weight"
        );

        let w = find_node_by_id_attr(&adapter.doc, root, "w").expect("#w");
        assert!(
            (adapter.computed_style(w).border.top_width - 3.0).abs() < 0.01,
            "medium border width"
        );
    }

    /// `background` expands like any other shorthand now: the colour and the image come out
    /// as longhands, and a `background` without a colour resets an earlier `background-color`.
    #[test]
    fn background_shorthand_sets_and_resets_its_longhands() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::Color;

        let html = r#"<html><head><style>
          #c { background: #c22 }
          #r { background-color: red; background: url(x.png) }
        </style></head>
        <body><div id="c">c</div><div id="r">r</div></body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();

        let c = find_node_by_id_attr(&adapter.doc, root, "c").expect("#c");
        assert_eq!(
            adapter.computed_style(c).background.color,
            Color::rgba(204, 34, 34, 255),
            "background colour"
        );

        let r = adapter.computed_style(find_node_by_id_attr(&adapter.doc, root, "r").expect("#r"));
        assert_eq!(
            r.background.color.a, 0,
            "a background without a colour resets background-color to transparent"
        );
        assert!(r.background.first_url().is_some(), "background image via the longhand");
    }

    /// A sibling combinator walks elements only: `* ~ .target` is not satisfied by the
    /// whitespace text node before `.target`, and `* .target` not by the document node.
    #[test]
    fn combinators_skip_non_element_nodes() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::LengthPercentageAuto;

        let html = "<html><head><style>* ~ .target { width: 200px; display: block }</style></head>\
                    <body><div>\n  <p class=\"target\">x</p></div></body></html>";
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let target = find_node_by_id_attr(&adapter.doc, root, "target")
            .or_else(|| {
                fn by_class(
                    doc: &DocumentImpl<Config>,
                    node: gosub_shared::node::NodeId,
                ) -> Option<gosub_shared::node::NodeId> {
                    if doc.attributes(node).and_then(|a| a.get("class")) == Some("target") {
                        return Some(node);
                    }
                    doc.children(node).iter().find_map(|&c| by_class(doc, c))
                }
                by_class(&adapter.doc, root)
            })
            .expect("p.target");
        let width = adapter.computed_style(target).size.width;
        assert_ne!(
            width,
            LengthPercentageAuto::Px(200.0),
            "no element precedes .target, so `* ~ .target` must not match"
        );
    }

    /// `:first-child` and `:last-child` count element siblings only: the whitespace around a
    /// pretty-printed list, and running text before an inline element, do not take the place.
    #[test]
    fn first_and_last_child_skip_non_element_siblings() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::LengthPercentageAuto;

        let html = "<html><head><style>\
                      li:first-child, b:first-child { width: 100px }\
                      li:last-child, b:last-child { width: 300px }\
                    </style></head><body>\
                    <ul>\n  <li id=\"a\">a</li>\n  <li id=\"m\">m</li>\n  <li id=\"z\">z</li>\n</ul>\
                    <p>some text <b id=\"b\">bold</b> after</p></body></html>";
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let width = |id: &str| {
            let node = find_node_by_id_attr(&adapter.doc, root, id).expect(id);
            adapter.computed_style(node).size.width
        };

        assert_eq!(width("a"), LengthPercentageAuto::Px(100.0), "first li after whitespace");
        assert_eq!(width("m"), LengthPercentageAuto::Auto, "middle li is neither");
        assert_eq!(width("z"), LengthPercentageAuto::Px(300.0), "last li before whitespace");
        // The only element child is both first and last; the later rule wins.
        assert_eq!(
            width("b"),
            LengthPercentageAuto::Px(300.0),
            "text siblings do not count"
        );
    }

    /// The `:nth-*()` family counts element siblings - the whitespace of a pretty-printed list
    /// does not shift the count - by type for `-of-type`, and only the `of S` matches for `of S`.
    #[test]
    fn nth_pseudo_classes_count_element_siblings() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::LengthPercentageAuto;

        let html = r#"<html><head><style>
          li:nth-child(odd) { width: 100px }
          li:nth-last-child(1) { height: 30px }
          p:nth-of-type(2) { width: 200px }
          li:nth-child(2 of .x) { min-height: 40px }
        </style></head><body>
          <ul>
            <li id="l1">1</li>
            <li id="l2" class="x">2</li>
            <li id="l3">3</li>
            <li id="l4" class="x">4</li>
          </ul>
          <div>
            <span>s</span>
            <p id="p1">a</p>
            <span>s</span>
            <p id="p2">b</p>
          </div>
        </body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let size = |id: &str| {
            let node = find_node_by_id_attr(&adapter.doc, root, id).expect(id);
            adapter.computed_style(node).size.clone()
        };
        let px = LengthPercentageAuto::Px;

        assert_eq!(size("l1").width, px(100.0), "first li is odd");
        assert_ne!(size("l2").width, px(100.0), "second li is even");
        assert_eq!(size("l3").width, px(100.0), "third li is odd");
        assert_eq!(size("l4").height, px(30.0), "last li, counted from the end");
        assert_ne!(size("l3").height, px(30.0), "not the last li");
        assert_eq!(size("p2").width, px(200.0), "second p, spans not counted");
        assert_ne!(size("p1").width, px(200.0), "first p");
        assert_eq!(size("l4").min_height, px(40.0), "second of the .x items");
        assert_ne!(size("l2").min_height, px(40.0), "first of the .x items");
    }

    /// `-of-type` counts siblings of the same local name and namespace, so an SVG `<a>` ahead of
    /// an HTML `<a>` does not make the HTML one the second of its type.
    #[test]
    fn nth_of_type_compares_namespaces() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_html5::node::SVG_NAMESPACE;
        use gosub_interface::style::LengthPercentageAuto;
        use gosub_shared::byte_stream::Location;

        let html = r#"<html><head><style>
          a:nth-of-type(1) { width: 100px }
        </style></head><body><div id="d"><a id="html-a">x</a></div></body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let root = doc.root();
        let div = find_node_by_id_attr(&doc, root, "d").expect("d");
        let svg_a = doc.create_element("a", Some(SVG_NAMESPACE), Default::default(), Location::default());
        doc.attach(svg_a, div, Some(0)).unwrap();

        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let node = find_node_by_id_attr(&adapter.doc, root, "html-a").expect("html-a");
        assert_eq!(
            adapter.computed_style(node).size.width,
            LengthPercentageAuto::Px(100.0),
            "the first HTML a, after an SVG a"
        );
    }

    /// CSS reads a surrogate as U+FFFD, so `.\FFFD` is the class U+FFFD and not a class a
    /// script set to a lone surrogate: classes compare by code units. No-quirks page: the
    /// quirks-mode class fallback still compares the text.
    #[test]
    fn a_class_rule_does_not_match_a_lone_surrogate_class() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::LengthPercentageAuto;
        use gosub_shared::dom_string::DomString;

        let html = "<!DOCTYPE html><html><head><style>
          div { width: 200px }
          .\\FFFD { width: 100px }
        </style></head><body><div id=\"lone\">a</div><div id=\"text\" class=\"\u{fffd}\">b</div></body></html>";
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let root = doc.root();
        let lone = find_node_by_id_attr(&doc, root, "lone").expect("lone");
        doc.set_attribute(lone, "class", DomString::from_utf16(&[0xD800]));
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let width = |id: &str| {
            let node = find_node_by_id_attr(&adapter.doc, root, id).expect(id);
            adapter.computed_style(node).size.width
        };
        assert_eq!(width("text"), LengthPercentageAuto::Px(100.0));
        assert_eq!(width("lone"), LengthPercentageAuto::Px(200.0));
    }

    /// `[a\FFFD]` names the attribute `a` U+FFFD, not one a script named with a lone
    /// surrogate: attribute names compare by code units.
    #[test]
    fn an_attribute_rule_does_not_match_a_lone_surrogate_name() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::LengthPercentageAuto;
        use gosub_shared::dom_string::DomString;

        let html = "<html><head><style>
          div { width: 200px }
          [a\\FFFD] { width: 100px }
        </style></head><body><div id=\"lone\">a</div><div id=\"text\" a\u{fffd}>b</div></body></html>";
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let root = doc.root();
        let lone = find_node_by_id_attr(&doc, root, "lone").expect("lone");
        doc.set_attribute(lone, &DomString::from_utf16(&[0x61, 0xD800]), "");
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let width = |id: &str| {
            let node = find_node_by_id_attr(&adapter.doc, root, id).expect(id);
            adapter.computed_style(node).size.width
        };
        assert_eq!(width("text"), LengthPercentageAuto::Px(100.0));
        assert_eq!(width("lone"), LengthPercentageAuto::Px(200.0));
    }

    /// An invalid argument of `:is()` drops out of its specificity: `li:is(.x, #fake:nope)` is
    /// (0,1,1), so the earlier `#list li` (1,0,1) wins.
    #[test]
    fn is_ignores_invalid_arguments_in_the_cascade() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::LengthPercentageAuto;

        let html = r#"<html><head><style>
          #list li { width: 200px }
          li:is(.x, #fake:nope) { width: 100px }
        </style></head><body><ul id="list"><li id="item" class="x">1</li></ul></body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let node = find_node_by_id_attr(&adapter.doc, root, "item").expect("item");
        assert_eq!(adapter.computed_style(node).size.width, LengthPercentageAuto::Px(200.0));
    }

    /// `:is()` and `:where()` match when any argument does, complex arguments included, and
    /// differ only in specificity: `:where(#list) li` loses to a later plain `li`, while
    /// `:is(#list) li` keeps its id and wins.
    #[test]
    fn is_and_where_match_and_differ_in_specificity() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::LengthPercentageAuto;

        let html = r#"<html><head><style>
          :where(#list) li { width: 100px }
          :is(#list) li { height: 50px }
          li { width: 200px; height: 10px }
          :is(nav a, .nope) { min-width: 30px }
          :where(.nope, footer) a { min-width: 40px }
        </style></head><body>
          <ul id="list"><li id="item">x</li></ul>
          <nav><a id="in-nav" href="/">n</a></nav>
          <a id="outside" href="/">o</a>
        </body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let style = |id: &str| {
            let node = find_node_by_id_attr(&adapter.doc, root, id).expect(id);
            adapter.computed_style(node)
        };

        let item = style("item");
        assert_eq!(
            item.size.width,
            LengthPercentageAuto::Px(200.0),
            ":where() adds no specificity"
        );
        assert_eq!(
            item.size.height,
            LengthPercentageAuto::Px(50.0),
            ":is() keeps its argument's id"
        );
        assert_eq!(
            style("in-nav").size.min_width,
            LengthPercentageAuto::Px(30.0),
            "a complex argument walks up from the element"
        );
        let outside = style("outside").size.min_width;
        assert!(
            outside != LengthPercentageAuto::Px(30.0) && outside != LengthPercentageAuto::Px(40.0),
            "no argument matches, got {outside:?}"
        );
    }

    /// A nested rule applies to what its selector means inside its parent, and the cascade sees
    /// it where it was written: after the parent's first declarations, before its later ones.
    #[test]
    fn nested_rules_apply() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::LengthPercentageAuto;

        let html = r#"<html><head><style>
          .card {
            width: 100px;
            .title { width: 200px }
            > .title { height: 20px }
            &.wide { width: 300px }
            .dark & { min-width: 40px }
            @media all { height: 50px; .title { min-height: 60px } }
            & { min-height: 1px }
            min-height: 70px;
          }
          #none, .list { .item { width: 80px } }
          .item.item.item { width: 90px }
          #none::before, .plain { .x { width: 80px } }
          .x.x.x { width: 90px }
          @layer base { .layered { @layer { width: 20px } width: 10px } }
        </style></head><body>
          <div id="card" class="card"><p id="title" class="title">t</p><div><p id="deep" class="title">d</p></div></div>
          <div id="wide" class="card wide">w</div>
          <div class="dark"><div id="dark" class="card">k</div></div>
          <p id="outside" class="title">o</p>
          <div class="list"><p id="item" class="item">i</p></div>
          <div class="plain"><p id="x" class="x">x</p></div>
          <p id="layered" class="layered">l</p>
        </body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let size = |id: &str| {
            let node = find_node_by_id_attr(&adapter.doc, root, id).expect(id);
            adapter.computed_style(node).size.clone()
        };
        let px = LengthPercentageAuto::Px;

        let card = size("card");
        assert_eq!(card.width, px(100.0), "the parent's own declaration");
        assert_eq!(card.height, px(50.0), "a declaration directly in a nested @media");
        assert_eq!(
            card.min_height,
            px(70.0),
            "a declaration after a nested rule wins the tie"
        );
        assert_ne!(card.min_width, px(40.0), "not in .dark");

        let title = size("title");
        assert_eq!(title.width, px(200.0), "an implied descendant");
        assert_eq!(title.height, px(20.0), "a leading combinator");
        assert_eq!(title.min_height, px(60.0), "a rule in a nested @media");
        let deep = size("deep");
        assert_eq!(deep.width, px(200.0));
        assert_ne!(deep.height, px(20.0), "not a child of the card");

        assert_eq!(size("wide").width, px(300.0), "a compound with &");
        assert_eq!(size("dark").min_width, px(40.0), "& after an ancestor");
        assert_ne!(size("outside").width, px(200.0), "outside the parent");
        assert_eq!(size("item").width, px(80.0), "& is as specific as the parent's #none");
        assert_eq!(size("x").width, px(90.0), "but not as a pseudo-element's");
        assert_eq!(size("layered").width, px(10.0), "a nested anonymous layer comes first");
    }

    /// `:has()` looks forward from the element: into its subtree (descendant or child) or along
    /// its later siblings (next or any), and a relative selector may chain further compounds.
    #[test]
    fn has_matches_relative_to_the_element() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::LengthPercentageAuto;

        let html = r#"<html><head><style>
          div:has(> img) { width: 100px }
          div:has(+ p) { height: 30px }
          div:has(~ span.z) { min-height: 40px }
          section:has(.a .b) { width: 200px }
        </style></head><body>
          <div id="child"><img src=""></div>
          <div id="deep"><span><img src=""></span></div>
          <div id="next"></div>
          <p>p</p>
          <span class="z">z</span>
          <section id="chain"><div class="a"><i class="b">b</i></div></section>
          <section id="no-chain"><i class="b">b</i></section>
        </body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let size = |id: &str| {
            let node = find_node_by_id_attr(&adapter.doc, root, id).expect(id);
            adapter.computed_style(node).size.clone()
        };
        let px = LengthPercentageAuto::Px;

        assert_eq!(size("child").width, px(100.0), "an img child");
        assert_ne!(size("deep").width, px(100.0), "an img grandchild is not a child");
        assert_eq!(size("next").height, px(30.0), "a p right after");
        assert_ne!(size("child").height, px(30.0), "a p two siblings on is not next");
        assert_eq!(size("child").min_height, px(40.0), "a later span.z sibling");
        assert_eq!(size("chain").width, px(200.0), "an .a with a .b inside");
        assert_ne!(size("no-chain").width, px(200.0), "a .b without the .a");
    }

    /// `visibility: hidden` paints nothing of the box or what inherits it, keeps the box's place
    /// in layout, and lets a descendant that says `visible` paint. `force-hidden` lets nothing
    /// inside it paint.
    #[test]
    fn hidden_boxes_keep_their_place_and_paint_nothing() {
        use crate::common::browser_state::{BrowserState, WireframeState};
        use crate::common::geo::{Dimension, Rect};
        use crate::layering::layer::LayerList;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;
        use crate::painter::commands::brush::Brush;
        use crate::painter::commands::PaintCommand;
        use crate::painter::Painter;
        use gosub_interface::style::Visibility;

        let html = r#"<html><body>
          <p>shown</p>
          <div id="hidden" style="visibility: hidden; background: red; height: 50px">gone
            <span style="visibility: visible">back</span>
          </div>
          <div style="visibility: force-hidden">forced
            <span id="forced-child" style="visibility: visible">still forced</span>
          </div>
          <p id="after">after</p>
        </body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = Arc::new(GosubDocumentAdapter::<Config>::new(Arc::new(doc)));
        let hidden_node = find_node_by_id_attr(&adapter.doc, adapter.doc.root(), "hidden").expect("hidden");
        let forced_child = find_node_by_id_attr(&adapter.doc, adapter.doc.root(), "forced-child").expect("child");
        let mut render_tree = RenderTree::new(adapter);
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        // By id: the arena is a map, and the force-hidden div is a div too.
        let hidden_div = layout_tree
            .arena
            .values()
            .find(|el| el.dom_node_id == hidden_node)
            .expect("the hidden div is laid out");
        let div_box = hidden_div.box_model.border_box;
        let div_node = hidden_div.dom_node_id;
        assert!(div_box.height >= 50.0, "it keeps its height");
        let ids: Vec<_> = layout_tree.arena.values().map(|el| el.id).collect();

        // The computed value is as specified: the child of a force-hidden box that says
        // `visible` computes to `visible`, and only rendering leaves it out.
        let child_style = layout_tree.render_tree.doc.computed_style(forced_child);
        assert_eq!(child_style.inherited.visibility, Visibility::Visible);
        assert!(!child_style.is_visible(), "it still does not render");

        let layer_list = Arc::new(LayerList::new(Arc::new(layout_tree)));
        // Low in the box and at its far right: below the text, clear of the visible span.
        let hit = layer_list
            .find_element_at(
                div_box.x + div_box.width - 2.0,
                div_box.y + div_box.height - 2.0,
                0.0,
                0.0,
            )
            .and_then(|id| layer_list.layout_tree.get_node_by_id(id))
            .map(|el| el.dom_node_id);
        assert!(hit.is_some(), "the point falls through to the body");
        assert_ne!(hit, Some(div_node), "a hidden box is not a hit target");

        let painter = Painter::new(layer_list, None);
        let state = BrowserState {
            visible_layer_list: vec![true; 8],
            wireframed: WireframeState::None,
            debug_hover: false,
            current_hovered_element: None,
            show_tilegrid: false,
            debug_table_cells: false,
            viewport: Rect::new(0.0, 0.0, 800.0, 600.0),
            tile_list: None,
            dpi_scale_factor: 1.0,
        };
        let commands: Vec<_> = ids
            .into_iter()
            .flat_map(|id| painter.paint_element(id, &state))
            .collect();
        let texts: Vec<&str> = commands
            .iter()
            .filter_map(|command| match command {
                PaintCommand::Text(text) => Some(text.text.trim()),
                _ => None,
            })
            .collect();
        assert!(texts.contains(&"shown") && texts.contains(&"after"), "{texts:?}");
        assert!(
            texts.contains(&"back"),
            "a visible child of a hidden box paints: {texts:?}"
        );
        assert!(
            !texts.contains(&"gone"),
            "text in a hidden box does not paint: {texts:?}"
        );
        assert!(
            !texts.contains(&"forced") && !texts.contains(&"still forced"),
            "nothing inside a force-hidden box paints, whatever it declares: {texts:?}"
        );
        let red = commands.iter().any(|command| {
            matches!(command, PaintCommand::Rectangle(rect) if matches!(
                rect.background(),
                Some(Brush::Solid(color)) if (color.r(), color.g(), color.b(), color.a()) == (1.0, 0.0, 0.0, 1.0)
            ))
        });
        assert!(!red, "a hidden box paints no background");
    }

    /// `box-shadow` paints as two shadow-only rectangles around the box's own: the outer shadows
    /// before it, the inset ones after its background. A shadow that reaches into the next tile
    /// down puts the box on that tile too, or the tile would cut the shadow off.
    #[test]
    fn box_shadows_paint_around_the_box_and_reach_their_tiles() {
        use crate::common::browser_state::{BrowserState, WireframeState};
        use crate::common::geo::{Dimension, Rect};
        use crate::layering::layer::LayerList;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;
        use crate::painter::commands::brush::Brush;
        use crate::painter::commands::PaintCommand;
        use crate::painter::Painter;
        use crate::tiler::TileList;

        let html = r#"<html><body style="margin: 0">
          <div id="card" style="width: 200px; height: 200px; background: white; border: 4px solid black;
            border-radius: 10px; box-shadow: inset 0 0 0 2px red, 0 40px 20px rgb(0 0 0 / 0.5)"></div>
          <input id="field" value="typed" style="box-shadow: inset 0 1px 2px black">
          <div style="height: 400px"></div>
        </body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = Arc::new(GosubDocumentAdapter::<Config>::new(Arc::new(doc)));
        let card_node = find_node_by_id_attr(&adapter.doc, adapter.doc.root(), "card").expect("card");
        let field_node = find_node_by_id_attr(&adapter.doc, adapter.doc.root(), "field").expect("field");
        let mut render_tree = RenderTree::new(adapter);
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);
        let card = layout_tree
            .arena
            .values()
            .find(|el| el.dom_node_id == card_node)
            .map(|el| el.id)
            .expect("the card is laid out");
        let field = layout_tree
            .arena
            .values()
            .find(|el| el.dom_node_id == field_node)
            .map(|el| el.id)
            .expect("the field is laid out");

        let layer_list = Arc::new(LayerList::new(Arc::new(layout_tree)));
        let painter = Painter::new(Arc::clone(&layer_list), None);
        let state = BrowserState {
            visible_layer_list: vec![true; 8],
            wireframed: WireframeState::None,
            debug_hover: false,
            current_hovered_element: None,
            show_tilegrid: false,
            debug_table_cells: false,
            viewport: Rect::new(0.0, 0.0, 800.0, 600.0),
            tile_list: None,
            dpi_scale_factor: 1.0,
        };
        let rectangles: Vec<_> = painter
            .paint_element(card, &state)
            .into_iter()
            .filter_map(|command| match command {
                PaintCommand::Rectangle(rect) => Some(rect),
                _ => None,
            })
            .collect();
        let [outer, own, inset] = rectangles.as_slice() else {
            panic!("an outer shadow, the box and an inset shadow: {rectangles:#?}");
        };

        let [shadow] = outer.shadows() else {
            panic!("one outer shadow: {:#?}", outer.shadows());
        };
        assert!(!shadow.inset && outer.background().is_none());
        assert_eq!((shadow.shape.rect.y, shadow.sigma), (40.0, 10.0));
        assert_eq!(shadow.shape.radii[0].x, 10.0, "the shadow keeps the box's corners");
        assert!(matches!(own.background(), Some(Brush::Solid(_))) && own.shadows().is_empty());

        let [shadow] = inset.shadows() else {
            panic!("one inset shadow: {:#?}", inset.shadows());
        };
        assert!(shadow.inset);
        let padding = shadow.clip.rect;
        assert_eq!(
            (padding.x, padding.y, padding.width, padding.height),
            (4.0, 4.0, 200.0, 200.0)
        );
        assert_eq!(
            shadow.clip.radii[0].x, 6.0,
            "the padding box's corners are inside the border"
        );
        assert_eq!(shadow.shape.rect.width, 196.0, "the spread shrinks the hole");

        // A control paints its chrome first, then the inset shadow, then its value over both.
        let commands = painter.paint_element(field, &state);
        let shadowed = |command: &PaintCommand| matches!(command, PaintCommand::Rectangle(rect) if rect.shadows().iter().any(|shadow| shadow.inset));
        let shadow_at = commands.iter().position(shadowed).expect("the field's inset shadow");
        let text_at = commands
            .iter()
            .position(|command| matches!(command, PaintCommand::Text(_)))
            .expect("the field's value");
        assert_eq!(shadow_at, 1, "right after the chrome: {commands:#?}");
        assert!(shadow_at < text_at, "under the value: {commands:#?}");

        // The box ends at 208px, inside the first 256px tile row; its shadow reaches 278px.
        let mut tile_list = TileList::from_arc(layer_list, Dimension::new(256.0, 256.0));
        tile_list.generate();
        let rows: std::collections::BTreeSet<_> = tile_list
            .get_tiles_for_element(card)
            .into_iter()
            .filter_map(|id| tile_list.get_tile(id).map(|tile| tile.rect.y as i64))
            .collect();
        assert_eq!(rows.into_iter().collect::<Vec<_>>(), vec![0, 256]);
    }

    /// A box in a layer of its own (positioned) gets the tiles its shadow reaches too: the layer
    /// is tiled over what its elements paint, not only over their boxes.
    #[test]
    fn a_positioned_boxs_shadow_reaches_its_tiles() {
        use crate::common::geo::Dimension;
        use crate::layering::layer::LayerList;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;
        use crate::tiler::TileList;

        let html = r#"<html><body style="margin: 0">
          <div id="card" style="position: absolute; top: 100px; width: 100px; height: 100px; box-shadow: 0 80px red"></div>
          <div style="height: 800px"></div>
        </body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = Arc::new(GosubDocumentAdapter::<Config>::new(Arc::new(doc)));
        let card_node = find_node_by_id_attr(&adapter.doc, adapter.doc.root(), "card").expect("card");
        let mut render_tree = RenderTree::new(adapter);
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);
        let card = layout_tree
            .arena
            .values()
            .find(|el| el.dom_node_id == card_node)
            .map(|el| el.id)
            .expect("the card is laid out");

        // The box ends at 200px, in the first 256px row; its shadow reaches 280px.
        let mut tile_list = TileList::from_arc(
            Arc::new(LayerList::new(Arc::new(layout_tree))),
            Dimension::new(256.0, 256.0),
        );
        tile_list.generate();
        let rows: std::collections::BTreeSet<_> = tile_list
            .get_tiles_for_element(card)
            .into_iter()
            .filter_map(|id| tile_list.get_tile(id).map(|tile| tile.rect.y as i64))
            .collect();
        assert_eq!(rows.into_iter().collect::<Vec<_>>(), vec![0, 256]);
    }

    /// The tile rows `#card` on `html` is assigned to, at each of `scales`.
    fn card_rows(html: &str, scales: &[f64]) -> Vec<Vec<i64>> {
        card_tiles(html, scales)
            .into_iter()
            .map(|tiles| {
                let rows: std::collections::BTreeSet<_> = tiles.into_iter().map(|(_, y)| y).collect();
                rows.into_iter().collect()
            })
            .collect()
    }

    /// The tile columns `#card` on `html` is assigned to, at each of `scales`.
    fn card_columns(html: &str, scales: &[f64]) -> Vec<Vec<i64>> {
        card_tiles(html, scales)
            .into_iter()
            .map(|tiles| {
                let columns: std::collections::BTreeSet<_> = tiles.into_iter().map(|(x, _)| x).collect();
                columns.into_iter().collect()
            })
            .collect()
    }

    /// The tiles (page x, page y) `#card` on `html` is assigned to, at each of `scales`.
    fn card_tiles(html: &str, scales: &[f64]) -> Vec<Vec<(i64, i64)>> {
        use crate::common::geo::Dimension;
        use crate::layering::layer::LayerList;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;
        use crate::tiler::TileList;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = Arc::new(GosubDocumentAdapter::<Config>::new(Arc::new(doc)));
        let card_node = find_node_by_id_attr(&adapter.doc, adapter.doc.root(), "card").expect("card");
        let mut render_tree = RenderTree::new(adapter);
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);
        let card = layout_tree
            .arena
            .values()
            .find(|el| el.dom_node_id == card_node)
            .map(|el| el.id)
            .expect("the card is laid out");

        let layer_list = Arc::new(LayerList::new(Arc::new(layout_tree)));
        scales
            .iter()
            .map(|&scale| {
                let mut tile_list =
                    TileList::from_arc(Arc::clone(&layer_list), Dimension::new(256.0, 256.0)).with_scale(scale);
                tile_list.generate();
                tile_list
                    .get_tiles_for_element(card)
                    .into_iter()
                    .filter_map(|id| {
                        tile_list
                            .get_tile(id)
                            .map(|tile| (tile.rect.x as i64, tile.rect.y as i64))
                    })
                    .collect()
            })
            .collect()
    }

    /// A box ending a fraction of a pixel short of a tile row belongs to that row too: at a
    /// scale that is not a whole number the row's first device px starts above its CSS edge
    /// (at 1.1 the row at 512 starts at device px 563, CSS 511.82), and the box's ink there is
    /// that row's to draw.
    #[test]
    fn a_box_just_short_of_a_tile_edge_is_tiled_on_both_sides() {
        let html = r#"<html><body style="margin: 0">
          <div style="height: 300px"></div>
          <div id="card" style="height: 211.9px; background: red"></div>
          <div style="height: 800px"></div>
        </body></html>"#;
        // 300..511.9: at 1.1 the row at 256, and the one at 512 whose first device px it
        // reaches; at 1 and 2, where the edge is exact, the row at 256 only.
        assert_eq!(
            card_rows(html, &[1.1, 1.0, 2.0]),
            vec![vec![256, 512], vec![256], vec![256]]
        );
    }

    /// The same for a box its transform puts there: 2119 px tall at `scale(0.1)` from its top
    /// ends at 511.9 on the page too. The half device pixel it reaches is half a pixel on the
    /// page, not a tenth of that.
    #[test]
    fn a_transformed_box_just_short_of_a_tile_edge_is_tiled_on_both_sides() {
        let html = r#"<html><body style="margin: 0">
          <div style="height: 300px"></div>
          <div id="card" style="height: 2119px; background: red; transform: scale(0.1); transform-origin: 0 0"></div>
          <div style="height: 800px"></div>
        </body></html>"#;
        assert_eq!(card_rows(html, &[1.1, 1.0]), vec![vec![256, 512], vec![256]]);
    }

    /// The painter snaps a box to device px in its own coordinates, before its transform, so an
    /// enlarging transform takes that rounding along. At 1.1 a box 25.95 px wide is painted
    /// 26.36 wide (29 device px), and `translateX(-4px) scale(10)` puts its right edge at 259.6
    /// on the page, though its layout box ends at 255.5: it paints into the tile at 256. The same
    /// at 1, where a box 25.65 wide is painted 26 wide and, from -3, ends at 257.
    #[test]
    fn an_enlarged_box_is_tiled_where_its_snapped_edge_lands() {
        let page = |width: f64, shift: f64| {
            format!(
                r#"<html><body style="margin: 0">
                  <div id="card" style="width: {width}px; height: 10px; background: red;
                       transform: translateX({shift}px) scale(10); transform-origin: 0 0"></div>
                </body></html>"#
            )
        };
        assert_eq!(card_columns(&page(25.95, -4.0), &[1.1]), vec![vec![0, 256]]);
        assert_eq!(card_columns(&page(25.65, -3.0), &[1.0]), vec![vec![0, 256]]);
    }

    /// `:lang()` reads the nearest `lang` attribute up the tree, so a language declared on
    /// `<html>` reaches every element and a nested one overrides it.
    #[test]
    fn lang_matches_the_inherited_content_language() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::LengthPercentageAuto;

        let html = r#"<html lang="en-GB"><head><style>
          p:lang(en) { width: 100px }
          :lang(ar, "fa") { width: 200px }
          p:lang(de) { height: 30px }
        </style></head><body>
          <p id="inherits">x</p>
          <div lang="ar"><p id="nested">y</p></div>
          <p id="german" lang="de-CH">z</p>
          <div lang=""><p id="unknown">u</p></div>
        </body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let size = |id: &str| {
            let node = find_node_by_id_attr(&adapter.doc, root, id).expect(id);
            adapter.computed_style(node).size.clone()
        };
        let px = LengthPercentageAuto::Px;

        assert_eq!(size("inherits").width, px(100.0), "lang on <html> reaches the p");
        assert_eq!(size("nested").width, px(200.0), "the nearest lang wins");
        assert_eq!(size("german").height, px(30.0), "de matches de-CH");
        assert_ne!(size("german").width, px(100.0), "and en no longer does");
        assert_ne!(size("unknown").width, px(100.0), "lang=\"\" is an unknown language");
    }

    /// With no `lang` up the tree the language is unknown: `:lang("")` matches it, `*` does not.
    #[test]
    fn lang_empty_range_matches_an_unknown_language() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::LengthPercentageAuto;

        let html = r#"<html><head><style>
          p:lang("") { width: 100px }
          p:lang("*") { height: 30px }
        </style></head><body><p id="untagged">x</p></body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let node = find_node_by_id_attr(&adapter.doc, root, "untagged").expect("untagged");
        let size = adapter.computed_style(node).size.clone();
        assert_eq!(size.width, LengthPercentageAuto::Px(100.0), "the empty range");
        assert_ne!(
            size.height,
            LengthPercentageAuto::Px(30.0),
            "the wildcard needs a language"
        );
    }

    /// `[att~=val]` looks for `val` among the attribute's words, and a `val` with whitespace in
    /// it matches nothing (selectors-4 §6.1). An empty `^=`, `$=` or `*=` matches nothing (§6.2).
    #[test]
    fn attribute_word_and_substring_selectors() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::LengthPercentageAuto;

        let html = r#"<html><head><style>
          p[data-rel~=nofollow] { width: 100px }
          p[data-rel~="a b"] { height: 30px }
          p[data-p^=""], p[data-s$=""], p[data-c*=""] { width: 200px }
          p[data-p^=ab], p[data-s$=yz], p[data-c*=mn] { height: 40px }
        </style></head><body>
          <p id="list" data-rel="noopener nofollow">x</p>
          <p id="single" data-rel="nofollow">x</p>
          <p id="longer" data-rel="nofollowing">x</p>
          <p id="word" data-rel="a">x</p>
          <p id="phrase" data-rel="a b">x</p>
          <p id="prefix" data-p="abc">x</p>
          <p id="suffix" data-s="xyz">x</p>
          <p id="substring" data-c="lmno">x</p>
        </body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let size = |id: &str| {
            let node = find_node_by_id_attr(&adapter.doc, root, id).expect(id);
            adapter.computed_style(node).size.clone()
        };
        let px = LengthPercentageAuto::Px;

        assert_eq!(size("list").width, px(100.0), "nofollow is one of the words");
        assert_eq!(size("single").width, px(100.0), "and the only word");
        assert_ne!(size("longer").width, px(100.0), "a word must match whole");
        assert_ne!(size("word").height, px(30.0), "a value with a space is never one word");
        assert_ne!(size("phrase").height, px(30.0), "not even against the same text");
        for id in ["prefix", "suffix", "substring"] {
            assert_ne!(size(id).width, px(200.0), "an empty value matches nothing: {id}");
            assert_eq!(size(id).height, px(40.0), "a non-empty one still matches: {id}");
        }
    }

    /// CSS 2 §10.3.7 regression: an absolutely-positioned auto-width box must shrink to fit
    /// but never exceed its containing block - an abs div wrapping a wide table once sized
    /// to the table's raw max-content (812px in an 800px viewport).
    #[test]
    fn absolute_auto_width_capped_at_containing_block() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout as _;

        let html = r#"<html><body style="font-family: monospace; font-size: 16px">
          <div style="position: relative; font-size: 2em;">
            <div style="position: relative; padding: 1px;">flow</div>
            <div id="overlay" style="position: absolute; top: 0; padding: 1px;">
              <table cellpadding="0" cellspacing="0" style="margin: 0; padding: 0; border: none">
                <tr><td>Row 1, Col 1</td><td>Row 1, Col 2</td><td>Row 1, Col 3</td></tr>
                <tr><td>Row 333, Col 1</td><td>Row 333, Col 2</td><td>Row 333, Col 3</td></tr>
              </table>
            </div>
          </div></body></html>"#;
        let rt = parse_to_rendertree(html);
        let doc = rt.doc.clone();
        let mut l = TaffyLayouter::new();
        let tree = l.layout(
            rt,
            Some(Dimension {
                width: 800.0,
                height: 600.0,
            }),
            1.0,
        );

        let overlay = tree
            .arena
            .values()
            .find(|el| {
                doc.get_node_by_id(el.dom_node_id).is_some_and(|n| match n.node_type {
                    crate::common::document::node::NodeType::Element(ref d) => {
                        d.attributes.get("id").is_some_and(|v| v == "overlay")
                    }
                    _ => false,
                })
            })
            .expect("overlay div in layout tree");
        // Containing block: body content = 800 - 2x8 margin = 784.
        assert!(
            (overlay.box_model.border_box.width - 784.0).abs() < 0.5,
            "abs overlay must cap at the containing block width, got {}",
            overlay.box_model.border_box.width
        );
    }

    /// CSS 2.1 §17.2.1: consecutive table-internal boxes without a table ancestor get an
    /// anonymous table wrapper, so bare `display: table-cell` spans lay out side by side
    /// (WPT table-anonymous-objects-061 and friends).
    #[test]
    fn parentless_table_cells_get_anonymous_table() {
        use crate::common::document::node::NodeType;
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout as _;

        let html = r#"<html><body>
          <div>
            <span style="display: table-cell">alpha</span>
            <span style="display: table-cell">beta</span>
          </div></body></html>"#;
        let rt = parse_to_rendertree(html);
        let doc = rt.doc.clone();
        let mut l = TaffyLayouter::new();
        let tree = l.layout(
            rt,
            Some(Dimension {
                width: 800.0,
                height: 600.0,
            }),
            1.0,
        );

        let cell_boxes: Vec<_> = tree
            .arena
            .values()
            .filter(|el| {
                doc.get_node_by_id(el.dom_node_id)
                    .is_some_and(|n| matches!(n.node_type, NodeType::Element(ref d) if d.tag_name == "span"))
            })
            .map(|el| el.box_model.border_box)
            .collect();
        assert_eq!(cell_boxes.len(), 2, "both cells reach the layout tree");
        let (a, b) = (&cell_boxes[0], &cell_boxes[1]);
        assert!((a.y - b.y).abs() < 0.5, "cells share a table row: y {} vs {}", a.y, b.y);
        assert!(
            (a.x - b.x).abs() > 10.0,
            "cells occupy adjacent columns: x {} vs {}",
            a.x,
            b.x
        );
    }

    /// A root element table shrinks to fit in the initial containing block, not in the width
    /// the first pass gave it (WPT css-tables html-display-table).
    #[test]
    fn root_table_fits_in_the_viewport() {
        let (layers, [html]) = crate::tests::overflow_clip::lay_out(
            r#"<html id="root" style="display: table; border: 10px solid; border-spacing: 0; margin: auto">
            <body style="margin: 0">
              <div style="width: 200px; height: 300px; display: inline-block"></div><div
                style="width: 80px; height: 300px; display: inline-block"></div>
            </body></html>"#,
            ["root"],
        );
        let root = layers
            .layout_tree
            .get_node_by_id(html)
            .expect("laid out")
            .box_model
            .border_box;
        // One line: 300px of blocks on the baseline, the strut's descent below them (CSS 2
        // §10.8.1), and the border. The descent is what an empty inline-block on its baseline
        // leaves of a line.
        let (layers, [line, mark]) = crate::tests::overflow_clip::lay_out(
            r#"<html><body style="margin: 0"><div id="line"><span id="mark" style="display: inline-block"></span></div></body></html>"#,
            ["line", "mark"],
        );
        let border_box = |id| {
            layers
                .layout_tree
                .get_node_by_id(id)
                .expect("laid out")
                .box_model
                .border_box
        };
        let descent = border_box(line).height - border_box(mark).y;
        assert!(descent > 0.0, "the strut has a descent, got {descent}");
        assert_eq!(root.width, 300.0);
        assert!(
            (root.height - (320.0 + descent)).abs() < 0.5,
            "both blocks on one line, {} tall, got {}",
            320.0 + descent,
            root.height
        );
    }

    /// `position: relative` moves a caption, a row (with its cells) and a cell (with its content)
    /// from where the table put them (css-position-3 §3.4, WPT css-tables caption-relative-positioning).
    #[test]
    fn relative_table_parts_move_by_their_insets() {
        let page = |caption: &str, row: &str, cell: &str| {
            format!(
                r#"<html><body><table style="border-spacing: 0">
                  <caption id="cap" style="height: 20px; {caption}"></caption>
                  <tr id="row" style="{row}">
                    <td id="a" style="width: 40px; height: 20px; padding: 0"></td>
                    <td id="b" style="width: 40px; height: 20px; padding: 0; {cell}"><div id="in"></div></td>
                  </tr>
                </table></body></html>"#
            )
        };
        let origins = |html: &str| {
            let (layers, ids) = crate::tests::overflow_clip::lay_out(html, ["cap", "row", "a", "b", "in"]);
            ids.map(|id| {
                let b = layers
                    .layout_tree
                    .get_node_by_id(id)
                    .expect("laid out")
                    .box_model
                    .border_box;
                (b.x, b.y)
            })
        };
        let still = origins(&page("", "", ""));
        let moved = origins(&page(
            "position: relative; left: -10px; top: 5px",
            "position: relative; bottom: 3px",
            "position: relative; right: -7px",
        ));
        let delta: Vec<_> = still.iter().zip(&moved).map(|(s, m)| (m.0 - s.0, m.1 - s.1)).collect();
        assert_eq!(
            delta,
            [(-10.0, 5.0), (0.0, -3.0), (0.0, -3.0), (7.0, -3.0), (7.0, -3.0)]
        );
    }

    /// A caption's percentage insets resolve against the table wrapper, as wide as the table's
    /// border box (CSS 2 §17.4); a cell's against the grid.
    #[test]
    fn caption_percentages_resolve_against_the_wrapper() {
        let page = |insets: &str| {
            format!(
                r#"<html><body style="margin: 0"><table style="border: 10px solid black; padding: 5px;
                  border-spacing: 0; width: 100px; box-sizing: border-box">
                  <caption id="cap" style="height: 10px; {insets}"></caption>
                  <tr><td id="a" style="height: 10px; padding: 0; {insets}"></td></tr>
                </table></body></html>"#
            )
        };
        let xs = |html: &str| {
            let (layers, ids) = crate::tests::overflow_clip::lay_out(html, ["cap", "a"]);
            ids.map(|id| {
                layers
                    .layout_tree
                    .get_node_by_id(id)
                    .expect("laid out")
                    .box_model
                    .border_box
                    .x
            })
        };
        let [cap, cell] = xs(&page(""));
        let [cap_moved, cell_moved] = xs(&page("position: relative; left: 50%"));
        assert_eq!(cap_moved - cap, 50.0, "50% of the 100px wrapper");
        assert_eq!(cell_moved - cell, 35.0, "50% of the 70px grid");
    }

    /// The table's own box excludes the caption's whole margin box, not just its border box:
    /// the margins sit in the wrapper, between the caption and the grid (CSS 2 §17.4).
    #[test]
    fn table_box_excludes_the_caption_margins() {
        for side in ["top", "bottom"] {
            let html = format!(
                r#"<html><body><table id="t" style="border-spacing: 0">
                  <caption id="cap" style="height: 20px; margin: 5px; caption-side: {side}"></caption>
                  <tr><td id="a" style="height: 10px; padding: 0"></td></tr>
                </table></body></html>"#
            );
            let (layers, ids) = crate::tests::overflow_clip::lay_out(&html, ["t", "cap", "a"]);
            let [table, cap, cell] = ids.map(|id| {
                layers
                    .layout_tree
                    .get_node_by_id(id)
                    .expect("laid out")
                    .box_model
                    .border_box
            });
            assert_eq!(
                (table.y, table.height),
                (cell.y, 10.0),
                "{side}: the table box is the grid"
            );
            let gap = if side == "top" {
                table.y - (cap.y + cap.height)
            } else {
                cap.y - (table.y + table.height)
            };
            assert_eq!(gap, 5.0, "{side}: one margin between caption and table");
        }
    }

    /// A `calc()` caption margin is laid out as though it were not declared, in sizing and in
    /// splitting the caption off the table box alike.
    #[test]
    fn calc_caption_margins_are_not_split_off() {
        let html = r#"<html><body><table id="t" style="border-spacing: 0; width: 100px">
              <caption style="height: 20px; margin-block: calc(5px + 5%)"></caption>
              <tr><td id="a" style="height: 10px; padding: 0"></td></tr>
            </table></body></html>"#;
        let (layers, ids) = crate::tests::overflow_clip::lay_out(html, ["t", "a"]);
        let [table, cell] = ids.map(|id| {
            layers
                .layout_tree
                .get_node_by_id(id)
                .expect("laid out")
                .box_model
                .border_box
        });
        assert_eq!((table.y, table.height), (cell.y, 10.0), "the table box is the grid");
    }

    /// Percentage insets on table parts: horizontally against the table's width; vertically they
    /// behave as `auto`, even with the table's height specified: the grid's and the wrapper's
    /// heights are not definite for the parts inside.
    #[test]
    fn relative_table_part_percentages() {
        let page = |insets: &str| {
            format!(
                r#"<html><body style="margin: 0"><table style="border-spacing: 0; height: 300px">
                  <caption id="cap" style="height: 20px; {insets}"></caption>
                  <tr id="row" style="{insets}"><td id="a" style="width: 40px; padding: 0"></td>
                    <td id="b" style="width: 40px; padding: 0; {insets}"></td></tr>
                </table></body></html>"#
            )
        };
        let origins = |html: &str| {
            let (layers, ids) = crate::tests::overflow_clip::lay_out(html, ["cap", "row", "b"]);
            ids.map(|id| {
                let b = layers
                    .layout_tree
                    .get_node_by_id(id)
                    .expect("laid out")
                    .box_model
                    .border_box;
                (b.x, b.y)
            })
        };
        let still = origins(&page(""));
        let moved = origins(&page("position: relative; left: 10%; top: 10%"));
        let delta: Vec<_> = still.iter().zip(&moved).map(|(s, m)| (m.0 - s.0, m.1 - s.1)).collect();
        // 10% of the 80px table. The cell rides along with its row.
        assert_eq!(delta, [(8.0, 0.0), (8.0, 0.0), (16.0, 0.0)]);
    }

    /// CSS 2.1 §17.2.1: the anonymous table around cells inside an inline is an inline-table,
    /// so it stays on the line: "a bc d", not three lines (WPT table-anonymous-objects-167).
    #[test]
    fn anonymous_table_inside_an_inline_stays_on_the_line() {
        use crate::common::document::node::NodeType;
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout as _;

        let html = r#"<html><body>
          <div><span>
            <span id="a">a</span>
            <span style="display: table-cell">b</span>
            <span style="display: table-cell">c</span>
            <span id="d">d</span>
          </span></div></body></html>"#;
        let rt = parse_to_rendertree(html);
        let doc = rt.doc.clone();
        let mut l = TaffyLayouter::new();
        let tree = l.layout(
            rt,
            Some(Dimension {
                width: 800.0,
                height: 600.0,
            }),
            1.0,
        );

        let by_id = |id: &str| {
            tree.arena
                .values()
                .find(|el| {
                    doc.get_node_by_id(el.dom_node_id).is_some_and(|n| match n.node_type {
                        NodeType::Element(ref d) => d.attributes.get("id").is_some_and(|v| v == id),
                        _ => false,
                    })
                })
                .map(|el| el.box_model.border_box)
                .unwrap_or_else(|| panic!("#{id} in layout tree"))
        };
        let (a, d) = (by_id("a"), by_id("d"));
        assert!((a.y - d.y).abs() < 0.5, "a and d share a line: y {} vs {}", a.y, d.y);
        assert!(d.x > a.x + 10.0, "the table sits between a and d: x {} vs {}", a.x, d.x);
    }

    /// A descendant combinator has to try *every* ancestor, not commit to the nearest one that
    /// matched the part beside it.
    ///
    /// `.a > .b .c` matches here: the OUTER `.b` is a child of `.a`, and `p.c` is its
    /// descendant. Walking from `.c`, the nearest `.b` ancestor is the inner one, whose parent
    /// is not `.a` - so a matcher that commits there answers "no match" and is wrong.
    #[test]
    fn a_descendant_combinator_tries_every_ancestor() {
        use crate::common::document::pipeline_doc::PipelineDocument;
        use gosub_interface::document::Document as _;

        fn width_of_c(html: &str) -> LengthPercentageAuto {
            let mut doc = html_compile::<Config>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
            let root = adapter.doc.root();
            let target = find_node_by_class_attr(&adapter.doc, root, "c").expect("p.c exists");
            adapter.computed_style(target).size.width
        }

        fn find_node_by_class_attr(
            doc: &DocumentImpl<Config>,
            node: gosub_shared::node::NodeId,
            target: &str,
        ) -> Option<gosub_shared::node::NodeId> {
            if let Some(attrs) = doc.attributes(node) {
                if attrs.get("class") == Some(target) {
                    return Some(node);
                }
            }
            for &child in doc.children(node) {
                if let Some(found) = find_node_by_class_attr(doc, child, target) {
                    return Some(found);
                }
            }
            None
        }

        const STYLE: &str = "<style>.a > .b .c { width: 200px; display: block }</style>";

        // The control: one `.b`, so there is nothing to climb past.
        let single = width_of_c(&format!(
            "<html><head>{STYLE}</head><body><div class=\"a\"><div class=\"b\"><p class=\"c\">x</p></div></div></body></html>"
        ));
        assert_eq!(single, LengthPercentageAuto::Px(200.0), "control case must match");

        // The regression: a second `.b` nested inside the first.
        let nested = width_of_c(&format!(
            "<html><head>{STYLE}</head><body><div class=\"a\"><div class=\"b\"><div class=\"b\"><p class=\"c\">x</p></div></div></div></body></html>"
        ));
        assert_eq!(
            nested,
            LengthPercentageAuto::Px(200.0),
            "the outer .b satisfies `.a > .b`, so the selector matches"
        );
    }

    #[test]
    fn minimal_document_has_root() {
        let rt = parse_to_rendertree("<html><body><p>Hello</p></body></html>");
        assert!(rt.root_id.is_some(), "render tree must have a root");
        assert!(rt.count_elements() > 0, "render tree must not be empty");
    }

    #[test]
    fn display_none_element_is_excluded() {
        let html = r#"
            <html>
            <head>
                <style>
                    #hidden { display: none; }
                </style>
            </head>
            <body>
                <p>Visible</p>
                <div id="hidden"><span>Should be gone</span></div>
            </body>
            </html>
        "#;

        let rt = parse_to_rendertree(html);
        assert!(rt.root_id.is_some());

        let doc_ref = rt.doc.clone();
        for render_id in rt.arena.keys() {
            if let Some(node) = doc_ref.get_node_by_id(gosub_shared::node::NodeId::from(*render_id)) {
                use crate::common::document::node::NodeType;
                if let NodeType::Element(data) = &node.node_type {
                    let id_attr = data.attributes.get("id");
                    assert_ne!(
                        id_attr.map(|s| s.as_str()),
                        Some("hidden"),
                        "display:none element should not appear in render tree"
                    );
                }
            }
        }
    }

    #[test]
    fn head_and_script_are_excluded() {
        // `noscript` is here because it is hidden by a user-agent `display: none` rule rather than
        // by the render tree's hardcoded list. With scripting enabled its contents are parsed as
        // raw text, so if the element survives, that text is drawn on the page verbatim.
        let html = r#"
            <html>
            <head><title>Test</title><style>body{color:red}</style></head>
            <body><p>Content</p><noscript><img src="//example.org/x.gif"></noscript></body>
            </html>
        "#;

        let rt = parse_to_rendertree(html);
        let doc_ref = rt.doc.clone();

        for render_id in rt.arena.keys() {
            if let Some(node) = doc_ref.get_node_by_id(gosub_shared::node::NodeId::from(*render_id)) {
                use crate::common::document::node::NodeType;
                if let NodeType::Element(data) = &node.node_type {
                    use cow_utils::CowUtils;
                    let tag = data.tag_name.cow_to_ascii_lowercase();
                    assert!(
                        !matches!(&*tag, "head" | "style" | "script" | "title" | "noscript"),
                        "invisible element <{tag}> must not appear in render tree"
                    );
                }
            }
        }
    }

    #[test]
    fn css_dimensions_are_extracted() {
        let html = r#"
            <html>
            <head>
                <style>
                    #box { width: 200px; height: 100px; display: block; }
                </style>
            </head>
            <body><div id="box">content</div></body>
            </html>
        "#;

        use crate::common::document::pipeline_doc::PipelineDocument;

        let mut doc = html_compile::<Config>(html);
        let ua = Css3System::load_default_useragent_stylesheet();
        doc.add_stylesheet(ua);

        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));

        let root = adapter.doc.root();
        let box_node_id = find_node_by_id_attr(&adapter.doc, root, "box");
        assert!(box_node_id.is_some(), "should find #box element");

        let id = box_node_id.unwrap();
        let style = adapter.computed_style(id);
        assert_eq!(
            style.size.width,
            LengthPercentageAuto::Px(200.0),
            "expected width:200px"
        );
        assert_eq!(
            style.size.height,
            LengthPercentageAuto::Px(100.0),
            "expected height:100px"
        );
    }

    #[test]
    fn letter_spacing_em_resolves_to_px_and_inherits() {
        let html = r#"
            <html>
            <head>
                <style>
                    .m { letter-spacing: 0.14em; font-size: 20px; display: block; }
                </style>
            </head>
            <body><div class="m">HELLO</div></body>
            </html>
        "#;

        use crate::common::document::node::NodeType;
        use crate::common::document::pipeline_doc::PipelineDocument;

        let mut doc = html_compile::<Config>(html);
        let ua = Css3System::load_default_useragent_stylesheet();
        doc.add_stylesheet(ua);
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));

        let root = adapter.doc.root();
        let m = find_node_by_class_dfs(&adapter.doc, root, "m").expect("find .m");

        let spacing_px = |id| match adapter.computed_style(id).inherited.letter_spacing {
            LetterSpacing::Length(LengthPercentage::Px(px)) => px,
            other => panic!("expected a px letter-spacing, got {other:?}"),
        };

        // On the element itself: 0.14em * 20px = 2.8px.
        assert!((spacing_px(m) - 2.8).abs() < 0.1, "expected letter-spacing 2.8px on .m");

        // Inherited by the child text node ("HELLO").
        let text_child = adapter
            .children(m)
            .into_iter()
            .find(|c| matches!(adapter.get_node_by_id(*c).map(|n| n.node_type), Some(NodeType::Text(_))))
            .expect("find text child");
        assert!(
            (spacing_px(text_child) - 2.8).abs() < 0.1,
            "expected inherited letter-spacing 2.8px on text node"
        );
    }

    #[test]
    fn tab_size_is_a_number_of_spaces_or_a_length() {
        let html = r#"
            <html>
            <head>
                <style>
                    .n { tab-size: 4; }
                    .l { tab-size: 2em; font-size: 10px; }
                </style>
            </head>
            <body><pre class="d">a</pre><pre class="n">b</pre><pre class="l">c</pre></body>
            </html>
        "#;

        use crate::common::document::pipeline_doc::PipelineDocument;
        use gosub_interface::style::TabSize;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let tab_size = |class| {
            let node = find_node_by_class_dfs(&adapter.doc, root, class).expect("find the pre");
            adapter.computed_style(node).inherited.tab_size
        };

        assert_eq!(tab_size("d"), TabSize::Spaces(8.0));
        assert_eq!(tab_size("n"), TabSize::Spaces(4.0));
        assert_eq!(tab_size("l"), TabSize::Length(20.0));
    }

    #[test]
    fn a_rem_in_the_style_attribute_follows_the_root_font_size_too() {
        // The `style` attribute cascades at inline specificity like any other declaration, so
        // its `rem` resolves in the CSS computed stage against the root's font-size.
        let html = r#"
            <html>
            <head><style>html { font-size: 20px; }</style></head>
            <body><div id="attr" style="width: 2rem"></div></body>
            </html>
        "#;

        use crate::common::document::pipeline_doc::PipelineDocument;

        let mut doc = html_compile::<Config>(html);
        let ua = Css3System::load_default_useragent_stylesheet();
        doc.add_stylesheet(ua);
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();

        let node = find_node_by_id_attr(&adapter.doc, root, "attr").expect("find #attr");
        assert_eq!(
            adapter.computed_style(node).size.width,
            LengthPercentageAuto::Px(40.0),
            "expected 2rem to be 40px against a 20px root"
        );
    }

    /// `style="width: <value>"` on a div, with `<root_css>` applied to `html`.
    fn style_attr_width(root_css: &str, value: &str) -> LengthPercentageAuto {
        use crate::common::document::pipeline_doc::PipelineDocument;

        let html = format!(
            r#"<html><head><style>html {{ {root_css} }}</style></head>
               <body><div id="attr" style="width: {value}"></div></body></html>"#
        );
        let mut doc = html_compile::<Config>(&html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let node = find_node_by_id_attr(&adapter.doc, root, "attr").expect("find #attr");
        adapter.computed_style(node).size.width
    }

    #[test]
    fn a_rem_on_the_root_itself_uses_the_initial_font_size() {
        // css-values-4 §5.1.1: the root's own `font-size` is what *defines* a `rem`, so a `rem`
        // inside it means the initial 16px. Saying so is also what stops this recursing.
        use crate::common::document::pipeline_doc::PipelineDocument;

        let html = r#"<html><head><style>html { font-size: 2rem; }</style></head>
                      <body><div id="attr" style="width: 1rem"></div></body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let node = find_node_by_id_attr(&adapter.doc, root, "attr").expect("find #attr");

        // The root resolves 2rem against the initial 16px = 32px, and the div's 1rem then
        // follows that.
        assert_eq!(
            adapter.computed_style(node).size.width,
            LengthPercentageAuto::Px(32.0),
            "expected 32px"
        );
    }

    /// Under a bare `monospace` with no size declared anywhere, `em` is worth the 13px the quirk
    /// gives it, and a descendant that switches family goes back to 16px.
    #[test]
    fn em_follows_the_monospace_default_size() {
        use crate::common::document::pipeline_doc::PipelineDocument;

        let html = r#"<html><head><style>body { font-family: monospace; }</style></head>
                      <body><div id="mono">x<span id="big" style="font-size: 2em">y</span>
                      <span id="serif" style="font-family: serif">z</span>
                      <p id="wide" style="width: 2em"></p></div></body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let style = |id| {
            let node = find_node_by_id_attr(&adapter.doc, root, id).expect("find node");
            adapter.computed_style(node)
        };

        assert_eq!(style("mono").inherited.font_size, 13.0);
        assert_eq!(style("big").inherited.font_size, 26.0);
        assert_eq!(style("serif").inherited.font_size, 16.0);
        assert_eq!(style("wide").size.width, LengthPercentageAuto::Px(26.0));
    }

    #[test]
    fn a_percentage_root_font_size_still_sets_the_rem_basis() {
        // `html { font-size: 62.5% }` is the idiom that makes 1rem equal 10px, so the numbers
        // in a stylesheet read as tenths.

        assert_eq!(
            style_attr_width("font-size: 62.5%;", "2rem"),
            LengthPercentageAuto::Px(20.0),
            "expected 2rem to be 20px against a 62.5% root"
        );
    }

    #[test]
    fn rem_follows_the_root_font_size_and_em_the_elements_own() {
        // `rem` used to be hard-coded to the initial 16px, so a document that resizes its root
        // laid out at the wrong scale everywhere. `min()` is here because its operands are
        // font-relative too, and it is only resolvable once the basis exists.
        let html = r#"
            <html>
            <head>
                <style>
                    html   { font-size: 20px; }
                    #rem   { width: 2rem; }
                    #em    { font-size: 25px; width: 2em; }
                    #cmp   { font-size: 25px; width: min(2em, 30px); }
                </style>
            </head>
            <body>
                <div id="rem"></div>
                <div id="em"></div>
                <div id="cmp"></div>
            </body>
            </html>
        "#;

        use crate::common::document::pipeline_doc::PipelineDocument;

        let mut doc = html_compile::<Config>(html);
        let ua = Css3System::load_default_useragent_stylesheet();
        doc.add_stylesheet(ua);
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();

        let width_of = |id_attr: &str| {
            let node = find_node_by_id_attr(&adapter.doc, root, id_attr).unwrap_or_else(|| panic!("find #{id_attr}"));
            adapter.computed_style(node).size.width
        };

        for (id_attr, expected) in [("rem", 40.0), ("em", 50.0), ("cmp", 30.0)] {
            assert_eq!(
                width_of(id_attr),
                LengthPercentageAuto::Px(expected),
                "expected width {expected}px on #{id_attr}"
            );
        }
    }

    /// `lh` and `rlh` are the element's and the root's computed line-height, not a factor of the
    /// font-size. Inside `line-height` itself `lh` means the parent's, which is what keeps it
    /// from referring to itself. The numbers are Chromium's; `normal` is left out, since that
    /// one is the font's to decide.
    #[test]
    fn lh_and_rlh_follow_the_computed_line_height() {
        use crate::common::document::pipeline_doc::PipelineDocument;

        let html = r#"
            <html>
            <head>
                <style>
                    html  { font-size: 20px; line-height: 30px; }
                    #lh   { font-size: 20px; line-height: 40px; width: 1lh; }
                    #num  { font-size: 10px; line-height: 2; width: 1lh; }
                    #pct  { font-size: 10px; line-height: 150%; width: 2lh; }
                    #inh  { font-size: 10px; width: 1lh; }
                    #rlh  { width: 2rlh; }
                    #self { font-size: 10px; line-height: 2lh; width: 1lh; }
                </style>
            </head>
            <body>
                <div id="lh"></div>
                <div id="num"></div>
                <div id="pct"></div>
                <div id="inh"></div>
                <div id="rlh"></div>
                <div id="self"></div>
            </body>
            </html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let width_of = |id_attr: &str| {
            let node = find_node_by_id_attr(&adapter.doc, root, id_attr).unwrap_or_else(|| panic!("find #{id_attr}"));
            adapter.computed_style(node).size.width
        };

        for (id_attr, expected) in [
            ("lh", 40.0),
            ("num", 20.0),
            ("pct", 30.0),
            ("inh", 30.0),
            ("rlh", 60.0),
            ("self", 60.0),
        ] {
            assert_eq!(
                width_of(id_attr),
                LengthPercentageAuto::Px(expected),
                "expected width {expected}px on #{id_attr}"
            );
        }
    }

    /// The corners of `lh` the first cut got wrong, with Chromium's numbers: a `font-size` in
    /// `lh` measured against the parent's line-height before `em` is worked out from it, a bare
    /// `0` line-height, and an explicit `inherit` or `unset` of a percentage, which inherits the
    /// length the parent computed rather than the percentage.
    #[test]
    fn lh_in_font_size_zero_and_explicit_inheritance() {
        use crate::common::document::pipeline_doc::PipelineDocument;

        let html = r#"
            <html>
            <head>
                <style>
                    html      { font-size: 20px; line-height: 30px; }
                    #fs       { font-size: 2lh; width: 1em; }
                    #fs-own   { font-size: 2lh; line-height: 1; width: 1lh; }
                    #zero     { font-size: 10px; line-height: 0; width: 1lh; }
                    #parent   { font-size: 20px; line-height: 150%; }
                    #explicit { font-size: 10px; line-height: inherit; width: 1lh; }
                    #unset    { font-size: 10px; line-height: unset; width: 1lh; }
                </style>
            </head>
            <body>
                <div id="fs"></div>
                <div id="fs-own"></div>
                <div id="zero"></div>
                <div id="parent"><div id="explicit"></div><div id="unset"></div></div>
            </body>
            </html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let width_of = |id_attr: &str| {
            let node = find_node_by_id_attr(&adapter.doc, root, id_attr).unwrap_or_else(|| panic!("find #{id_attr}"));
            adapter.computed_style(node).size.width
        };

        for (id_attr, expected) in [
            ("fs", 60.0),
            ("fs-own", 60.0),
            ("zero", 0.0),
            ("explicit", 30.0),
            ("unset", 30.0),
        ] {
            assert_eq!(
                width_of(id_attr),
                LengthPercentageAuto::Px(expected),
                "expected width {expected}px on #{id_attr}"
            );
        }
    }

    #[test]
    fn calc_reaches_layout_as_a_length() {
        // `calc()` bodies were carried to layout as text and never evaluated, so every one of
        // these arrived as the string it was written as and contributed no length at all.
        let html = r#"
            <html>
            <head>
                <style>
                    html    { font-size: 20px; }
                    #plain  { width: calc(10px + 20px); }
                    #nested { width: calc(10px + calc(10px + calc(10px + calc(10px + 1px)))); }
                    #units  { width: calc(1in + 1px); }
                    #rel    { font-size: 25px; width: calc(2em + 1rem); }
                    #scaled { width: calc((10px + 20px) * 2 / 3); }
                </style>
            </head>
            <body>
                <div id="plain"></div>
                <div id="nested"></div>
                <div id="units"></div>
                <div id="rel"></div>
                <div id="scaled"></div>
            </body>
            </html>
        "#;

        use crate::common::document::pipeline_doc::PipelineDocument;

        let mut doc = html_compile::<Config>(html);
        let ua = Css3System::load_default_useragent_stylesheet();
        doc.add_stylesheet(ua);
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();

        for (id_attr, expected) in [
            ("plain", 30.0),
            ("nested", 41.0),
            // 1in is 96px by definition.
            ("units", 97.0),
            // 2em at 25px, plus 1rem against the root's 20px.
            ("rel", 70.0),
            ("scaled", 20.0),
        ] {
            let node = find_node_by_id_attr(&adapter.doc, root, id_attr).unwrap_or_else(|| panic!("find #{id_attr}"));
            let width = adapter.computed_style(node).size.width;
            assert!(
                width.to_px().is_some_and(|px| (px - expected).abs() < 0.1),
                "expected width {expected}px on #{id_attr}, got {width:?}"
            );
        }
    }

    // Regression: `line-height: 1.7` once rounded to 2.0, inflating every paragraph.
    #[test]
    fn unitless_line_height_keeps_fraction() {
        let html = r#"
            <html>
            <head>
                <style>
                    body { font-size: 17px; line-height: 1.7; }
                </style>
            </head>
            <body><section><p class="zone-intro">Gosub is in active early-stage development.</p></section></body>
            </html>
        "#;

        use crate::common::document::node::NodeType;
        use crate::common::document::pipeline_doc::PipelineDocument;

        let mut doc = html_compile::<Config>(html);
        let ua = Css3System::load_default_useragent_stylesheet();
        doc.add_stylesheet(ua);
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));

        let root = adapter.doc.root();
        let p = find_node_by_class_dfs(&adapter.doc, root, "zone-intro").expect("find p");
        let text_child = adapter
            .children(p)
            .into_iter()
            .find(|c| matches!(adapter.get_node_by_id(*c).map(|n| n.node_type), Some(NodeType::Text(_))))
            .expect("find text child");

        for id in [p, text_child] {
            let style = adapter.computed_style(id);
            let fs = style.inherited.font_size;
            assert!((fs - 17.0).abs() < 0.01, "expected font-size 17px, got {fs}");
            let lh = style.inherited.line_height;
            assert!(
                matches!(lh, LineHeight::Number(n) if (n - 1.7).abs() < 0.01),
                "expected line-height Number(1.7), got {lh:?}"
            );
        }
    }

    #[test]
    fn mix_blend_mode_reaches_element_style() {
        use crate::common::document::pipeline_doc::PipelineDocument;
        use crate::painter::commands::rectangle::BlendMode;

        let html = r#"
            <html>
            <head><style>.wreck { mix-blend-mode: multiply; }</style></head>
            <body><img class="wreck" src="x.png"></body>
            </html>
        "#;

        let mut doc = html_compile::<Config>(html);
        let ua = Css3System::load_default_useragent_stylesheet();
        doc.add_stylesheet(ua);
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));

        let root = adapter.doc.root();
        let img = find_node_by_class_dfs(&adapter.doc, root, "wreck").expect("find img");

        let kw = adapter.computed_style(img).box_group.mix_blend_mode.to_string();
        assert_eq!(kw, "multiply");
        assert_eq!(BlendMode::from_css_keyword(&kw), BlendMode::Multiply);

        // Elements without the property default to Normal.
        let body = adapter.body_node_id().expect("body");
        let kw = adapter.computed_style(body).box_group.mix_blend_mode.to_string();
        assert_eq!(BlendMode::from_css_keyword(&kw), BlendMode::Normal);
    }

    #[test]
    fn html_and_body_node_ids_are_found() {
        use crate::common::document::pipeline_doc::PipelineDocument;

        let html = "<html><body><p>Hi</p></body></html>";
        let doc = html_compile::<Config>(html);
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));

        let html_id = adapter.html_node_id();
        let body_id = adapter.body_node_id();

        assert!(html_id.is_some(), "html_node_id must resolve");
        assert!(body_id.is_some(), "body_node_id must resolve");
        assert_ne!(html_id, body_id);

        assert_eq!(adapter.tag_name(html_id.unwrap()), Some("html".to_string()));
        assert_eq!(adapter.tag_name(body_id.unwrap()), Some("body".to_string()));
    }

    fn find_node_by_class_dfs(
        doc: &DocumentImpl<Config>,
        node: gosub_shared::node::NodeId,
        target_class: &str,
    ) -> Option<gosub_shared::node::NodeId> {
        if let Some(attrs) = doc.attributes(node) {
            if attrs.get("class") == Some(target_class) {
                return Some(node);
            }
        }
        for &child in doc.children(node) {
            if let Some(found) = find_node_by_class_dfs(doc, child, target_class) {
                return Some(found);
            }
        }
        None
    }

    // A longhand declared after a shorthand must win, even though every longhand produced by
    // expanding a shorthand is applied after all the directly declared ones. Before the cascade
    // gained a document-order tiebreak, the expansion won every tie: `margin: 4px` beat a later
    // `margin-left`, and Wikipedia's `grid-template` shorthand erased the `grid-template-areas`
    // that a later rule set, collapsing the whole page shell into one grid cell.
    #[test]
    fn a_longhand_declared_after_a_shorthand_wins() {
        use crate::common::document::pipeline_doc::PipelineDocument;

        let html = r#"
            <html>
            <head>
                <style>
                    .same-rule { margin: 4px; margin-left: 80px; }
                    .later-rule { margin: 4px; }
                    .later-rule { margin-left: 80px; }
                    .grid { display: grid; grid-template: min-content / 12rem 1fr; }
                    .grid { grid-template-areas: 'head head' 'side body'; }
                </style>
            </head>
            <body>
                <div class="same-rule">a</div>
                <div class="later-rule">b</div>
                <div class="grid">c</div>
            </body>
            </html>
        "#;

        let mut doc = html_compile::<Config>(html);
        let ua = Css3System::load_default_useragent_stylesheet();
        doc.add_stylesheet(ua);
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();

        for class in ["same-rule", "later-rule"] {
            let id = find_node_by_class_dfs(&adapter.doc, root, class).expect("find the element");
            assert_eq!(
                adapter.computed_style(id).margin.left,
                LengthPercentageAuto::Px(80.0),
                "the later `margin-left` should beat the `margin` shorthand on .{class}"
            );
        }

        let grid = find_node_by_class_dfs(&adapter.doc, root, "grid").expect("find .grid");
        let areas: Vec<Vec<String>> = adapter
            .computed_style(grid)
            .grid
            .template_areas
            .iter()
            .map(|row| {
                row.iter()
                    .map(|cell| cell.as_deref().unwrap_or(".").to_string())
                    .collect()
            })
            .collect();
        assert_eq!(
            areas,
            [["head", "head"], ["side", "body"]],
            "the later `grid-template-areas` should survive the `grid-template` shorthand"
        );
    }

    // `font-size` written as a percentage or a keyword could not be turned into pixels, so
    // `font_size_px` fell back to its 16px default and the element rendered at full body size.
    // Every `<sup>` on Wikipedia is `font-size: 80%`, which is why every reference marker came out
    // as large as the text around it.
    #[test]
    fn font_size_resolves_percentages_and_keywords() {
        use crate::common::document::pipeline_doc::PipelineDocument;

        let html = r#"
            <html><head><style>
                body { font-size: 20px; }
                #pct { font-size: 80%; }
                #smaller { font-size: smaller; }
                #larger { font-size: larger; }
                #abs { font-size: small; }
                #outer { font-size: 50%; }
                #nested { font-size: 50%; }
                #padded { font-size: large; padding-left: 1em; }
            </style></head>
            <body>
                <p id="pct">a</p>
                <p id="smaller">b <b id="in-smaller">b</b></p>
                <p id="larger">c</p>
                <p id="abs">d</p>
                <p id="outer"><span id="nested">e</span></p>
                <p id="padded">f</p>
            </body></html>
        "#;

        let mut doc = html_compile::<Config>(html);
        let ua = Css3System::load_default_useragent_stylesheet();
        doc.add_stylesheet(ua);
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();

        let size_of = |id: &str| {
            adapter
                .computed_style(find_node_by_id_attr(&adapter.doc, root, id).expect("find the element"))
                .inherited
                .font_size
        };

        // Against the parent's 20px.
        assert!((size_of("pct") - 16.0).abs() < 0.01, "80% of 20px");
        assert!(
            (size_of("smaller") - 20.0 / 1.2).abs() < 0.01,
            "one step down from 20px"
        );
        assert!((size_of("larger") - 20.0 * 1.2).abs() < 0.01, "one step up from 20px");
        // A child inherits the size `smaller` computed to, not the keyword to apply again.
        assert!(
            (size_of("in-smaller") - 20.0 / 1.2).abs() < 0.01,
            "inherits one step down, got {}",
            size_of("in-smaller")
        );
        // An absolute keyword ignores the parent and takes its place on the CSS scale.
        assert!((size_of("abs") - 13.0).abs() < 0.01, "`small` is 13px");
        // Percentages compound down the tree: 50% of 50% of 20px.
        assert!(
            (size_of("nested") - 5.0).abs() < 0.01,
            "nested percentages compound: got {} for #nested, {} for #outer",
            size_of("nested"),
            size_of("outer")
        );
        // An `em` on a keyword-sized element is the element's own size, not its parent's.
        let padded = find_node_by_id_attr(&adapter.doc, root, "padded").expect("find #padded");
        assert_eq!(
            adapter.computed_style(padded).padding.left,
            LengthPercentage::Px(18.0),
            "1em of `large`"
        );
    }

    // Covers the shorthand (the HN `.votearrow` case), the longhand, and an inline style.
    #[test]
    fn background_image_is_read_from_css() {
        use crate::common::document::pipeline_doc::PipelineDocument;

        let html = r#"
            <html>
            <head>
                <style>
                    .votearrow { background: url(grayarrow.gif) no-repeat; }
                    #longhand  { background-image: url("pic.png"); }
                </style>
            </head>
            <body>
                <div class="votearrow">up</div>
                <div id="longhand">x</div>
                <div id="inline" style="background-image: url(inline.gif)">y</div>
                <div id="plain">z</div>
            </body>
            </html>
        "#;

        let mut doc = html_compile::<Config>(html);
        let ua = Css3System::load_default_useragent_stylesheet();
        doc.add_stylesheet(ua);
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();

        let url_of = |id| match adapter.computed_style(id).background.first_url() {
            Some((url, _)) => url.to_string(),
            None => panic!("expected a background image url"),
        };

        let longhand = find_node_by_id_attr(&adapter.doc, root, "longhand").expect("find #longhand");
        assert_eq!(url_of(longhand), "pic.png", "longhand url not read");

        let votearrow = find_node_by_class_dfs(&adapter.doc, root, "votearrow").expect("find .votearrow");
        assert_eq!(url_of(votearrow), "grayarrow.gif", "shorthand url not read");

        let inline = find_node_by_id_attr(&adapter.doc, root, "inline").expect("find #inline");
        assert_eq!(url_of(inline), "inline.gif", "inline url not read");

        // An element without a background-image has no image at all, which is what the initial
        // value `none` means.
        let plain = find_node_by_id_attr(&adapter.doc, root, "plain").expect("find #plain");
        assert!(
            adapter.computed_style(plain).background.layers.is_empty(),
            "plain element should have no background image"
        );
    }

    /// A `var()` inside a function's arguments is substituted like any other, so the
    /// Tailwind-shaped `rgb(<channels> / var(--tw-text-opacity))` paints the colour it names.
    ///
    /// It used to reach the `<color>` grammar as an unsubstituted `rgb()` call, which matches
    /// nothing, so the declaration was dropped and the text stayed black. css-variables-1 §3
    /// substitutes on the token stream before the value is read, which is what makes the
    /// substituted value a colour.
    #[test]
    fn a_var_inside_a_colour_function_paints_that_colour() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::Color;

        let html = r#"<html><head><style>
          * { --tw-text-opacity: 1 }
          .text-blue-500 { color: rgb(59 130 246 / var(--tw-text-opacity)) }
        </style></head>
        <body><div class="text-blue-500" id="target">x</div></body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let target = find_node_by_id_attr(&adapter.doc, root, "target").expect("#target");

        assert_eq!(
            adapter.computed_style(target).inherited.color,
            Color::rgba(59, 130, 246, 255)
        );
    }

    /// What the ancestor bloom filter may and may not drop.
    ///
    /// Every rule here reaches `#target` through the selector index, so each one is decided by
    /// the filter and then by the matcher. Three of them must apply and one must not, and the
    /// two that reach across a sibling combinator are the shapes the ancestor rule is easiest
    /// to get wrong on.
    #[test]
    fn ancestor_conditions_survive_the_filter() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::Color;

        let html = r#"<html><head><style>
          /* The class is on the grandparent: applies. */
          .wrapper .target { color: rgb(1, 2, 3) }
          /* No ancestor carries it, and no element on the page does: never applies. */
          .absent .target { background-color: rgb(4, 5, 6) }
          /* `.wrapper` and `.sibling` are both ancestors, `.middle` is not: applies. */
          .wrapper > .middle ~ .sibling .target { border-top-color: rgb(7, 8, 9) }
          /* `.first` is a sibling of an ancestor rather than one, so it must not be required:
             applies, and a filter that demanded `.first` of an ancestor would lose it. */
          .first ~ .wrapper .target { border-bottom-color: rgb(10, 11, 12) }
        </style></head>
        <body>
          <div class="first"></div>
          <div class="wrapper">
            <div class="middle"></div>
            <div class="sibling"><div class="target" id="target">x</div></div>
          </div>
        </body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let target = find_node_by_id_attr(&adapter.doc, root, "target").expect("#target");
        let style = adapter.computed_style(target);

        assert_eq!(style.inherited.color, Color::rgba(1, 2, 3, 255), "ancestor class");
        assert_ne!(
            style.background.color,
            Color::rgba(4, 5, 6, 255),
            "a class no ancestor has must not apply"
        );
        assert_eq!(
            style.border.top_color,
            Color::rgba(7, 8, 9, 255),
            "ancestor across a child and a sibling combinator"
        );
        assert_eq!(
            style.border.bottom_color,
            Color::rgba(10, 11, 12, 255),
            "a sibling of an ancestor is not an ancestor requirement"
        );
    }

    fn find_node_by_id_attr(
        doc: &DocumentImpl<Config>,
        node: gosub_shared::node::NodeId,
        target_id: &str,
    ) -> Option<gosub_shared::node::NodeId> {
        use gosub_interface::document::Document as _;

        if let Some(attrs) = doc.attributes(node) {
            if attrs.get("id") == Some(target_id) {
                return Some(node);
            }
        }
        for &child in doc.children(node) {
            if let Some(found) = find_node_by_id_attr(doc, child, target_id) {
                return Some(found);
            }
        }
        None
    }

    /// A [`StylesheetSource`] that reads `file://` URLs straight off disk.
    ///
    /// The parser does not fetch — an `@import` asks whoever is driving the parse, which in
    /// the browser is the resource pipeline and its Fetcher. A unit test has no fetcher, and
    /// what these cases are about is the cascade, not the transport.
    #[derive(Debug)]
    struct DiskSheets;

    impl gosub_html5::parser::StylesheetSource for DiskSheets {
        fn fetch_blocking(&self, urls: &[String]) -> Vec<Option<(String, Vec<u8>)>> {
            urls.iter()
                .map(|url| {
                    url::Url::parse(url)
                        .ok()
                        .and_then(|url| url.to_file_path().ok())
                        .and_then(|path| std::fs::read(path).ok())
                        .map(|bytes| (url.clone(), bytes))
                })
                .collect()
        }
    }

    /// `html_compile`, with a source for the sheets an `@import` asks for.
    fn html_compile_with_sheets(html: &str) -> DocumentImpl<Config> {
        use gosub_shared::byte_stream::{ByteStream, Encoding};

        let mut stream = ByteStream::from_str(html, Encoding::UTF8);
        let mut doc = gosub_html5::document::builder::DocumentBuilderImpl::new_document::<Config>(None);
        let options = gosub_html5::parser::Html5ParserOptions {
            scripting_enabled: true,
            stylesheets: Some(Arc::new(DiskSheets)),
            scripts: None,
            script_sources: None,
        };
        let _ = gosub_html5::parser::Html5Parser::<Config>::parse_document(&mut stream, &mut doc, Some(options));
        doc
    }

    /// Width of the element with `id="{id_attr}"`, in px, after the full style path.
    fn width_px_of(html: &str, id_attr: &str) -> f32 {
        use crate::common::document::pipeline_doc::PipelineDocument;

        let mut doc = html_compile_with_sheets(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let id = find_node_by_id_attr(&adapter.doc, root, id_attr).expect("element not found");
        match adapter.computed_style(id).size.width.to_px() {
            Some(w) => w,
            None => panic!("expected a px width"),
        }
    }

    /// As `width_px_of`, for a property the importing sheet in the `@import` tests leaves alone.
    fn height_px_of(html: &str, id_attr: &str) -> f32 {
        use crate::common::document::pipeline_doc::PipelineDocument;

        let mut doc = html_compile_with_sheets(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let id = find_node_by_id_attr(&adapter.doc, root, id_attr).expect("element not found");
        adapter.computed_style(id).size.height.to_px().unwrap_or(f32::NAN)
    }

    #[test]
    fn rule_takes_the_highest_specificity_of_its_matching_selectors() {
        // `.item, #target` matches twice; the rule must cascade with the id's specificity,
        // so the later class-only rule does not win.
        let html = r#"
            <html><head><style>
                .item, #target { width: 200px; display: block; }
                .other { width: 100px; }
            </style></head>
            <body><div id="target" class="item other">x</div></body></html>
        "#;
        let w = width_px_of(html, "target");
        assert!((w - 200.0).abs() < 0.5, "expected 200.0px, got {w}");
    }

    #[test]
    fn custom_properties_cascade_by_importance_and_specificity() {
        // A later, plain declaration must not override an earlier `!important` one, and a
        // class must beat a type selector regardless of order.
        let html = r#"
            <html><head><style>
                .theme { --w: 200px !important; }
                div { --w: 50px; }
                .late { --w: 100px; }
                #target { width: var(--w); display: block; }
            </style></head>
            <body><div id="target" class="theme late">x</div></body></html>
        "#;
        let w = width_px_of(html, "target");
        assert!((w - 200.0).abs() < 0.5, "expected 200.0px, got {w}");

        let html = r#"
            <html><head><style>
                .theme { --w: 200px; }
                div { --w: 50px; }
                #target { width: var(--w); display: block; }
            </style></head>
            <body><div id="target" class="theme">x</div></body></html>
        "#;
        let w = width_px_of(html, "target");
        assert!((w - 200.0).abs() < 0.5, "expected 200.0px, got {w}");
    }

    #[test]
    fn custom_properties_inherit_from_ancestors() {
        let html = r#"
            <html><head><style>
                body { --w: 300px; }
                .mid { --w: 120px; }
                #target { width: var(--w); display: block; }
                #plain { width: var(--w); display: block; }
            </style></head>
            <body>
                <div class="mid"><div><span id="target">x</span></div></div>
                <div id="plain">y</div>
            </body></html>
        "#;
        let w = width_px_of(html, "target");
        assert!((w - 120.0).abs() < 0.5, "expected 120.0px, got {w}");
        let w = width_px_of(html, "plain");
        assert!((w - 300.0).abs() < 0.5, "expected 300.0px, got {w}");
    }

    /// Wikipedia's citation brackets: `.reference a::before { content: "[" }`. A string holding
    /// `[`, `]` or `/` was refused by the grammar as punctuation, so no box was generated.
    #[test]
    fn content_strings_of_brackets_and_slashes_generate_their_text() {
        use crate::common::document::node::NodeType;
        use crate::common::document::pipeline_doc::PipelineDocument;

        let html = r#"<html><head><style>
            #cite::before { content: "["; }
            #cite::after { content: "]"; }
            #slash::before { content: "/"; }
        </style></head><body><sup id="cite">1</sup><span id="slash">x</span></body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();

        // The text of every node below `id`, generated or not, in order.
        fn text_below(adapter: &GosubDocumentAdapter<Config>, id: gosub_shared::node::NodeId, out: &mut String) {
            for child in adapter.children(id) {
                if let Some(NodeType::Text(text)) = adapter.get_node_by_id(child).map(|n| n.node_type) {
                    out.push_str(&text);
                }
                text_below(adapter, child, out);
            }
        }
        let text_of = |id: &str| {
            let mut out = String::new();
            text_below(
                &adapter,
                find_node_by_id_attr(&adapter.doc, root, id).expect(id),
                &mut out,
            );
            out
        };

        assert_eq!(text_of("cite"), "[1]");
        assert_eq!(text_of("slash"), "/x");
    }

    #[test]
    fn inline_custom_properties_join_the_scope() {
        // Same element, a descendant, and a pseudo-element all resolve `var()` against the
        // `style` attribute, which outranks any stylesheet rule.
        let html = r#"
            <html><head><style>
                #target { --w: 50px; }
                #target, #child, #host { width: var(--w); display: block; }
                #host::before { content: "x"; display: block; width: var(--w); }
            </style></head>
            <body>
                <div id="target" style="--w: 200px">x</div>
                <div style="--w: 120px"><div id="child">y</div></div>
                <div id="host" style="--w: 90px">z</div>
            </body></html>
        "#;
        let w = width_px_of(html, "target");
        assert!((w - 200.0).abs() < 0.5, "expected 200px, got {w}");
        let w = width_px_of(html, "child");
        assert!((w - 120.0).abs() < 0.5, "expected 120px, got {w}");

        use crate::common::document::pipeline_doc::PipelineDocument;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let host = find_node_by_id_attr(&adapter.doc, root, "host").expect("host");
        let before = adapter.children(host)[0];
        match adapter.computed_style(before).size.width.to_px() {
            Some(w) => assert!((w - 90.0).abs() < 0.5, "expected 90px, got {w}"),
            None => panic!("expected a px width on ::before"),
        }
    }

    /// `left: 0; right: 0` stretches across the containing block, not across taffy's parent.
    ///
    /// Taffy does stretch a box between opposing insets, but it measures from the immediate
    /// parent. With a narrow static wrapper between the box and its positioned ancestor, that
    /// gave the wrapper's width - and the placement pass only moved the box, so the wrong width
    /// survived. The second layout pass hands taffy insets rebased onto the parent so its own
    /// algorithm produces the right size, and re-lays-out the children at that size.
    /// Building the taffy tree, taffy's layout and the paint walk all recurse, and before the
    /// depth cap a few hundred nested `<div>`s overflowed the stack and aborted the process.
    /// It is also where the SVG proof of concept ends up once the decoder rejects it: the `<g>`s
    /// are left to lay out as ordinary elements. Part of GHSA-c762-mxfh-vwvp.
    ///
    /// Asking for the style of an element thousands of levels deep, before anything above it has
    /// been resolved, used to recurse once per ancestor and overflow the stack. The ancestors are
    /// now resolved outermost first. Part of GHSA-c762-mxfh-vwvp.
    #[test]
    fn a_deeply_nested_element_resolves_its_style_cold() {
        use crate::common::document::pipeline_doc::PipelineDocument;

        const DEPTH: usize = 5000;

        let font_size = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let html = format!(
                    "<html><body style=\"font-size: 20px\">{}x{}</body></html>",
                    "<div>".repeat(DEPTH),
                    "</div>".repeat(DEPTH)
                );
                let mut doc = html_compile::<Config>(&html);
                doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
                let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
                // Walk the DOM, not the adapter: its `children` resolves each child's display on
                // the way down, which would warm the cache top-down and hide the recursion.
                let mut deepest = adapter.doc.root();
                while let Some(&child) = adapter.doc.children(deepest).last() {
                    deepest = child;
                }
                adapter.computed_style(deepest).inherited.font_size
            })
            .expect("spawn")
            .join()
            .expect("style resolution must not abort the process");

        assert_eq!(font_size, 20.0);
    }

    /// On a 2 MiB stack, which is what a tokio worker gives layout.
    #[test]
    fn a_deeply_nested_page_is_capped() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        const DEPTH: usize = 2000;

        let laid_out = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let html = format!(
                    "<html><body>{}x{}</body></html>",
                    "<div>".repeat(DEPTH),
                    "</div>".repeat(DEPTH)
                );
                let mut doc = html_compile::<Config>(&html);
                doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
                let mut render_tree = RenderTree::new(Arc::new(GosubDocumentAdapter::<Config>::new(Arc::new(doc))));
                render_tree.parse().expect("render tree");
                TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0)
            })
            .expect("spawn")
            .join()
            .expect("layout must not abort the process");

        // The element at the limit becomes a leaf, so the tree holds exactly the levels above it
        // and nothing below. Checking the depth actually reached, not just that the tree is
        // smaller than the document, is what separates "capped" from "layout gave up early".
        let depth_of = |mut id| {
            let mut d = 0;
            while let Some(node) = laid_out.arena.get(&id) {
                let Some(parent) = node.parent else { break };
                d += 1;
                id = parent;
            }
            d
        };
        let deepest = laid_out.arena.keys().map(|id| depth_of(*id)).max().unwrap_or(0);
        assert_eq!(
            deepest,
            crate::layouter::taffy::MAX_LAYOUT_DEPTH,
            "expected the layout tree to reach exactly the cap; {} boxes in total",
            laid_out.arena.len()
        );
        assert!(laid_out.arena.len() < DEPTH, "the subtree past the cap must be dropped");
    }

    /// The tree builder caps nesting at 512 levels, but a document can be built without it, and
    /// the layout depth cap only bounds the walks over the layout tree. Two layout passes walk the
    /// DOM instead - collecting tables and sizing inline boxes - and the cascade's inherited
    /// values drop as a chain as long as the tree is deep. At 20,000 levels each of those
    /// overflowed a 2 MiB stack.
    #[test]
    fn a_deep_tree_built_without_the_parser_lays_out() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;
        use gosub_html5::node::HTML_NAMESPACE;
        use gosub_shared::byte_stream::Location;

        const DEPTH: usize = 20_000;

        for tag in ["div", "span"] {
            let boxes = std::thread::Builder::new()
                .stack_size(2 * 1024 * 1024)
                .spawn(move || {
                    let mut doc = html_compile::<Config>("<html><body></body></html>");
                    let html = doc.children(doc.root())[0];
                    let mut parent = *doc.children(html).last().expect("body");
                    for _ in 0..DEPTH {
                        let child =
                            doc.create_element(tag, Some(HTML_NAMESPACE), Default::default(), Location::default());
                        doc.attach(child, parent, None).unwrap();
                        parent = child;
                    }
                    let text = doc.create_text("x", Location::default());
                    doc.attach(text, parent, None).unwrap();
                    doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());

                    let mut render_tree = RenderTree::new(Arc::new(GosubDocumentAdapter::<Config>::new(Arc::new(doc))));
                    render_tree.parse().expect("render tree");
                    let laid_out = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);
                    laid_out.arena.len()
                })
                .expect("spawn")
                .join()
                .unwrap_or_else(|_| panic!("<{tag}> x {DEPTH}: layout must not abort the process"));

            assert!(
                boxes < DEPTH,
                "<{tag}>: the subtree past the layout cap must be dropped"
            );
        }
    }

    /// The same, with a table over it. The table passes walk the DOM on their own account -
    /// `subtree_contains_table` looks for a nested table under every cell, and `apply_recursive`
    /// walks a cell's subtree twice to apply the collapsed-border positions - so a *shallow*
    /// table whose cell holds a deep subtree reaches them however shallow the table itself is.
    /// The layout depth cap does not bound either walk: one is now bounded in its own right, the
    /// other runs off an explicit stack.
    #[test]
    fn a_deep_subtree_inside_a_table_cell_built_without_the_parser_lays_out() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;
        use gosub_html5::node::HTML_NAMESPACE;
        use gosub_shared::byte_stream::Location;

        const DEPTH: usize = 20_000;

        let boxes = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let mut doc = html_compile::<Config>("<html><body></body></html>");
                let html = doc.children(doc.root())[0];
                let body = *doc.children(html).last().expect("body");

                // The table itself is three levels deep; everything below the cell is the load.
                let mut parent = body;
                for tag in ["table", "tr", "td"] {
                    let node = doc.create_element(tag, Some(HTML_NAMESPACE), Default::default(), Location::default());
                    doc.attach(node, parent, None).unwrap();
                    parent = node;
                }
                for _ in 0..DEPTH {
                    let child =
                        doc.create_element("div", Some(HTML_NAMESPACE), Default::default(), Location::default());
                    doc.attach(child, parent, None).unwrap();
                    parent = child;
                }
                let text = doc.create_text("x", Location::default());
                doc.attach(text, parent, None).unwrap();
                doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());

                let mut render_tree = RenderTree::new(Arc::new(GosubDocumentAdapter::<Config>::new(Arc::new(doc))));
                render_tree.parse().expect("render tree");
                let laid_out = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);
                laid_out.arena.len()
            })
            .expect("spawn")
            .join()
            .unwrap_or_else(|_| panic!("a table cell holding {DEPTH} nested elements must not abort the process"));

        assert!(boxes < DEPTH, "the subtree past the layout cap must be dropped");
    }

    /// The same depth through the parser, which is what a page gets: the tree builder caps it at
    /// 512 levels before any of the passes above see it.
    #[test]
    fn a_page_nesting_twenty_thousand_inline_boxes_lays_out() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        const DEPTH: usize = 20_000;

        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let html = format!(
                    "<html><body>{}x{}</body></html>",
                    "<span>".repeat(DEPTH),
                    "</span>".repeat(DEPTH)
                );
                let mut doc = html_compile::<Config>(&html);
                doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
                let mut render_tree = RenderTree::new(Arc::new(GosubDocumentAdapter::<Config>::new(Arc::new(doc))));
                render_tree.parse().expect("render tree");
                TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);
            })
            .expect("spawn")
            .join()
            .expect("layout must not abort the process");
    }

    /// Each table whose real height differs from the first taffy pass moves the flow below it.
    /// That used to scan and move the whole layout tree once per table, so a page of many
    /// sibling tables did work in the square of its size. 10,000 took 19 s in a release build.
    /// The moves are now applied once, so each box moves at most once for them.
    #[test]
    fn sibling_tables_move_each_box_a_bounded_number_of_times() {
        use crate::common::geo::Dimension;
        use crate::layouter::table::TRANSLATIONS;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        const TABLES: usize = 500;

        let html = format!(
            "<html><body>{}</body></html>",
            "<table><tr><td>x</td></tr></table>".repeat(TABLES)
        );
        let mut doc = html_compile::<Config>(&html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let mut render_tree = RenderTree::new(Arc::new(GosubDocumentAdapter::<Config>::new(Arc::new(doc))));
        render_tree.parse().expect("render tree");

        TRANSLATIONS.with(|n| n.set(0));
        let laid_out = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);
        let moves = TRANSLATIONS.with(|n| n.get());

        // One move per box for the flow shifts, plus what lattice does inside each table.
        let boxes = laid_out.arena.len();
        assert!(
            moves <= 4 * boxes,
            "{moves} box moves for {boxes} boxes; the flow shifts are quadratic again"
        );
        // The tables still stack. Each one starts at or below the bottom of the previous one;
        // increasing tops alone would let them overlap.
        let mut tables: Vec<_> = laid_out
            .arena
            .values()
            .filter(|el| laid_out.render_tree.doc.tag_name(el.dom_node_id).as_deref() == Some("table"))
            .map(|el| el.box_model.border_box)
            .collect();
        tables.sort_by(|a, b| a.y.total_cmp(&b.y));
        assert_eq!(tables.len(), TABLES);
        for pair in tables.windows(2) {
            assert!(pair[0].height > 0.0, "empty table at y={}", pair[0].y);
            assert!(
                pair[1].y >= pair[0].y + pair[0].height - 0.5,
                "table at y={} overlaps the one above it, which ends at {}",
                pair[1].y,
                pair[0].y + pair[0].height
            );
        }
    }

    /// An `<img>` lays out at the candidate its `srcset` or `<picture>` selects, and at that
    /// candidate's density: a 2x image of 80x40 pixels is a 40x20 box. A plain `src` is 1x.
    #[test]
    fn an_image_lays_out_at_its_selected_candidate_and_density() {
        use crate::common::geo::Dimension;
        use crate::common::MediaStore;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;
        use base64::Engine;
        use gosub_fontmanager::ParleyFontSystem;
        use parking_lot::Mutex;

        let png = |width: u32, height: u32| {
            use image::ImageEncoder;
            let mut bytes = Vec::new();
            image::codecs::png::PngEncoder::new(&mut bytes)
                .write_image(
                    &vec![255; (width * height * 4) as usize],
                    width,
                    height,
                    image::ExtendedColorType::Rgba8,
                )
                .expect("encode");
            format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            )
        };
        let (big, small) = (png(80, 40), png(30, 30));
        let html = format!(
            r#"<html><head><style>body {{ margin: 0 }}</style></head><body>
                <img id="plain" src="{big}">
                <img id="dense" src="{small}" srcset="{big} 2x">
                <img id="srcset-only" srcset="{big} 2x">
                <picture>
                    <source srcset="{small}" media="(min-width: 10000px)">
                    <source srcset="{small}" type="image/avif">
                    <source srcset="{big} 2x">
                    <img id="pictured" src="{small}">
                </picture>
            </body></html>"#
        );

        gosub_css3::media_query::set_media_environment(gosub_css3::media_query::MediaEnvironment {
            width: 800.0,
            height: 600.0,
            device_pixel_ratio: 2.0,
            ..Default::default()
        });
        let mut doc = html_compile::<Config>(&html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let ids = ["plain", "dense", "srcset-only", "pictured"]
            .map(|id| find_node_by_id_attr(&adapter.doc, root, id).expect(id));

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        // Data URLs decode in place, and synchronously: one layout pass has the sizes.
        let store = Arc::new(MediaStore::new());
        store.set_synchronous_fetch(true);
        let layouter =
            TaffyLayouter::with_font_system_and_media_store(Arc::new(Mutex::new(ParleyFontSystem::new())), store);
        let mut layouter = layouter;
        let layout_tree = layouter.layout(render_tree, Some(Dimension::new(800.0, 600.0)), 2.0);

        let size = |dom| {
            let b = layout_tree
                .arena
                .values()
                .find(|el| el.dom_node_id == dom)
                .expect("the img is laid out")
                .box_model
                .content_box;
            (b.width.round(), b.height.round())
        };
        let [plain, dense, srcset_only, pictured] = ids;
        assert_eq!(size(plain), (80.0, 40.0), "src is 1x");
        assert_eq!(size(dense), (40.0, 20.0), "the 2x candidate, at half its pixels");
        assert_eq!(
            size(srcset_only),
            (40.0, 20.0),
            "an img with only srcset is still shown"
        );
        assert_eq!(
            size(pictured),
            (40.0, 20.0),
            "the first source that matches and decodes"
        );
    }

    /// A replaced element or form control made `display: block` keeps its own width, as it
    /// has inline (CSS 2 §10.3.4); only a non-replaced block is stretched to its container.
    /// An explicit width still wins.
    #[test]
    fn a_block_level_image_or_control_keeps_its_own_width() {
        use crate::common::geo::Dimension;
        use crate::common::MediaStore;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;
        use base64::Engine;
        use gosub_fontmanager::ParleyFontSystem;
        use parking_lot::Mutex;

        let png = {
            use image::ImageEncoder;
            let mut bytes = Vec::new();
            image::codecs::png::PngEncoder::new(&mut bytes)
                .write_image(&[255; 80 * 40 * 4], 80, 40, image::ExtendedColorType::Rgba8)
                .expect("encode");
            format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            )
        };
        let controls = ["input", "select", "textarea", "progress", "meter"];
        let mut body =
            format!(r#"<img id="img-inline" src="{png}"><img id="img-block" style="display: block" src="{png}">"#);
        for tag in controls {
            let close = if tag == "input" {
                String::new()
            } else {
                format!("</{tag}>")
            };
            body.push_str(&format!(
                r#"<div><{tag} id="{tag}-inline">{close}</div><{tag} id="{tag}-block" style="display: block">{close}"#
            ));
        }
        body.push_str(r#"<input id="input-full" style="display: block; width: 100%">"#);
        let html = format!(r#"<html><head><style>body {{ margin: 0 }}</style></head><body>{body}</body></html>"#);

        gosub_css3::media_query::set_media_environment(gosub_css3::media_query::MediaEnvironment {
            width: 800.0,
            height: 600.0,
            device_pixel_ratio: 1.0,
            ..Default::default()
        });
        let mut doc = html_compile::<Config>(&html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let id = |id: &str| find_node_by_id_attr(&adapter.doc, root, id).expect("element in the test page");
        let mut ids = vec![("img", id("img-inline"), id("img-block"))];
        for tag in controls {
            ids.push((tag, id(&format!("{tag}-inline")), id(&format!("{tag}-block"))));
        }
        let full = id("input-full");

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let store = Arc::new(MediaStore::new());
        store.set_synchronous_fetch(true);
        let mut layouter =
            TaffyLayouter::with_font_system_and_media_store(Arc::new(Mutex::new(ParleyFontSystem::new())), store);
        let layout_tree = layouter.layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        let width = |dom| {
            layout_tree
                .arena
                .values()
                .find(|el| el.dom_node_id == dom)
                .expect("the element is laid out")
                .box_model
                .border_box
                .width
                .round()
        };
        for (tag, inline, block) in ids {
            assert!(width(inline) < 400.0, "{tag} inline is narrow ({})", width(inline));
            assert_eq!(width(block), width(inline), "{tag} as a block keeps its inline width");
        }
        let content = |dom| {
            let el = layout_tree.arena.values().find(|el| el.dom_node_id == dom);
            el.expect("the element is laid out").box_model.content_box.width.round()
        };
        assert_eq!(content(full), 800.0, "width: 100% still fills the line");
    }

    /// `object-fit` and `object-position` place an 80x40 image in a 100x100 box. The image is
    /// painted over the content box as one non-repeating tile positioned in it (backends paint a
    /// tile only where it lies): `contain` letterboxes it, `cover` crops it, `none` keeps its size
    /// at the chosen corner, `scale-down` behaves as `none` when the image is the smaller one.
    /// Padding moves the content box, and `fill` still stretches the image over the whole box.
    #[test]
    fn object_fit_places_the_image_in_its_content_box() {
        use crate::common::browser_state::{BrowserState, WireframeState};
        use crate::common::geo::{Dimension, Rect};
        use crate::common::MediaStore;
        use crate::layering::layer::LayerList;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;
        use crate::painter::commands::brush::Brush;
        use crate::painter::commands::PaintCommand;
        use crate::painter::Painter;
        use base64::Engine;
        use gosub_fontmanager::ParleyFontSystem;
        use image::ImageEncoder;
        use parking_lot::Mutex;

        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&[255; 80 * 40 * 4], 80, 40, image::ExtendedColorType::Rgba8)
            .expect("encode");
        let src = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        );
        let html = format!(
            r#"<html><head><style>
                body {{ margin: 0 }}
                img {{ display: block; width: 100px; height: 100px; }}
            </style></head><body>
                <img id="contain" src="{src}" style="object-fit: contain">
                <img id="cover" src="{src}" style="object-fit: cover">
                <img id="none" src="{src}" style="object-fit: none; object-position: right bottom">
                <img id="scale-down" src="{src}" style="object-fit: scale-down; object-position: 10px 20px">
                <img id="padded" src="{src}" style="object-fit: contain; object-position: left top; padding: 5px">
                <img id="fill" src="{src}">
                <img id="avatar" src="{src}" style="object-fit: cover; width: 100.1px; border-radius: 50%">
                <img id="corner" src="{src}" style="object-fit: none; object-position: left top; border-radius: 50%">
            </body></html>"#
        );

        let mut doc = html_compile::<Config>(&html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let ids = [
            "contain",
            "cover",
            "none",
            "scale-down",
            "padded",
            "fill",
            "avatar",
            "corner",
        ]
        .map(|id| find_node_by_id_attr(&adapter.doc, root, id).expect(id));

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let store = Arc::new(MediaStore::new());
        store.set_synchronous_fetch(true);
        let mut layouter =
            TaffyLayouter::with_font_system_and_media_store(Arc::new(Mutex::new(ParleyFontSystem::new())), store);
        let layout_tree = layouter.layout(render_tree, Some(Dimension::new(800.0, 800.0)), 1.0);
        let elements: Vec<_> = ids
            .iter()
            .map(|dom| {
                let (id, el) = layout_tree
                    .arena
                    .iter()
                    .find(|(_, el)| el.dom_node_id == *dom)
                    .expect("the img is laid out");
                (*id, el.box_model.border_box.y)
            })
            .collect();

        let layer_list = Arc::new(LayerList::new(Arc::new(layout_tree)));
        let state = BrowserState {
            visible_layer_list: vec![true; layer_list.layer_ids.read().len()],
            wireframed: WireframeState::None,
            debug_hover: false,
            current_hovered_element: None,
            show_tilegrid: false,
            debug_table_cells: false,
            viewport: Rect::new(0.0, 0.0, 800.0, 800.0),
            tile_list: None,
            dpi_scale_factor: 1.0,
        };
        let painter = Painter::new(layer_list, None);

        // The one image rectangle each element paints: its rect relative to the element's top,
        // and its tile as (width, height, x, y), or `None` for a stretched image.
        type Placed = ((f64, f64, f64, f64), Option<(f32, f32, f32, f32)>);
        let image_of = |(id, top): (_, f64)| -> Placed {
            let images: Vec<Placed> = painter
                .paint_element(id, &state)
                .into_iter()
                .filter_map(|cmd| match cmd {
                    PaintCommand::Rectangle(r) => match r.background() {
                        Some(Brush::Image(_, tiling)) => {
                            let rect = r.rect();
                            let tile = tiling.map(|t| (t.tile_size.0, t.tile_size.1, t.position.0, t.position.1));
                            Some(((rect.x, rect.y - top, rect.width, rect.height), tile))
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            assert_eq!(images.len(), 1, "one image rectangle: {images:?}");
            images[0]
        };
        let [contain, cover, none, scale_down, padded, fill] = [0, 1, 2, 3, 4, 5].map(|i| image_of(elements[i]));

        assert_eq!(
            contain,
            ((0.0, 0.0, 100.0, 100.0), Some((100.0, 50.0, 0.0, 25.0))),
            "contain: full width, centred"
        );
        assert_eq!(
            cover,
            ((0.0, 0.0, 100.0, 100.0), Some((200.0, 100.0, -50.0, 0.0))),
            "cover: full height, cropped either side"
        );
        assert_eq!(
            none,
            ((0.0, 0.0, 100.0, 100.0), Some((80.0, 40.0, 20.0, 60.0))),
            "none: natural size, at the bottom-right corner"
        );
        assert_eq!(
            scale_down,
            ((0.0, 0.0, 100.0, 100.0), Some((80.0, 40.0, 10.0, 20.0))),
            "scale-down: never enlarged, offset from the top-left"
        );
        assert_eq!(
            padded,
            ((5.0, 5.0, 100.0, 100.0), Some((100.0, 50.0, 0.0, 0.0))),
            "the content box, inside the padding"
        );
        assert_eq!(fill, ((0.0, 0.0, 100.0, 100.0), None), "fill stretches over the box");

        // The image rectangle carries the content box's radii whatever part of the box the image
        // covers: a round avatar (with a width f32 cannot hold exactly), and an image that covers
        // only the top-left corner, which must still follow that corner's curve.
        let image_rounded = |i: usize| {
            painter.paint_element(elements[i].0, &state).into_iter().any(|cmd| {
                matches!(&cmd, PaintCommand::Rectangle(r) if matches!(r.background(), Some(Brush::Image(..))) && r.is_rounded())
            })
        };
        assert!(image_rounded(6), "a cover image is clipped to the rounded box");
        assert!(
            image_rounded(7),
            "a partly covering image is clipped to the rounded corner"
        );
    }

    /// Percentage padding on the table resolves against the containing block's width: 5% of
    /// 400px is 20px a side. The caption spans the table's border box, padding included, and the
    /// cell sits inside that padding. The numbers are Chromium's. The vertical padding is in
    /// pixels here because vertical percentage padding comes out as zero on any box for now, a
    /// separate bug this test should not depend on.
    #[test]
    fn a_tables_percentage_padding_places_its_caption_and_grid() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        let html = r#"
            <html><head><style>
                body { margin: 0; font: 16px/20px monospace; }
                #cb { width: 400px; }
                table { border: 2px solid; padding: 10px 5%; border-spacing: 0; }
                td { padding: 0; width: 100px; }
                caption { height: 30px; }
            </style></head>
            <body><div id="cb"><table id="t1"><caption id="c1">cap</caption><tr><td id="d1">x</td></tr></table><div id="a1" style="height: 10px"></div><table id="t2"><caption id="c2" style="caption-side: bottom">cap</caption><tr><td id="d2">x</td></tr></table><div id="a2" style="height: 10px"></div></div></body></html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let ids = ["t1", "c1", "d1", "a1", "t2", "c2", "d2", "a2"]
            .map(|id| find_node_by_id_attr(&adapter.doc, root, id).expect(id));

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        let [t1, c1, d1, a1, t2, c2, d2, a2] = ids.map(|dom| {
            layout_tree
                .arena
                .values()
                .find(|el| el.dom_node_id == dom)
                .expect("element in the layout tree")
                .box_model
        });
        let (left, top) = (t1.margin_box.x, t1.margin_box.y);
        let near = |got: f64, want: f64, what: &str| assert!((got - want).abs() < 1.0, "{what}: {got}, want {want}");

        near(
            t1.border_box.width,
            144.0,
            "t1: 100px cell, 20px padding and 2px border a side",
        );
        near(c1.border_box.width, 144.0, "c1 spans t1's border box");
        near(c1.border_box.x - left, 0.0, "c1 left");
        near(c1.border_box.y - top, 0.0, "c1 top");
        near(t1.border_box.y - top, 30.0, "t1's border starts below its caption");
        near(t1.border_box.height, 44.0, "t1's border box");
        near(d1.border_box.x - left, 22.0, "d1 inside border and padding");
        near(d1.border_box.y - top, 42.0, "d1 below caption, border and padding");
        near(a1.border_box.y - top, 74.0, "a1 follows caption and table");

        near(t2.border_box.y - top, 84.0, "t2 top");
        near(t2.border_box.height, 44.0, "t2's border box");
        near(d2.border_box.y - top, 96.0, "d2 inside border and padding");
        near(c2.border_box.y - top, 128.0, "c2 below t2's border");
        near(c2.border_box.width, 144.0, "c2 spans t2's border box");
        near(a2.border_box.y - top, 158.0, "a2 follows table and caption");
    }

    /// A caption sits outside the table's border, above it or below it, and is as wide as the
    /// table's border box; the table's border box holds the grid alone. The numbers are
    /// Chromium's for the same page, where the table's own rect is the wrapper around both.
    #[test]
    fn a_caption_sits_outside_the_tables_border() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        let html = r#"
            <html><head><style>
                body { margin: 0; font: 16px/20px monospace; }
                table { border: 4px solid; padding: 3px; border-spacing: 2px; }
                td { padding: 0; width: 100px; }
                caption { height: 30px; }
            </style></head>
            <body><table id="t1"><caption id="c1">cap</caption><tr><td>x</td></tr></table><div id="a1" style="height: 10px"></div><table id="t2"><caption id="c2" style="caption-side: bottom">cap</caption><tr><td>x</td></tr></table><div id="a2" style="height: 10px"></div><table id="t3" style="border-collapse: collapse"><caption id="c3">cap</caption><tr><td style="border: 6px solid">x</td></tr></table><div id="a3" style="height: 10px"></div></body></html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let ids = ["t1", "c1", "a1", "t2", "c2", "a2", "t3", "c3", "a3"]
            .map(|id| find_node_by_id_attr(&adapter.doc, root, id).expect(id));

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        let [t1, c1, a1, t2, c2, a2, t3, c3, a3] = ids.map(|dom| {
            layout_tree
                .arena
                .values()
                .find(|el| el.dom_node_id == dom)
                .expect("element in the layout tree")
                .box_model
        });
        let top = t1.margin_box.y;
        let near = |got: f64, want: f64, what: &str| assert!((got - want).abs() < 1.0, "{what}: {got}, want {want}");

        // Separated, caption on top.
        near(c1.border_box.y - top, 0.0, "c1 top");
        near(c1.border_box.width, 118.0, "c1 spans the table's border box");
        near(t1.border_box.y - top, 30.0, "t1's border starts below its caption");
        near(t1.border_box.height, 38.0, "t1's border box is the grid alone");
        near(t1.border_box.width, 118.0, "t1 width");
        near(t1.margin_box.height, 68.0, "t1's margin box holds the caption too");
        near(a1.border_box.y - top, 68.0, "a1 follows caption and table");

        // Separated, caption at the bottom.
        near(t2.border_box.y - top, 78.0, "t2 top");
        near(t2.border_box.height, 38.0, "t2's border box is the grid alone");
        near(c2.border_box.y - top, 116.0, "c2 sits below t2's border");
        near(c2.border_box.width, 118.0, "c2 spans the table's border box");
        near(a2.border_box.y - top, 146.0, "a2 follows table and caption");

        // Collapsed, caption on top.
        near(c3.border_box.y - top, 156.0, "c3 top");
        // Chromium makes t3 112 wide; it comes out 6px narrower here, which is the collapsed
        // table's own width and nothing to do with the caption, so this checks the caption
        // against the table rather than against a number.
        near(
            c3.border_box.width,
            t3.border_box.width,
            "c3 spans the table's border box",
        );
        near(t3.border_box.y - top, 186.0, "t3's border starts below its caption");
        near(t3.border_box.height, 32.0, "t3's border box is the grid alone");
        near(a3.border_box.y - top, 218.0, "a3 follows caption and table");
    }

    /// A table whose height changes moves what follows it in its own column only. The column
    /// beside it stays put, and what comes after the row moves only as far as the row's bottom
    /// did - not at all when the other column is the taller one. Chromium lays this out the same
    /// way; the checks are relative to the table so they hold whichever way it resizes.
    #[test]
    fn a_growing_table_moves_only_its_own_column() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        let html = r#"
            <html><head><style>
                body { margin: 0; font: 16px/20px monospace; }
                .row { display: flex; align-items: flex-start; }
                .col { width: 200px; }
                table { border-spacing: 0; }
                td { padding: 0; }
                caption { height: 30px; }
            </style></head>
            <body>
                <div id="r1" class="row">
                    <div class="col"><div style="height: 50px"></div><div id="a1" style="height: 10px"></div></div>
                    <div class="col">
                        <table id="t1" style="height: 120px"><caption>cap</caption><tr><td>x</td></tr></table>
                        <div id="b1" style="height: 10px"></div>
                    </div>
                </div>
                <div id="below1" style="height: 10px"></div>
                <div id="r2" class="row">
                    <div class="col"><div style="height: 400px"></div><div id="a2" style="height: 10px"></div></div>
                    <div class="col">
                        <table id="t2" style="height: 120px"><caption>cap</caption><tr><td>x</td></tr></table>
                        <div id="b2" style="height: 10px"></div>
                    </div>
                </div>
                <div id="below2" style="height: 10px"></div>
            </body></html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let ids = ["r1", "a1", "t1", "b1", "below1", "r2", "a2", "t2", "b2", "below2"]
            .map(|id| find_node_by_id_attr(&adapter.doc, root, id).expect(id));

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        let [r1, a1, t1, b1, below1, r2, a2, t2, b2, below2] = ids.map(|dom| {
            layout_tree
                .arena
                .values()
                .find(|el| el.dom_node_id == dom)
                .expect("element in the layout tree")
                .box_model
                .border_box
        });
        let near = |got: f64, want: f64, what: &str| assert!((got - want).abs() < 1.0, "{what}: {got}, want {want}");

        let t1_bottom = t1.y + t1.height - r1.y;
        near(a1.y - r1.y, 50.0, "the column beside t1 does not move");
        near(b1.y - r1.y, t1_bottom, "the block under t1 follows it");
        near(
            below1.y - r1.y,
            (t1_bottom + 10.0).max(60.0),
            "the row ends at its taller column",
        );
        near(a2.y - r2.y, 400.0, "the column beside t2 does not move");
        near(b2.y, t2.y + t2.height, "the block under t2 follows it");
        near(below2.y - r2.y, 410.0, "the row keeps the height of its taller column");
    }

    /// `order` moves flex and grid items: lowest value first, document order between equal
    /// values, negative values allowed. Grid auto-placement fills cells in the same order. The
    /// container's children come out sorted too, which is the order they paint in.
    #[test]
    fn order_rearranges_flex_and_grid_items() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        let html = r#"
            <html><head><style>
                body { margin: 0; }
                #flex { display: flex; }
                #flex > div { width: 10px; height: 10px; }
                #grid { display: grid; grid-template-columns: 10px 10px 10px; }
                #grid > div { height: 10px; }
            </style></head>
            <body>
                <div id="flex">
                    <div id="f1" style="order: 2"></div>
                    <div id="f2"></div>
                    <div id="f3" style="order: -1"></div>
                    <div id="f4" style="order: 2"></div>
                    <div id="f5"></div>
                </div>
                <div id="grid">
                    <div id="g1" style="order: 1"></div>
                    <div id="g2"></div>
                    <div id="g3"></div>
                </div>
            </body></html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let ids = ["flex", "f1", "f2", "f3", "f4", "f5", "g1", "g2", "g3"]
            .map(|id| find_node_by_id_attr(&adapter.doc, root, id).expect(id));

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        let element = |dom| {
            layout_tree
                .arena
                .values()
                .find(|el| el.dom_node_id == dom)
                .expect("element in the layout tree")
        };
        let x = |dom| element(dom).box_model.border_box.x;
        let [flex, f1, f2, f3, f4, f5, g1, g2, g3] = ids;

        // -1, then the 0s, then the 2s, each run in document order.
        let flex_order = [f3, f2, f5, f1, f4];
        for (slot, dom) in flex_order.iter().enumerate() {
            assert_eq!(x(*dom), 10.0 * slot as f64, "flex item {slot}");
        }
        for (slot, dom) in [g2, g3, g1].iter().enumerate() {
            assert_eq!(x(*dom), 10.0 * slot as f64, "grid item {slot}");
        }

        let painted: Vec<_> = element(flex)
            .children
            .iter()
            .map(|child| layout_tree.arena[child].dom_node_id)
            .filter(|dom| flex_order.contains(dom))
            .collect();
        assert_eq!(painted, flex_order, "the container paints its items in order");
    }

    /// A table holding a nested table changes height in both table passes: once when it is laid
    /// out parents-first, and again when the second pass re-lays it after the nested table has
    /// grown. The block after it has to take both shifts and still start at its bottom.
    #[test]
    fn a_table_resized_in_both_passes_pushes_what_follows_by_both() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        let html = r#"
            <html><body style="margin:0">
                <table id="outer"><tr><td>
                    <table><tr><td style="height: 100px">x</td><td style="height: 300px">y</td></tr></table>
                </td></tr></table>
                <div id="after">after</div>
            </body></html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let outer_dom = find_node_by_id_attr(&adapter.doc, root, "outer").expect("#outer");
        let after_dom = find_node_by_id_attr(&adapter.doc, root, "after").expect("#after");

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        let border_box = |dom| {
            layout_tree
                .arena
                .values()
                .find(|el| el.dom_node_id == dom)
                .expect("element in the layout tree")
                .box_model
                .border_box
        };
        let outer = border_box(outer_dom);
        let after = border_box(after_dom);

        assert!(
            outer.height >= 300.0,
            "outer table did not grow around its nested tables: {outer:?}"
        );
        assert!(
            (after.y - (outer.y + outer.height)).abs() < 1.0,
            "#after at y={} should start at the outer table's bottom {}",
            after.y,
            outer.y + outer.height
        );
    }

    /// A custom property registered with `@property` holds its `initial-value` wherever nothing
    /// declares it, so a `var()` of it substitutes that instead of taking the fallback, and one
    /// registered with `inherits: false` starts over on every element. Tailwind v4 reads its
    /// `--tw-*` properties this way, with no fallback. Every expectation is Chromium's.
    #[test]
    fn registered_custom_properties_take_their_initial_value() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::{BorderStyle, Color, LengthPercentageAuto};

        let html = r#"
            <html><head><style>
                @property --w { syntax: "<length>"; inherits: false; initial-value: 20px; }
                @property --c { syntax: "*"; inherits: true; initial-value: rgb(0, 128, 0); }
                @property --none { syntax: "*"; inherits: false; }
                @property --bad { syntax: "*"; initial-value: 9px; }
                @property --twice { syntax: "*"; inherits: false; initial-value: 1px; }
                @property --twice { syntax: "*"; inherits: false; initial-value: 45px; }
                @media (max-width: 1px) { @property --m { syntax: "*"; inherits: false; initial-value: 1px; } }
                @property --tw-border-style { syntax: "*"; inherits: false; initial-value: solid; }
                body { margin: 0; }
                div { width: var(--w); }
                p { color: var(--c); }
                #parent { --w: 50px; --c: rgb(0, 0, 255); }
                #own { --w: 5px; }
                #inh { --w: inherit; }
                #init { --w: initial; }
                #unset { --w: unset; }
                #none { width: var(--none, 33px); }
                #bad { width: var(--bad, 11px); }
                #twice { width: var(--twice); }
                #media { width: var(--m, 12px); }
                #tw { border-width: 2px; border-style: var(--tw-border-style); }
            </style></head>
            <body><div id="root"></div><p id="green">x</p>
            <section id="parent"><div id="kid"></div><div id="inh"></div><div id="init"></div>
              <div id="unset"></div><p id="blue">x</p></section>
            <div id="own"></div><div id="none"></div><div id="bad"></div><div id="twice"></div>
            <div id="media"></div><div id="tw"></div></body></html>
        "#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let node = |id: &str| find_node_by_id_attr(&adapter.doc, root, id).unwrap_or_else(|| panic!("#{id}"));
        let width = |id: &str| adapter.computed_style(node(id)).size.width;
        let px = LengthPercentageAuto::Px;

        assert_eq!(width("root"), px(20.0), "nothing declares it: the initial value");
        assert_eq!(width("own"), px(5.0), "a declaration still wins");
        assert_eq!(width("kid"), px(20.0), "inherits: false - not the parent's 50px");
        assert_eq!(width("inh"), px(50.0), "inherit takes the parent's even so");
        assert_eq!(width("init"), px(20.0), "initial is the initial-value");
        assert_eq!(width("unset"), px(20.0), "unset on a non-inherited property is initial");
        let color = |id: &str| adapter.computed_style(node(id)).inherited.color;
        assert_eq!(
            color("green"),
            Color::rgba(0, 128, 0, 255),
            "inherits: true, from the root"
        );
        assert_eq!(
            color("blue"),
            Color::rgba(0, 0, 255, 255),
            "inherits: true, from the parent"
        );
        assert_eq!(width("none"), px(33.0), "no initial-value: the fallback");
        assert_eq!(width("bad"), px(11.0), "a rule without inherits registers nothing");
        assert_eq!(width("twice"), px(45.0), "the later rule wins");
        assert_eq!(
            width("media"),
            px(12.0),
            "a rule under a failing @media registers nothing"
        );
        let style = adapter.computed_style(node("tw"));
        assert_eq!(style.border.top_style, BorderStyle::Solid, "Tailwind's border utility");
    }

    /// A custom property computes to its value with `var()` and `attr()` substituted, on the
    /// element that declares it, and that computed value is what its children inherit
    /// (css-variables-2 §2, css-values-5 §7.5). A child that overrides `--theme` does not change
    /// what an inherited `--x: var(--theme)` already said. Every expectation is Chromium's.
    #[test]
    fn custom_properties_inherit_their_substituted_value() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::LengthPercentageAuto;

        let html = r#"
            <html><head><style>
                @property --local { syntax: "*"; inherits: false; initial-value: 1px; }
                body { margin: 0; }
                #plain { --theme: 10px; --x: var(--theme); }
                #plain > div { --theme: 30px; width: var(--x); }
                #registered { --theme: 40px; --local: var(--theme); }
                #registered > div { --theme: 60px; --local: inherit; width: var(--local); }
                #attr { --w: attr(data-w px); }
                #attr > div { width: var(--w); }
                #empty { --e: attr(data-missing px,); width: var(--e, 5px); }
                #same { --t: 7px; --y: var(--t); width: var(--y); }
                #initial { --a: initial; --b: var(--a, 8px); width: var(--b); }
                #cycle { --p: var(--q); --q: var(--p); }
                #cycle > div { --p: 1px; --q: 2px; width: var(--r, 9px); --r: var(--p); }
            </style></head>
            <body>
              <section id="plain"><div id="plain-kid"></div></section>
              <section id="registered"><div id="registered-kid"></div></section>
              <section id="attr" data-w="15"><div id="attr-kid" data-w="99"></div></section>
              <div id="same"></div><div id="initial"></div><div id="empty"></div>
              <section id="cycle"><div id="cycle-kid"></div></section>
            </body></html>
        "#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let node = |id: &str| find_node_by_id_attr(&adapter.doc, root, id).unwrap_or_else(|| panic!("#{id}"));
        let width = |id: &str| adapter.computed_style(node(id)).size.width;
        let px = LengthPercentageAuto::Px;

        assert_eq!(width("plain-kid"), px(10.0), "the parent's --theme, not the child's");
        assert_eq!(width("registered-kid"), px(40.0), "inherit copies the computed value");
        assert_eq!(width("attr-kid"), px(15.0), "attr() reads the declaring element");
        assert_eq!(width("same"), px(7.0), "a sibling declaration on the same element");
        // An empty fallback is a value: --e is empty, not invalid, so var() does not fall back
        // and `width:` with nothing in it is invalid at computed-value time.
        assert_eq!(
            width("empty"),
            LengthPercentageAuto::Auto,
            "an empty attr() fallback is not the guaranteed-invalid value"
        );
        assert_eq!(width("initial"), px(8.0), "initial on the same element: the fallback");
        assert_eq!(
            width("cycle-kid"),
            px(1.0),
            "the child's own values, not the parent's cycle"
        );
    }

    /// A declaration whose substitution fails is invalid at computed-value time, not at parse
    /// time (css-variables-1 §3.1): it still wins the cascade, and then computes as `unset`. An
    /// earlier rule does not show through it. Every expectation is Chromium's for the same page.
    #[test]
    fn a_declaration_invalid_at_computed_value_time_is_unset() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::{Color, FontStyle, LengthPercentageAuto};

        let html = r#"
            <html><head><style>
                body { margin: 0; }
                div { width: 10px; margin: 5px; }
                p { color: rgb(0, 0, 255); }
                #w { width: var(--nope); }
                #g { --col: red; width: var(--col); }
                #m { margin: var(--nope); }
                #l { width: var(--nope); }
                div#l { width: 30px; }
                #c { color: var(--nope); }
                #cp { color: rgb(0, 128, 0); }
                #fp { font-size: 20px; font-style: italic; }
                #f { font-size: 30px; font: var(--nope); }
            </style></head>
            <body><div id="w"></div><div id="g"></div><div id="m"></div><div id="l"></div>
            <section id="cp"><p id="c">x</p></section><section id="fp"><p id="f">x</p></section></body></html>
        "#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let node = |id: &str| find_node_by_id_attr(&adapter.doc, root, id).unwrap_or_else(|| panic!("#{id}"));

        // Not inherited: `unset` is `initial`, so the earlier 10px goes.
        assert_eq!(
            adapter.computed_style(node("w")).size.width,
            LengthPercentageAuto::Auto,
            "#w"
        );
        // Substituting fine but to something the grammar rejects is the same failure.
        assert_eq!(
            adapter.computed_style(node("g")).size.width,
            LengthPercentageAuto::Auto,
            "#g"
        );
        // A shorthand unsets every longhand.
        let style = adapter.computed_style(node("m"));
        let margin = &style.margin;
        assert_eq!(margin.top, LengthPercentageAuto::Px(0.0), "#m top");
        assert_eq!(margin.left, LengthPercentageAuto::Px(0.0), "#m left");
        // It only matters when it wins: a more specific valid declaration still does.
        assert_eq!(
            adapter.computed_style(node("l")).size.width,
            LengthPercentageAuto::Px(30.0),
            "#l"
        );
        // Inherited: `unset` is `inherit`, so the parent's green, not the `p` rule's blue.
        assert_eq!(
            adapter.computed_style(node("c")).inherited.color,
            Color::rgba(0, 128, 0, 255),
            "#c"
        );
        // A shorthand whose longhands inherit: each of them inherits, rather than going back
        // to its initial value.
        let style = adapter.computed_style(node("f"));
        assert_eq!(style.inherited.font_size, 20.0, "#f font-size");
        assert_eq!(style.inherited.font_style, FontStyle::Italic, "#f font-style");
    }

    /// The same `unset` on the paths the test above leaves out: the `style` attribute, an
    /// `!important` declaration (it keeps its importance, so the later 40px loses to it), a
    /// keyword property, a `var()` cycle, and a custom property that inherits the
    /// guaranteed-invalid value. Each would show the earlier rule if the declaration were dropped.
    #[test]
    fn invalid_at_computed_value_time_is_unset_on_every_path() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_interface::style::{Color, Display, LengthPercentageAuto};
        let html = r#"
            <html><head><style>
                body { margin: 0; }
                div { width: 10px; display: flex; }
                #imp { width: var(--nope) !important; }
                #imp { width: 40px; }
                #d { display: var(--nope); }
                #cyc { --a: var(--b); --b: var(--a); width: var(--a); }
                #par { --x: var(--nope); color: rgb(0, 128, 0); }
                #kid { color: var(--x); }
                p { color: rgb(0, 0, 255); }
            </style></head>
            <body><div id="s" style="width: var(--nope)"></div><div id="imp"></div><div id="d"></div>
            <div id="cyc"></div><section id="par"><p id="kid">x</p></section></body></html>
        "#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let node = |id: &str| find_node_by_id_attr(&adapter.doc, root, id).unwrap_or_else(|| panic!("#{id}"));
        assert_eq!(
            adapter.computed_style(node("s")).size.width,
            LengthPercentageAuto::Auto,
            "#s"
        );
        assert_eq!(
            adapter.computed_style(node("imp")).size.width,
            LengthPercentageAuto::Auto,
            "#imp"
        );
        assert_eq!(
            adapter.computed_style(node("d")).box_group.display,
            Display::Inline,
            "#d"
        );
        assert_eq!(
            adapter.computed_style(node("cyc")).size.width,
            LengthPercentageAuto::Auto,
            "#cyc"
        );
        assert_eq!(
            adapter.computed_style(node("kid")).inherited.color,
            Color::rgba(0, 128, 0, 255),
            "#kid"
        );
    }

    /// An empty `var()` fallback and an empty custom property both substitute to nothing and
    /// leave the rest of the declaration standing. The widths are Chromium's for the same page.
    #[test]
    fn an_empty_var_substitutes_to_nothing() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        let html = r#"
            <html><head><style>
                body { margin: 0; }
                div { width: 10px; height: 1px; }
                #a { width: 50px var(--nope,); }
                #b { width: var(--nope,) 60px; }
                #d { --empty:; width: 70px var(--empty); }
                #e { --empty:; width: var(--empty, 80px) 90px; }
                #f { width: var(--nope, var(--nope2,)) 40px; }
            </style></head>
            <body><div id="a"></div><div id="b"></div><div id="d"></div><div id="e"></div><div id="f"></div></body></html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let ids = ["a", "b", "d", "e", "f"].map(|id| find_node_by_id_attr(&adapter.doc, root, id).expect(id));

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        let widths = ids.map(|dom| {
            layout_tree
                .arena
                .values()
                .find(|el| el.dom_node_id == dom)
                .expect("element in the layout tree")
                .box_model
                .border_box
                .width
        });
        assert_eq!(widths, [50.0, 60.0, 70.0, 90.0, 40.0]);
    }

    /// A table's `height` is a minimum its rows grow into, and what follows the table starts
    /// below that height, not below the rows' content. Chromium gives the auto row all 280px
    /// of extra here and leaves the row whose cell has a height of its own alone.
    #[test]
    fn a_tables_height_stretches_its_rows() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        let html = r#"
            <html><head><style>
                table { border-spacing: 0; }
                td { padding: 0; line-height: 10px; }
            </style></head>
            <body style="margin:0">
                <table id="t" style="height: 300px">
                    <tr><td id="a">a</td></tr>
                    <tr><td id="b" style="height: 20px">b</td></tr>
                </table>
                <div id="after">after</div>
            </body></html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let ids = ["t", "a", "b", "after"].map(|id| find_node_by_id_attr(&adapter.doc, root, id).expect(id));

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        let [table, a, b, after] = ids.map(|dom| {
            layout_tree
                .arena
                .values()
                .find(|el| el.dom_node_id == dom)
                .expect("element in the layout tree")
                .box_model
                .border_box
        });

        assert!((table.height - 300.0).abs() < 1.0, "table height {}", table.height);
        assert!(
            (b.height - 20.0).abs() < 1.0,
            "the fixed row's cell stays 20px: {}",
            b.height
        );
        assert!(
            (a.height - 280.0).abs() < 1.0,
            "the auto row's cell takes the rest: {}",
            a.height
        );
        assert!(
            (after.y - (table.y + table.height)).abs() < 1.0,
            "#after at y={} should start at the table's bottom {}",
            after.y,
            table.y + table.height
        );
    }

    /// Indentation, a comment and a hidden input between the rows generate no boxes, so they
    /// must not become anonymous rows: the table is exactly its two 20px rows.
    #[test]
    fn whitespace_comments_and_hidden_elements_between_rows_make_no_rows() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        let html = r#"
            <html><head><style>
                table { border-spacing: 0; }
                td { padding: 0; height: 20px; line-height: 10px; }
            </style></head>
            <body style="margin:0">
                <table id="t">
                    <!-- first -->
                    <tr><td>a</td></tr>
                    <input type="hidden" name="x" value="y">
                    <tr><td>b</td></tr>
                </table>
            </body></html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let table_dom = find_node_by_id_attr(&adapter.doc, root, "t").expect("#t");

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        let table = layout_tree
            .arena
            .values()
            .find(|el| el.dom_node_id == table_dom)
            .expect("#t in the layout tree")
            .box_model
            .border_box;
        assert!(
            (table.height - 40.0).abs() < 1.0,
            "table height {} should be its two 20px rows",
            table.height
        );
    }

    #[test]
    fn opposing_insets_stretch_across_the_containing_block() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        // 300px positioned ancestor, 100px static wrapper in between - CodeRabbit's example.
        let html = r#"
            <html><head><style>
                #cb { position: relative; margin-left: 40px; width: 300px; height: 200px; }
                #wrap { width: 100px; }
                #target { position: absolute; left: 0; right: 0; height: 10px; }
            </style></head>
            <body style="margin:0">
                <div id="cb"><div id="wrap"><div id="target"></div></div></div>
            </body></html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let target_dom = find_node_by_id_attr(&adapter.doc, root, "target").expect("#target");

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        let mb = layout_tree
            .arena
            .values()
            .find(|el| el.dom_node_id == target_dom)
            .expect("#target in the layout tree")
            .box_model
            .margin_box;

        assert!(
            (mb.width - 300.0).abs() < 1.0,
            "expected the box to span the 300px containing block, got width {} (the 100px wrapper?)",
            mb.width
        );
        assert!(
            (mb.x - 40.0).abs() < 1.0,
            "expected x ~40 (the containing block's left edge), got {}",
            mb.x
        );
    }

    /// The common shape - an absolute child directly inside its positioned ancestor - must still
    /// come out right, and is the case the second pass deliberately skips.
    #[test]
    fn opposing_insets_with_the_parent_as_containing_block() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        let html = r#"
            <html><head><style>
                #cb { position: relative; margin-left: 40px; width: 300px; height: 200px; }
                #target { position: absolute; left: 0; right: 0; height: 10px; }
            </style></head>
            <body style="margin:0"><div id="cb"><div id="target"></div></div></body></html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let target_dom = find_node_by_id_attr(&adapter.doc, root, "target").expect("#target");

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        let mb = layout_tree
            .arena
            .values()
            .find(|el| el.dom_node_id == target_dom)
            .expect("#target in the layout tree")
            .box_model
            .margin_box;
        assert!((mb.width - 300.0).abs() < 1.0, "expected width ~300, got {}", mb.width);
        assert!((mb.x - 40.0).abs() < 1.0, "expected x ~40, got {}", mb.x);
    }

    /// The initial containing block sits at the canvas origin, not inside the root's padding.
    ///
    /// It used to be anchored on the root element's *content* box, so any padding on the root
    /// pushed it inwards and `top: 0; left: 0` on an unanchored absolute box - or on anything
    /// `fixed` - missed the corner by exactly that padding.
    #[test]
    fn initial_containing_block_is_anchored_at_the_origin() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        // Padding on the root, and no positioned ancestor above `#pinned`.
        let html = r#"
            <html><head><style>
                html { padding: 20px; }
                #pinned { position: absolute; left: 0; top: 0; width: 50px; height: 10px; }
            </style></head>
            <body style="margin:0"><div id="pinned"></div></body></html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let pinned_dom = find_node_by_id_attr(&adapter.doc, root, "pinned").expect("#pinned");

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        let pinned = layout_tree
            .arena
            .values()
            .find(|el| el.dom_node_id == pinned_dom)
            .expect("#pinned in the layout tree");
        let mb = pinned.box_model.margin_box;
        assert!(
            mb.x.abs() < 0.5 && mb.y.abs() < 0.5,
            "`top: 0; left: 0` with no positioned ancestor should reach the canvas corner, got ({}, {})",
            mb.x,
            mb.y
        );
    }

    /// A font-relative inset must place the box, not be discarded as `auto`.
    ///
    /// The converter feeding taffy resolves `em`/`rem`, but the absolute-positioning pass read
    /// the raw value and matched only `px` and `%`. A box whose only specified side was an `em`
    /// inset was therefore treated as `auto` on that axis and left wherever taffy had put it,
    /// rather than placed against its containing block.
    #[test]
    fn font_relative_insets_are_honoured() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        /// x of `#target`'s margin box, laid out at 800x600.
        fn target_x(html: &str) -> f64 {
            let mut doc = html_compile::<Config>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
            let root = adapter.doc.root();
            let target_dom = find_node_by_id_attr(&adapter.doc, root, "target").expect("#target");

            let mut render_tree = RenderTree::new(Arc::new(adapter));
            render_tree.parse().expect("render tree");
            let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);
            layout_tree
                .arena
                .values()
                .find(|el| el.dom_node_id == target_dom)
                .expect("#target in the layout tree")
                .box_model
                .margin_box
                .x
        }

        // The static `#wrap` in between is what makes this observable: taffy places an absolute
        // child against its *immediate parent*, so it puts `#target` at 150 + 64, while CSS
        // measures from `#cb` and wants 100 + 64. Dropping the inset left taffy's answer standing.
        // Without the wrapper the two agree and the bug hides.
        // 4em at the default 16px font size; `left: 64px` is the same distance spelled in px.
        let page = |left: &str| {
            format!(
                r#"<html><head><style>
                    #cb {{ position: relative; margin-left: 100px; width: 400px; height: 200px; }}
                    #wrap {{ margin-left: 50px; }}
                    #target {{ position: absolute; left: {left}; width: 50px; height: 10px; }}
                </style></head>
                <body style="margin:0">
                    <div id="cb"><div id="wrap"><div id="target"></div></div></div>
                </body></html>"#
            )
        };

        let em_x = target_x(&page("4em"));
        let px_x = target_x(&page("64px"));
        assert!(
            (em_x - px_x).abs() < 0.5,
            "`left: 4em` should place identically to `left: 64px`, got {em_x} vs {px_x}"
        );
        assert!(
            (em_x - 164.0).abs() < 1.0,
            "expected x ~164 (containing block at 100px + 4em), got {em_x}"
        );
    }

    /// With no viewport, the initial containing block comes from the root's settled size.
    ///
    /// `root_dimension` is zero until the layout pass publishes it, and that used to happen
    /// *after* the absolute-positioning pass ran - so the fallback containing block was 0x0,
    /// percentage insets resolved to zero and `right`/`bottom` placed boxes at negative offsets.
    #[test]
    fn absolute_placement_without_a_viewport_uses_the_root_size() {
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        // No positioned ancestor anywhere, so `#pinned` measures against the *initial*
        // containing block - the fallback this test is about. The in-flow sibling is what gives
        // the root a width to fall back to; without a viewport its size is content-driven.
        let html = r#"
            <html><head><style>
                #pinned { position: absolute; right: 0; top: 0; width: 50px; height: 10px; }
            </style></head>
            <body style="margin:0">
                <div style="width:400px;height:20px"></div>
                <div id="pinned"></div>
            </body></html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let pinned_dom = find_node_by_id_attr(&adapter.doc, root, "pinned").expect("#pinned");

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        // No viewport: the initial containing block has to fall back to the root's own size.
        let layout_tree = TaffyLayouter::new().layout(render_tree, None, 1.0);

        assert!(
            layout_tree.root_dimension.width > 0.0,
            "the root's settled size must be published before it is used"
        );

        let pinned = layout_tree
            .arena
            .values()
            .find(|el| el.dom_node_id == pinned_dom)
            .expect("#pinned in the layout tree");
        // `right: 0` puts the box's right edge on the containing block's right edge, so its
        // left edge lands at (containing block width - 50). With the zero fallback that came out
        // at -50: flush against nothing, off the left of the canvas.
        let expected = layout_tree.root_dimension.width - 50.0;
        assert!(
            pinned.box_model.margin_box.x >= 0.0,
            "right-edge placement produced a negative offset: x = {}",
            pinned.box_model.margin_box.x
        );
        assert!(
            (pinned.box_model.margin_box.x - expected).abs() < 1.0,
            "expected x ~{expected} (root width {} minus the 50px box), got {}",
            layout_tree.root_dimension.width,
            pinned.box_model.margin_box.x
        );
    }

    /// The page size after laying `html` out in an 800x600 window.
    fn page_size(html: &str) -> crate::common::geo::Dimension {
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        TaffyLayouter::new()
            .layout(render_tree, Some(crate::common::geo::Dimension::new(800.0, 600.0)), 1.0)
            .root_dimension
    }

    /// A root one window tall (`height: 100%`, for a background that fills the window) with a
    /// taller body: the page is the body's height, not the window's. It was the window's, so on
    /// a phone the bottom of gosub://home could not be scrolled to or drawn.
    #[test]
    fn content_overflowing_a_window_tall_root_is_still_the_page() {
        let size = page_size(
            r#"<html style="height:100%"><body style="margin:0;min-height:100%">
                <div style="height:1500px"></div>
            </body></html>"#,
        );
        assert!((size.height - 1500.0).abs() < 1.0, "page height {}", size.height);
    }

    /// Wider than the window is as much the page as taller.
    #[test]
    fn content_overflowing_sideways_widens_the_page() {
        let size =
            page_size(r#"<html><body style="margin:0"><div style="width:2000px;height:10px"></div></body></html>"#);
        assert!((size.width - 2000.0).abs() < 1.0, "page width {}", size.width);
    }

    /// `overflow: hidden` on the root goes to the window, which then does not scroll: the page
    /// stays the root's box.
    #[test]
    fn a_root_that_clips_keeps_the_page_to_its_box() {
        for html in [
            r#"<html style="height:100%;overflow:hidden"><body style="margin:0"><div style="height:1500px"></div></body></html>"#,
            r#"<html style="height:100%"><body style="margin:0;overflow:hidden"><div style="height:1500px"></div></body></html>"#,
        ] {
            let size = page_size(html);
            assert!(
                (size.height - 600.0).abs() < 1.0,
                "page height {} for {html}",
                size.height
            );
        }
    }

    /// A box that clips adds its own box to the page and nothing it hides; a fixed box sits in
    /// the window and adds nothing.
    #[test]
    fn clipped_and_fixed_content_does_not_grow_the_page() {
        let size = page_size(
            r#"<html style="height:100%"><body style="margin:0">
                <div style="height:900px;overflow:hidden"><div style="height:3000px"></div></div>
                <div style="position:fixed;top:0;left:0;width:10px;height:5000px"></div>
            </body></html>"#,
        );
        assert!((size.height - 900.0).abs() < 1.0, "page height {}", size.height);
    }

    /// A box with no width adds no area of its own, however far down it sits.
    #[test]
    fn a_box_without_area_does_not_grow_the_page() {
        let size = page_size(
            r#"<html style="height:100%"><body style="margin:0">
                <div style="position:absolute;top:5000px;width:0;height:10px"></div>
            </body></html>"#,
        );
        assert!((size.height - 600.0).abs() < 1.0, "page height {}", size.height);
    }

    /// A translated box is on the page where the transform puts it, not where it was laid out.
    #[test]
    fn a_translated_box_grows_the_page_where_it_lands() {
        let size = page_size(
            r#"<html><body style="margin:0">
                <div style="height:100px;transform:translateY(3000px)"></div>
            </body></html>"#,
        );
        assert!((size.height - 3100.0).abs() < 1.0, "page height {}", size.height);
    }

    /// A scaled or rotated box grows the page by where it shows: the bounding box of its corners.
    #[test]
    fn a_scaled_or_rotated_box_grows_the_page_where_it_shows() {
        for (transform, height) in [("scale(10)", 1000.0), ("rotate(90deg)", 800.0)] {
            let size = page_size(&format!(
                r#"<html><body style="margin:0">
                    <div style="width:800px;height:100px;transform-origin:0 0;transform:{transform}"></div>
                </body></html>"#
            ));
            assert!(
                (size.height - height).abs() < 1.0,
                "{transform}: page height {}",
                size.height
            );
        }
    }

    /// A box that clips one axis clips its subtree on that axis in its own coordinates: turned a
    /// quarter, `overflow-x: clip` cuts what would reach down the page, and `overflow-y: clip`
    /// lets a wide child reach down it.
    #[test]
    fn a_one_axis_clip_turns_with_its_box() {
        let size = |overflow: &str| {
            page_size(&format!(
                r#"<html><body style="margin:0">
                    <div style="width:100px;height:100px;{overflow};transform:rotate(90deg)">
                        <div style="width:3000px;height:10px"></div>
                    </div>
                </body></html>"#
            ))
        };
        let clip_x = size("overflow-x:clip");
        assert!((clip_x.height - 100.0).abs() < 1.0, "overflow-x: clip -> {clip_x:?}");
        let clip_y = size("overflow-y:clip");
        assert!(clip_y.height > 2000.0, "overflow-y: clip -> {clip_y:?}");
        let none = size("overflow:visible");
        assert!(none.height > 2000.0, "no clip -> {none:?}");
    }

    /// A box wholly past a one-axis clip reaches the clip's edge on that axis and no further, and
    /// still counts on the other axis; turned or moved with its clip, the same in the clip's
    /// coordinates.
    #[test]
    fn a_box_past_a_one_axis_clip_stops_at_its_edge() {
        let rows = [
            (
                r#"<div style="width:100px;height:100px;overflow-y:clip"><div style="height:5000px"></div><div style="width:10px;height:10px"></div></div>"#,
                (800.0, 100.0),
            ),
            (
                r#"<div style="width:100px;overflow-x:clip"><div style="margin-left:2000px;width:50px;height:50px"></div></div>"#,
                (800.0, 50.0),
            ),
            (
                r#"<div style="width:100px;overflow-x:clip"><div style="margin-left:2000px;width:50px;height:3000px"></div></div>"#,
                (800.0, 3000.0),
            ),
            (
                r#"<div style="width:100px;height:50px;overflow-x:clip;position:relative"><div style="position:absolute;left:3000px;top:0;width:50px;height:50px"></div></div>"#,
                (800.0, 50.0),
            ),
            (
                r#"<div style="width:100px;height:100px;overflow-x:clip"><div style="height:50px;overflow-y:clip"><div style="margin-left:2000px;margin-top:4000px;width:50px;height:50px"></div></div></div>"#,
                (800.0, 4100.0),
            ),
            (
                r#"<div style="margin-left:1500px;width:100px;overflow-x:clip"><div style="margin-left:2000px;width:50px;height:50px"></div></div>"#,
                (1600.0, 50.0),
            ),
            (
                r#"<div style="width:0;height:10px;overflow-x:clip;position:relative"><div style="position:absolute;top:3000px;width:10px;height:10px"></div></div>"#,
                (800.0, 3010.0),
            ),
            // A clipping box with no area adds nothing itself, nor does its clip's edge.
            (
                r#"<div style="margin-left:2000px;width:0;overflow-x:clip"><div style="width:100px;height:50px"></div></div>"#,
                (800.0, 50.0),
            ),
            (
                r#"<div style="margin-left:2000px;width:100px;height:0;overflow-x:clip"><div style="margin-left:3000px;width:50px;height:50px"></div></div>"#,
                (800.0, 50.0),
            ),
            (
                r#"<div style="position:absolute;left:2000px;top:0;width:0;height:10px;overflow-x:clip"><div style="width:100px;height:50px"></div></div>"#,
                (800.0, 50.0),
            ),
            (
                r#"<div style="position:absolute;top:3000px;left:0;width:100px;height:0;overflow-y:clip"><div style="width:50px;height:50px"></div></div>"#,
                (800.0, 0.0),
            ),
            (
                r#"<div style="position:absolute;left:1000px;top:0;width:0;overflow-x:clip"><div style="width:300px;height:2000px"></div></div>"#,
                (800.0, 2000.0),
            ),
            // What it does not clip off still counts: the child shows at x 2000..2100. Base took
            // nothing on the clipped axis and gave 800 x 50.
            (
                r#"<div style="margin-left:2000px;width:100px;height:0;overflow-x:clip"><div style="height:50px"></div></div>"#,
                (2100.0, 50.0),
            ),
            (
                r#"<div style="width:100px;height:100px;overflow-x:clip;transform:rotate(90deg)"><div style="margin-left:2000px;width:50px;height:50px"></div></div>"#,
                (800.0, 100.0),
            ),
            (
                r#"<div style="width:100px;height:100px;overflow-x:clip;transform:translateX(10px)"><div style="margin-left:2000px;width:50px;height:50px"></div></div>"#,
                (800.0, 100.0),
            ),
            // The wide child below the clip reaches along the clip, which the turn stands upright.
            (
                r#"<div style="width:100px;height:100px;overflow-y:clip;transform:rotate(90deg)"><div style="height:200px"></div><div style="width:3000px;height:10px"></div></div>"#,
                (800.0, 3000.0),
            ),
        ];
        for (body, (width, height)) in rows {
            let size = page_size(&format!(r#"<html><body style="margin:0">{body}</body></html>"#));
            assert!(
                (size.width - width).abs() < 1.0 && (size.height - height).abs() < 1.0,
                "{body}: {size:?}"
            );
        }
    }

    /// The root's own transform moves the page.
    #[test]
    fn a_transformed_root_moves_the_page() {
        let size = page_size(
            r#"<html style="height:1000px;transform:translateY(300px)"><body style="margin:0;height:100px"></body></html>"#,
        );
        assert!((size.height - 1300.0).abs() < 1.0, "page height {}", size.height);
    }

    /// Two turns that cancel out leave the box where it was: the page is not grown by the
    /// bounding box of a bounding box.
    #[test]
    fn nested_turns_that_cancel_grow_the_page_by_the_box() {
        // Turned -45deg about (1050, 50), then 45deg about (1050, 0): moved by (-35.36, -14.64).
        let size = page_size(
            r#"<html><body style="margin:0">
                <div style="margin-left:1000px;width:100px;height:0;transform:rotate(45deg)">
                    <div style="width:100px;height:100px;transform:rotate(-45deg)"></div>
                </div>
            </body></html>"#,
        );
        assert!((size.width - 1064.64).abs() < 1.0, "page width {}", size.width);
    }

    /// A collapsed table is one box laid out as two elements (its grid and its border overlay):
    /// its transform counts once.
    #[test]
    fn a_transformed_collapsed_table_grows_the_page_once() {
        let size = page_size(
            r#"<html><body style="margin:0">
                <table style="border-collapse:collapse;transform:scale(2);transform-origin:0 0">
                    <tr><td style="height:100px;padding:0">x</td></tr>
                </table>
            </body></html>"#,
        );
        assert!((size.height - 200.0).abs() < 1.0, "page height {}", size.height);
    }

    /// A box that clips on one axis clips only that one: under `overflow-x: clip` a tall child
    /// still makes the page taller, though not wider.
    #[test]
    fn a_box_clipping_sideways_lets_its_content_grow_the_page_down() {
        let size = page_size(
            r#"<html><body style="margin:0">
                <div style="overflow-x:clip;height:100px">
                    <div style="width:2000px;height:3000px"></div>
                </div>
            </body></html>"#,
        );
        assert!((size.height - 3000.0).abs() < 1.0, "page height {}", size.height);
        assert!((size.width - 800.0).abs() < 1.0, "page width {}", size.width);
    }

    /// A root that scrolls (`auto`, `scroll`) passes that to the window, which scrolls over
    /// all of the page. So does a body that hides only sideways - `overflow-x: hidden` is
    /// everywhere - and the body itself then clips nothing: the page is still as tall as it is.
    #[test]
    fn a_root_that_scrolls_keeps_the_whole_page() {
        for html in [
            r#"<html style="height:100%;overflow:auto"><body style="margin:0"><div style="height:1500px"></div></body></html>"#,
            r#"<html style="height:100%;overflow:scroll"><body style="margin:0"><div style="height:1500px"></div></body></html>"#,
            r#"<html style="height:100%"><body style="margin:0;height:100%;overflow-x:hidden"><div style="height:1500px"></div></body></html>"#,
        ] {
            let size = page_size(html);
            assert!(
                (size.height - 1500.0).abs() < 1.0,
                "page height {} for {html}",
                size.height
            );
        }
    }

    /// A promoted layer that lies entirely below the page box must get no tiles, not a panic.
    ///
    /// The layer's tile range was clamped to the page grid at its end only, so a layer whose
    /// top sat past the last row started after its clamped end. `end - start` then wrapped in
    /// release builds and `Vec::with_capacity` aborted the tab worker with `capacity overflow`
    /// (theregister.com, GOS-135). The page extent follows clipping, so content pushed down
    /// inside an `overflow: hidden` box stays out of it while its own box keeps its offset.
    #[test]
    fn a_layer_below_the_page_box_gets_no_tiles() {
        use crate::common::geo::Dimension;
        use crate::layering::layer::LayerList;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;
        use crate::tiler::TileList;

        let html = r#"
            <html><head><style>
                #clip { overflow: hidden; height: 100px; }
                #sunk { opacity: 0.5; position: relative; top: 5000px; height: 100px; background-color: #ff0000; }
            </style></head>
            <body style="margin:0"><div id="clip"><div id="sunk"></div></div></body></html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let sunk_dom = find_node_by_id_attr(&adapter.doc, root, "sunk").expect("#sunk");

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        // Confirm the setup really does put the element past the page's last tile row - if a
        // layout change ever stops reproducing that, this test should say so rather than pass
        // hollowly.
        let sunk = layout_tree
            .arena
            .iter()
            .find(|(_, el)| el.dom_node_id == sunk_dom)
            .map(|(id, el)| (*id, el.box_model))
            .expect("#sunk in the layout tree");
        let page_h = layout_tree.root_dimension.height;
        assert!(
            sunk.1.border_box.y > (page_h / 256.0).ceil() * 256.0,
            "#sunk should start below the page's last tile row (page height {page_h}, #sunk at {})",
            sunk.1.border_box.y
        );

        let layer_list = LayerList::new(Arc::new(layout_tree));
        assert!(
            layer_list.layer_ids.read().len() > 1,
            "the div should have been promoted to its own layer"
        );

        let mut tile_list = TileList::new(layer_list, Dimension::new(256.0, 256.0));
        tile_list.generate();

        assert!(
            tile_list.get_tiles_for_element(sunk.0).is_empty(),
            "#sunk lies outside the page box, so no tile should cover it"
        );
    }

    /// A promoted layer whose element has a collapsed margin box must still get tiles.
    ///
    /// Element-to-tile assignment unions the margin and border boxes, but the layer's tile grid
    /// was still bounded by margin boxes alone - and skipped any element with zero area. A
    /// negative margin large enough to collapse the margin box (the `margin-left: -320px` float
    /// the union was added for) therefore produced a layer with no tiles at all, so the union
    /// had nothing to select and the element's background vanished.
    #[test]
    fn collapsed_margin_box_still_gets_tiles() {
        use crate::common::geo::Dimension;
        use crate::layering::layer::LayerList;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;
        use crate::tiler::TileList;

        // `opacity` promotes the div to its own layer, so it goes through the bounds computation
        // rather than layer 0's full-page coverage. `margin-left: -320px` against a 320px width
        // leaves a zero-width margin box while the border box keeps its 320px.
        let html = r#"
            <html><head><style>
                #ghost {
                    display: block; width: 320px; height: 100px;
                    margin-left: -320px; opacity: 0.5; background-color: #ff0000;
                }
            </style></head>
            <body style="margin:0"><div style="padding-left:400px"><div id="ghost"></div></div></body></html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let ghost_dom = find_node_by_id_attr(&adapter.doc, root, "ghost").expect("#ghost");

        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

        // Confirm the setup really does collapse the margin box - if a layout change ever stops
        // reproducing that, this test should say so rather than pass hollowly.
        let ghost = layout_tree
            .arena
            .iter()
            .find(|(_, el)| el.dom_node_id == ghost_dom)
            .map(|(id, el)| (*id, el.box_model))
            .expect("#ghost in the layout tree");
        assert!(
            ghost.1.margin_box.width <= 0.0,
            "the negative margin should collapse the margin box, got {}",
            ghost.1.margin_box.width
        );
        assert!(ghost.1.border_box.width > 0.0, "the border box should keep its width");

        let layer_list = LayerList::new(Arc::new(layout_tree));
        // More than one layer means the div really was promoted; layer 0 gets full-page coverage
        // and would bypass the bounds computation this test is about.
        assert!(
            layer_list.layer_ids.read().len() > 1,
            "the div should have been promoted to its own layer"
        );

        let mut tile_list = TileList::new(layer_list, Dimension::new(256.0, 256.0));
        tile_list.generate();

        assert!(
            !tile_list.get_tiles_for_element(ghost.0).is_empty(),
            "#ghost was assigned to no tile, so nothing paints its background"
        );
    }

    /// Floating a flex container must not turn it into a block container.
    ///
    /// CSS blockification (Display §2.7) only maps *inline-level* boxes to their block-level
    /// equivalent - `inline-flex` becomes `flex`, not `block`, and a box that is already
    /// block-level is untouched. Forcing `Display::Block` on every float laid a floated flex
    /// container's children out stacked instead of in a row.
    #[test]
    fn floated_flex_container_keeps_its_flex_children() {
        use crate::common::geo::{Dimension, Rect};
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;

        /// Lay `html` out at 800x600 and return the margin boxes of `#row`'s children.
        fn child_boxes(html: &str) -> Vec<Rect> {
            let mut doc = html_compile::<Config>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
            let root = adapter.doc.root();
            let row_dom = find_node_by_id_attr(&adapter.doc, root, "row").expect("#row");

            let mut render_tree = RenderTree::new(Arc::new(adapter));
            render_tree.parse().expect("render tree");
            let layout_tree = TaffyLayouter::new().layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);

            let row = layout_tree
                .arena
                .values()
                .find(|el| el.dom_node_id == row_dom)
                .expect("#row in the layout tree");
            row.children
                .iter()
                .filter_map(|id| layout_tree.get_node_by_id(*id))
                .map(|el| el.box_model.margin_box)
                .collect()
        }

        let html = r#"
            <html><head><style>
                #row { display: flex; float: left; }
                #row > div { width: 50px; height: 20px; }
            </style></head>
            <body style="margin:0">
                <div id="row"><div id="a"></div><div id="b"></div></div>
            </body></html>
        "#;

        let boxes = child_boxes(html);
        assert_eq!(boxes.len(), 2, "expected the two flex items");
        // Side by side (flex row), not stacked (block flow).
        assert!(
            (boxes[0].y - boxes[1].y).abs() < 0.5,
            "floated flex children should share a row, got y = {} and {}",
            boxes[0].y,
            boxes[1].y
        );
        assert!(
            boxes[1].x > boxes[0].x + 1.0,
            "the second flex item should sit right of the first, got x = {} and {}",
            boxes[0].x,
            boxes[1].x
        );
    }

    /// Resolve `#target`'s width with the given viewport installed as the media environment.
    /// Each test runs on its own thread, so the thread-local environment does not leak.
    fn width_px_at_viewport(html: &str, width: f32, height: f32) -> f32 {
        gosub_css3::media_query::set_media_environment(gosub_css3::media_query::MediaEnvironment {
            width,
            height,
            device_width: width,
            device_height: height,
            ..Default::default()
        });
        width_px_of(html, "target")
    }

    /// The headline case: a mobile-first stylesheet whose desktop rules live in a `@media`
    /// block. Before media evaluation existed those rules were dropped when the stylesheet
    /// was built, so the desktop layout could never appear at any window size.
    #[test]
    fn media_block_applies_only_above_its_breakpoint() {
        let html = r#"
            <html><head><style>
                #target { width: 100px; display: block; }
                @media (min-width: 768px) {
                    #target { width: 300px; }
                }
            </style></head>
            <body><div id="target">x</div></body></html>
        "#;

        let narrow = width_px_at_viewport(html, 500.0, 800.0);
        assert!(
            (narrow - 100.0).abs() < 0.5,
            "below the breakpoint: expected 100px, got {narrow}"
        );

        let wide = width_px_at_viewport(html, 1024.0, 800.0);
        assert!(
            (wide - 300.0).abs() < 0.5,
            "above the breakpoint: expected 300px, got {wide}"
        );
    }

    /// A rule inside a matching `@media` block cascades by its own specificity and source
    /// position - the block itself adds nothing. Here a later, equally specific rule outside
    /// the block must win even though the media condition holds.
    #[test]
    fn media_block_adds_no_specificity() {
        let html = r#"
            <html><head><style>
                @media (min-width: 768px) {
                    #target { width: 300px; display: block; }
                }
                #target { width: 250px; }
            </style></head>
            <body><div id="target">x</div></body></html>
        "#;

        let w = width_px_at_viewport(html, 1024.0, 800.0);
        assert!(
            (w - 250.0).abs() < 0.5,
            "the later rule should win: expected 250px, got {w}"
        );
    }

    /// Nested `@media` blocks must both hold, and a `@media` inside a `@layer` still reaches the
    /// cascade with its layer intact.
    ///
    /// The base rule sits in a layer of its own here. It used to be unlayered, from when `@layer`
    /// was flattened away and the last rule written simply won; now that layers are sorted, an
    /// unlayered rule beats every layer, so the layered rule could never have shown through.
    #[test]
    fn nested_and_layered_media_blocks() {
        let html = r#"
            <html><head><style>
                @layer base, desktop;
                @layer base {
                    #target { width: 100px; display: block; }
                }
                @media (min-width: 700px) {
                    @media (max-width: 900px) {
                        #target { width: 200px; }
                    }
                }
                @layer desktop {
                    @media (min-width: 1200px) {
                        #target { width: 400px; }
                    }
                }
            </style></head>
            <body><div id="target">x</div></body></html>
        "#;

        // Only the inner range matches.
        let inside = width_px_at_viewport(html, 800.0, 600.0);
        assert!(
            (inside - 200.0).abs() < 0.5,
            "inside both bounds: expected 200px, got {inside}"
        );

        // Outside the nested range and below the layered one.
        let between = width_px_at_viewport(html, 1000.0, 600.0);
        assert!(
            (between - 100.0).abs() < 0.5,
            "between the blocks: expected 100px, got {between}"
        );

        // The rule inside `@layer` + `@media` is reachable, and its layer was declared after
        // the base layer, so it wins.
        let widest = width_px_at_viewport(html, 1400.0, 600.0);
        assert!(
            (widest - 400.0).abs() < 0.5,
            "layered media block: expected 400px, got {widest}"
        );
    }

    /// Non-length features reach the cascade too, and read the environment rather than the
    /// viewport.
    #[test]
    fn prefers_color_scheme_selects_a_rule() {
        use gosub_css3::media_query::{ColorScheme, MediaEnvironment};

        let html = r#"
            <html><head><style>
                #target { width: 100px; display: block; }
                @media (prefers-color-scheme: dark) {
                    #target { width: 300px; }
                }
            </style></head>
            <body><div id="target">x</div></body></html>
        "#;

        gosub_css3::media_query::set_media_environment(MediaEnvironment {
            color_scheme: ColorScheme::Dark,
            ..Default::default()
        });
        let dark = width_px_of(html, "target");
        assert!((dark - 300.0).abs() < 0.5, "dark scheme: expected 300px, got {dark}");

        gosub_css3::media_query::set_media_environment(MediaEnvironment {
            color_scheme: ColorScheme::Light,
            ..Default::default()
        });
        let light = width_px_of(html, "target");
        assert!((light - 100.0).abs() < 0.5, "light scheme: expected 100px, got {light}");
    }

    /// The display of the `<noscript id="n">` in `html`, parsed and styled with scripting
    /// on or off.
    fn noscript_display(html: &str, scripting: bool) -> gosub_interface::style::Display {
        use crate::common::document::pipeline_doc::PipelineDocument;
        use gosub_shared::byte_stream::{ByteStream, Encoding};

        let mut stream = ByteStream::from_str(html, Encoding::UTF8);
        let mut doc = gosub_html5::document::builder::DocumentBuilderImpl::new_document::<Config>(None);
        let options = gosub_html5::parser::Html5ParserOptions {
            scripting_enabled: scripting,
            ..Default::default()
        };
        let _ = gosub_html5::parser::Html5Parser::<Config>::parse_document(&mut stream, &mut doc, Some(options));
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        gosub_css3::stylesheet::set_scripting(doc.scripting_enabled());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let id = find_node_by_id_attr(&adapter.doc, adapter.doc.root(), "n").expect("no noscript");
        adapter.computed_style(id).box_group.display
    }

    /// A `noscript` element is hidden only in a document with scripting: there its contents
    /// are text the page is not to show. Without scripting they are the page's fallback.
    #[test]
    fn noscript_is_hidden_only_with_scripting() {
        use gosub_interface::style::Display;

        let plain = r#"<html><body><noscript id="n"><p>fallback</p></noscript></body></html>"#;
        assert_eq!(noscript_display(plain, true), Display::None);
        assert_ne!(noscript_display(plain, false), Display::None);

        // the page does not get to show it either way round
        let shown = r#"<html><head><style>noscript { display: block !important }</style></head>
            <body><noscript id="n"><p>fallback</p></noscript></body></html>"#;
        assert_eq!(noscript_display(shown, true), Display::None);
        let hidden = r#"<html><head><style>noscript { display: none }</style></head>
            <body><noscript id="n"><p>fallback</p></noscript></body></html>"#;
        assert_eq!(noscript_display(hidden, false), Display::None);
    }

    /// HTML 15.3.1: an element with `hidden` is not rendered, unless it is `until-found` or an
    /// `embed`; a page's own `display` wins over it.
    #[test]
    fn the_hidden_attribute_hides() {
        use crate::common::document::pipeline_doc::PipelineDocument;
        use gosub_interface::style::Display;

        let html = r#"<html><head><style>#shown { display: flex }</style></head><body>
            <p id="plain" hidden>a</p><p id="found" hidden="until-found">b</p>
            <div id="shown" hidden>c</div><p id="visible">d</p></body></html>"#;
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let display = |id: &str| {
            let node = find_node_by_id_attr(&adapter.doc, adapter.doc.root(), id).expect(id);
            adapter.computed_style(node).box_group.display
        };
        assert_eq!(display("plain"), Display::None);
        assert_ne!(display("found"), Display::None);
        assert_eq!(display("shown"), Display::Flex);
        assert_ne!(display("visible"), Display::None);
    }

    /// `@supports` gates a block on what the engine can actually do. The condition is settled
    /// when the stylesheet is built, so nothing about it reaches the cascade.
    #[test]
    fn supports_block_gates_the_cascade() {
        let satisfied = r#"
            <html><head><style>
                #target { width: 100px; display: block; }
                @supports (display: grid) { #target { width: 300px; } }
            </style></head>
            <body><div id="target">x</div></body></html>
        "#;
        let w = width_px_of(satisfied, "target");
        assert!(
            (w - 300.0).abs() < 0.5,
            "supported condition applies: expected 300px, got {w}"
        );

        let unsatisfied = r#"
            <html><head><style>
                #target { width: 100px; display: block; }
                @supports (display: bogus-value) { #target { width: 300px; } }
            </style></head>
            <body><div id="target">x</div></body></html>
        "#;
        let w = width_px_of(unsatisfied, "target");
        assert!(
            (w - 100.0).abs() < 0.5,
            "unsupported condition is inert: expected 100px, got {w}"
        );
    }

    /// The `not (...)` fallback branch a site writes must be reachable for a feature the
    /// engine parses but never renders - otherwise the page loses its working fallback.
    #[test]
    fn supports_fallback_branch_is_reachable_for_unimplemented_features() {
        let html = r#"
            <html><head><style>
                #target { display: block; width: 100px; }
                @supports (position: sticky) { #target { width: 300px; } }
                @supports not (position: sticky) { #target { width: 200px; } }
            </style></head>
            <body><div id="target">x</div></body></html>
        "#;
        let w = width_px_of(html, "target");
        assert!(
            (w - 200.0).abs() < 0.5,
            "sticky is not implemented, so the fallback should win: expected 200px, got {w}"
        );
    }

    /// End-to-end `@import`: the whole chain from an inline `<style>` through the html5
    /// parser's fetcher, off disk, and back into the cascade in the right order.
    #[test]
    fn imported_stylesheet_is_fetched_and_cascades_below_the_importer() {
        let dir = tempfile::tempdir().expect("temp dir");
        let imported = dir.path().join("imported.css");
        let nested = dir.path().join("nested.css");
        std::fs::write(&nested, "#target { width: 400px; display: block; }").expect("write nested");
        std::fs::write(
            &imported,
            format!(
                "@import url(\"file://{}\");\n#target {{ width: 300px; }}",
                nested.display()
            ),
        )
        .expect("write imported");

        // An absolute URL, because `html_compile` builds the document without one.
        let html = format!(
            r#"<html><head><style>
                @import url("file://{}");
                #target {{ width: 100px; display: block; }}
            </style></head>
            <body><div id="target">x</div></body></html>"#,
            imported.display()
        );

        // The importing sheet's own rule wins over everything it pulled in, at equal
        // specificity, because imported rules are spliced in ahead of it.
        let w = width_px_of(&html, "target");
        assert!(
            (w - 100.0).abs() < 0.5,
            "the importing sheet should win: expected 100px, got {w}"
        );
    }

    /// The same chain, with the importing sheet declaring nothing of its own: the deepest
    /// import still has to lose to the one that imported it.
    #[test]
    fn nested_imports_keep_their_relative_order() {
        let dir = tempfile::tempdir().expect("temp dir");
        let imported = dir.path().join("imported.css");
        let nested = dir.path().join("nested.css");
        std::fs::write(&nested, "#target { width: 400px; display: block; }").expect("write nested");
        std::fs::write(
            &imported,
            format!(
                "@import url(\"file://{}\");\n#target {{ width: 300px; }}",
                nested.display()
            ),
        )
        .expect("write imported");

        let html = format!(
            r#"<html><head><style>@import url("file://{}");</style></head>
            <body><div id="target">x</div></body></html>"#,
            imported.display()
        );

        let w = width_px_of(&html, "target");
        assert!(
            (w - 300.0).abs() < 0.5,
            "the importer should beat what it imported: expected 300px, got {w}"
        );
    }

    /// An import carrying a media query only contributes when that query holds.
    #[test]
    fn imported_stylesheet_respects_its_media_query() {
        let dir = tempfile::tempdir().expect("temp dir");
        let wide = dir.path().join("wide.css");
        std::fs::write(&wide, "#target { width: 300px; }").expect("write wide");

        let html = format!(
            r#"<html><head><style>
                @import url("file://{}") (min-width: 600px);
                #target {{ width: 100px; display: block; }}
            </style></head>
            <body><div id="target">x</div></body></html>"#,
            wide.display()
        );

        // Same document, two viewports: the imported rule is conditional, not dropped.
        gosub_css3::media_query::set_media_environment(gosub_css3::media_query::MediaEnvironment {
            width: 1000.0,
            ..Default::default()
        });
        // `#target { width: 100px }` in the importing sheet still wins on source order, so
        // assert on a property the importing sheet does not set instead.
        std::fs::write(&wide, "#target { height: 300px; }").expect("rewrite wide");
        let tall = height_px_of(&html, "target");
        assert!(
            (tall - 300.0).abs() < 0.5,
            "wide viewport: expected 300px tall, got {tall}"
        );

        gosub_css3::media_query::set_media_environment(gosub_css3::media_query::MediaEnvironment {
            width: 400.0,
            ..Default::default()
        });
        // No height at all is the expected outcome here, and `NaN` compares false against
        // everything - so test for the absence rather than for a difference.
        let short = height_px_of(&html, "target");
        assert!(
            !(short.is_finite() && (short - 300.0).abs() < 0.5),
            "narrow viewport: the import's media query should exclude its rule, got {short}"
        );
    }

    /// `print`-only rules must not reach a screen render.
    #[test]
    fn print_only_rules_are_inert_on_screen() {
        let html = r#"
            <html><head><style>
                #target { width: 100px; display: block; }
                @media print {
                    #target { width: 999px; }
                }
            </style></head>
            <body><div id="target">x</div></body></html>
        "#;

        let w = width_px_at_viewport(html, 1024.0, 800.0);
        assert!(
            (w - 100.0).abs() < 0.5,
            "print rules must not apply: expected 100px, got {w}"
        );
    }

    /// A gradient stop can be `currentcolor`, or a colour function built on it. Both stand for
    /// the element's own `color`, which only the used value knows; the stop used to be dropped,
    /// and a two-stop gradient with it.
    #[test]
    fn gradient_stops_resolve_currentcolor() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;

        let html = r#"
            <html>
            <head>
                <style>
                    .plain { color: rgb(255, 0, 0); background-image: linear-gradient(currentcolor, transparent); }
                    .mixed { color: rgb(0, 0, 255); background-image: linear-gradient(color-mix(in srgb, currentcolor, white), black); }
                    .pseudo { color: rgb(0, 0, 255); }
                    .pseudo::before { content: "x"; color: rgb(0, 128, 0); background-image: linear-gradient(currentcolor, transparent); }
                </style>
            </head>
            <body>
                <div class="plain">a</div>
                <div class="mixed">b</div>
                <div class="pseudo">c</div>
            </body>
            </html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let first_stop = |class: &str| {
            let mut id = find_node_by_class_dfs(&adapter.doc, root, class).expect("find the element");
            if class == "pseudo" {
                id = crate::common::document::pipeline_doc::encode_pseudo(
                    id,
                    crate::common::document::pipeline_doc::ROLE_BEFORE_ELEM,
                );
            }
            let style = adapter.computed_style(id);
            let [gosub_interface::style::BackgroundLayer {
                image: gosub_interface::style::BackgroundImage::Linear(gradient),
                ..
            }] = &*style.background.layers
            else {
                panic!("one gradient layer on .{class}, got {:?}", style.background.layers);
            };
            assert_eq!(gradient.stops.len(), 2, "both stops on .{class}");
            let color = gradient.stops[0].color;
            (color.r, color.g, color.b, color.a)
        };
        assert_eq!(first_stop("plain"), (255, 0, 0, 255));
        // The exact mix is 127.5; the typed colour truncates its channels (`to_color` in
        // gosub_css3), where browsers round to 128. That is `to_color`'s bug, not this test's.
        assert_eq!(first_stop("mixed"), (127, 127, 255, 255));
        // A pseudo-element's `currentcolor` is its own colour, not its owner's.
        assert_eq!(first_stop("pseudo"), (0, 128, 0, 255));
    }

    /// The csstools `light-dark()` polyfill MDN ships: `initial` on a custom property makes it
    /// guaranteed-invalid, a custom property that references it without a fallback is then
    /// invalid too, and a `var()` of that takes its fallback (css-variables-1 §2.2, §3).
    #[test]
    fn an_invalid_custom_property_chain_falls_back() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;

        let html = r#"
            <html>
            <head>
                <style>
                    :root { --light: initial; }
                    :root {
                        --toggle: var(--light) rgb(81, 86, 93);
                        --border: var(--toggle, rgb(195, 199, 203));
                    }
                    .box { border: 1px solid var(--border); }
                    .outer { --c: rgb(1, 2, 3); }
                    .middle { --c: rgb(9, 9, 9); }
                    .inner { --c: inherit; color: var(--c, rgb(255, 0, 0)); }
                </style>
            </head>
            <body>
                <div class="box">a</div>
                <div class="outer"><div class="middle"><div class="inner">b</div></div></div>
            </body>
            </html>
        "#;

        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let id = find_node_by_class_dfs(&adapter.doc, root, "box").expect("find the element");
        let border = adapter.computed_style(id).border.clone();
        assert_eq!(border.top_width, 1.0);
        assert_eq!(border.top_style, gosub_interface::style::BorderStyle::Solid);
        assert_eq!(
            border.top_color,
            gosub_interface::style::Color::rgba(195, 199, 203, 255)
        );
    }

    /// `light-dark()` picks the branch of the scheme the thread styles under, so two tabs styled
    /// at the same time in different schemes each get their own.
    #[test]
    fn light_dark_follows_the_thread_environment() {
        use crate::common::document::pipeline_doc::PipelineDocument as _;
        use gosub_css3::media_query::{set_media_environment, ColorScheme, MediaEnvironment};
        use gosub_interface::style::Color;

        let color_in = |scheme: ColorScheme| {
            std::thread::spawn(move || {
                set_media_environment(MediaEnvironment {
                    color_scheme: scheme,
                    ..MediaEnvironment::default()
                });
                let html = r#"<html><head><style>
                        #t { color: light-dark(rgb(1, 2, 3), rgb(4, 5, 6)); }
                    </style></head><body><div id="t">x</div></body></html>"#;
                let mut doc = html_compile::<Config>(html);
                doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
                let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
                let root = adapter.doc.root();
                let id = find_node_by_id_attr(&adapter.doc, root, "t").expect("#t");
                adapter.computed_style(id).inherited.color
            })
            .join()
            .expect("the styling thread")
        };
        assert_eq!(color_in(ColorScheme::Dark), Color::rgba(4, 5, 6, 255));
        assert_eq!(color_in(ColorScheme::Light), Color::rgba(1, 2, 3, 255));
    }

    /// Lay `html` out in an 800x600 viewport and return the border box of each element whose
    /// `id` is in `ids`, in that order.
    fn border_boxes(html: &str, ids: &[&str]) -> Vec<crate::common::geo::Rect> {
        let viewport = crate::common::geo::Dimension {
            width: 800.0,
            height: 600.0,
        };
        border_boxes_in(html, ids, Some(viewport))
    }

    /// [`border_boxes`] in `viewport`, or without one.
    fn border_boxes_in(
        html: &str,
        ids: &[&str],
        viewport: Option<crate::common::geo::Dimension>,
    ) -> Vec<crate::common::geo::Rect> {
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout as _;

        let rt = parse_to_rendertree(html);
        let doc = rt.doc.clone();
        let tree = TaffyLayouter::new().layout(rt, viewport, 1.0);
        ids.iter()
            .map(|id| {
                tree.arena
                    .values()
                    .find(|el| {
                        doc.get_node_by_id(el.dom_node_id).is_some_and(|n| match n.node_type {
                            crate::common::document::node::NodeType::Element(ref d) => {
                                d.attributes.get("id").is_some_and(|v| v == id)
                            }
                            _ => false,
                        })
                    })
                    .unwrap_or_else(|| panic!("#{id} in the layout tree"))
                    .box_model
                    .border_box
            })
            .collect()
    }

    /// An image that has not loaded reserves its `width`/`height` attributes, and author CSS
    /// beats them: they are presentational hints (HTML 15.4.3), not a size of their own.
    #[test]
    fn an_unloaded_image_reserves_its_attributes_below_author_css() {
        let boxes = border_boxes(
            r#"<body style="margin: 0"><div style="width: 400px">
               <img id="attrs" style="display: block" src="missing.png" width="80" height="40">
               <img id="css" style="display: block; width: 120px" src="missing.png" width="50%">
               <img id="pct" style="display: block" src="missing.png" width="50%" height="10">
               <img id="inf" style="display: block" src="missing.png" width="inf" height="10">
            </div></body>"#,
            &["attrs", "css", "pct", "inf"],
        );
        let sizes: Vec<(f64, f64)> = boxes.iter().map(|b| (b.width, b.height)).collect();
        assert_eq!(sizes[0], (80.0, 40.0), "{sizes:?}");
        assert_eq!(sizes[1].0, 120.0, "{sizes:?}");
        assert_eq!(sizes[2].0, 200.0, "{sizes:?}");
        assert!(sizes[3].0.is_finite(), "{sizes:?}");
    }

    /// The attributes are a ratio too, so an unloaded image with `height: auto` still reserves
    /// its shape (HTML 15.4.3). A ratio the page declares beats it.
    #[test]
    fn an_unloaded_image_keeps_the_ratio_of_its_attributes() {
        let boxes = border_boxes(
            r#"<body style="margin: 0"><div style="width: 400px">
               <img id="auto" style="display: block; height: auto" src="missing.png" width="80" height="40">
               <img id="wide" style="display: block; width: 160px; height: auto" src="missing.png" width="80" height="40">
               <img id="css" style="display: block; height: auto; aspect-ratio: 1" src="missing.png" width="80" height="40">
               <img id="pct" style="display: block; height: auto" src="missing.png" width="50%" height="40">
            </div></body>"#,
            &["auto", "wide", "css", "pct"],
        );
        let sizes: Vec<(f64, f64)> = boxes.iter().map(|b| (b.width, b.height)).collect();
        assert_eq!(sizes[0], (80.0, 40.0), "{sizes:?}");
        assert_eq!(sizes[1], (160.0, 80.0), "{sizes:?}");
        assert_eq!(sizes[2], (80.0, 80.0), "{sizes:?}");
        // No ratio from a percentage: nothing gives the box a height.
        assert_eq!(sizes[3].0, 200.0, "{sizes:?}");
    }

    /// A range input stretched by its flex container takes the container's height, so its thumb
    /// is centred on the stretched box (WPT css-flexbox/flexitem-stretch-range). The UA sheet
    /// pinned its 129x21 as `width`/`height`, a definite size that `align-items: stretch` cannot
    /// change; that is its intrinsic size, not a used one.
    #[test]
    fn a_range_input_stretches_in_a_flex_container() {
        let html = r#"<html><body style="margin: 0">
          <div style="display: flex; height: 200px"><input id="f" type="range" style="flex: 1; margin: 0"></div>
          <div><input id="p" type="range"></div>
        </body></html>"#;
        let [f, p] = border_boxes(html, &["f", "p"])[..] else {
            unreachable!()
        };
        assert_eq!((f.width, f.height), (800.0, 200.0), "stretched to the flex line");
        assert_eq!((p.width, p.height), (129.0, 21.0), "unstretched, its intrinsic size");
    }

    /// `min-width` and `max-width` clamp a table's width as they do any box's (CSS 2 §10.4), but
    /// never below what its content needs. Hacker News centres a `width: 85%; min-width: 796px`
    /// table; on a 784px tablet screen it was 85% wide and the min-width was dropped.
    #[test]
    fn min_and_max_width_clamp_a_table() {
        let html = r#"<html><body style="margin: 0"><div style="width: 784px">
          <table id="hn" style="width: 85%; min-width: 796px"><tr><td>x</td></tr></table>
          <table id="auto" style="min-width: 500px"><tr><td>x</td></tr></table>
          <table id="max" style="width: 85%; max-width: 300px"><tr><td>x</td></tr></table>
          <table id="content" style="max-width: 50px"><tr><td><div style="width: 200px">x</div></td></tr></table>
          <table id="empty" style="min-width: 100px"></table>
        </div></body></html>"#;
        let [hn, auto, max, content, empty] = border_boxes(html, &["hn", "auto", "max", "content", "empty"])[..] else {
            unreachable!()
        };
        assert_eq!(hn.width, 796.0, "min-width wins over a narrower percentage");
        assert_eq!(auto.width, 500.0, "min-width floors an auto table");
        assert_eq!(max.width, 300.0, "max-width caps a wider percentage");
        assert!(
            content.width >= 200.0,
            "content wider than max-width keeps it, got {content:?}"
        );
        assert_eq!(empty.width, 100.0, "min-width floors a table with no rows too");
    }

    /// `min-height` floors a table's height and `max-height` caps its specified height, never
    /// below the rows; the minimum wins over the maximum (CSS 2 §10.7, css-tables-3 §3.10.1). The
    /// user-agent sheet makes a table `border-box`, so its border and padding are inside them.
    #[test]
    fn min_and_max_height_clamp_a_table() {
        let html = r#"<html><head><style>
            table { border-spacing: 0; border: 1px solid; padding: 5px; }
            td { padding: 0; }
            td div { width: 10px; height: 5px; }
          </style></head><body style="margin: 0">
          <table id="min" style="min-height: 312px"><tr><td><div></div></td></tr></table>
          <table id="cap" style="height: 200px; max-height: 100px"><tr><td><div></div></td></tr></table>
          <table id="content" style="max-height: 0"><tr><td><div></div></td></tr></table>
          <table id="wins" style="min-height: 80px; max-height: 40px"><tr><td><div></div></td></tr></table>
          <table id="contentbox" style="box-sizing: content-box; min-height: 50px"><tr><td><div></div></td></tr></table>
          <table id="collapse" style="border-collapse: collapse; padding: 0; min-height: 100px"><tr><td><div></div></td></tr></table>
          <table id="caption" style="min-height: 100px"><caption id="text">x</caption><tr><td><div></div></td></tr></table>
          <table id="empty" style="min-height: 40px"></table>
        </body></html>"#;
        let ids = [
            "min",
            "cap",
            "content",
            "wins",
            "contentbox",
            "collapse",
            "caption",
            "text",
            "empty",
        ];
        let [min, cap, content, wins, contentbox, collapse, caption, text, empty] = border_boxes(html, &ids)[..] else {
            unreachable!()
        };
        assert_eq!(min.height, 312.0, "min-height grows the table");
        assert_eq!(cap.height, 100.0, "max-height caps a larger height");
        assert_eq!(content.height, 17.0, "max-height cannot shrink the rows");
        assert_eq!(wins.height, 80.0, "min-height wins over max-height");
        assert_eq!(
            contentbox.height, 62.0,
            "content-box: 50px of grid inside 12px of edges"
        );
        assert_eq!(collapse.height, 100.0, "collapsed: the border halves are inside it");
        assert_eq!(caption.height, 100.0, "the caption is outside the table box");
        assert!(text.height > 0.0, "the caption keeps its own height, got {text:?}");
        assert_eq!(empty.height, 40.0, "min-height floors a table with no rows too");
    }

    /// A percentage `height`, `min-height` or `max-height` on a table is of its containing block's
    /// height when that does not depend on content, and counts as `auto` (`min-height` as 0,
    /// `max-height` as `none`) when it does (CSS 2 §10.5, §10.7).
    #[test]
    fn a_tables_percentage_height_resolves_against_a_definite_containing_block() {
        let html = r#"<html><head><style>
            table { border-spacing: 0; }
            td { padding: 0; }
            td div { width: 10px; height: 20px; }
          </style></head><body style="margin: 0">
          <div style="height: 100px"><table id="empty" style="width: 100px; height: 100%; padding-bottom: 35px"></table></div>
          <div style="height: 65px"><div id="div" style="display: table; width: 100px; height: 100%; padding-bottom: 35px"></div></div>
          <div style="height: 200px"><table id="rows" style="height: 50%"><tr><td><div></div></td></tr></table></div>
          <div style="height: 624px"><table id="min" style="min-height: 50%; max-height: 40px"><tr><td><div></div></td></tr></table></div>
          <div style="height: 300px"><div style="height: 50%"><table id="chain" style="height: 100%"><tr><td><div></div></td></tr></table></div></div>
          <div><table id="auto" style="height: 100%; min-height: 50%"><tr><td><div></div></td></tr></table></div>
          <div><table id="max" style="height: 200px; max-height: 50%"><tr><td><div></div></td></tr></table></div>
        </body></html>"#;
        let ids = ["empty", "div", "rows", "min", "chain", "auto", "max"];
        let [empty, div, rows, min, chain, auto, max] = border_boxes(html, &ids)[..] else {
            unreachable!()
        };
        assert_eq!(empty.height, 100.0, "border-box: 100% of 100px, padding inside");
        assert_eq!(div.height, 100.0, "content-box: 100% of 65px, padding outside");
        assert_eq!(rows.height, 100.0, "50% of 200px");
        assert_eq!(min.height, 312.0, "min-height 50% of 624px, over max-height");
        assert_eq!(chain.height, 150.0, "through a percentage parent");
        assert_eq!(auto.height, 20.0, "auto-height parent: the rows' height");
        assert_eq!(max.height, 200.0, "max-height of an auto-height parent is none");
    }

    /// The box a table's percentage height is of: its parent's content box, after that parent's own
    /// `box-sizing` and `max-height`.
    #[test]
    fn a_tables_percentage_height_is_of_its_containing_blocks_box() {
        let html = r#"<html><head><style>
            table { border-spacing: 0; }
            td { padding: 0; }
            td div { width: 10px; height: 20px; }
          </style></head><body style="margin: 0">
          <div style="height: 100px; padding: 20px; border: 5px solid"><table id="content" style="height: 100%"><tr><td><div></div></td></tr></table></div>
          <div style="box-sizing: border-box; height: 100px; padding: 20px"><table id="sizing" style="height: 100%"><tr><td><div></div></td></tr></table></div>
          <div style="height: 100px; max-height: 50px"><table id="clamped" style="height: 100%"><tr><td><div></div></td></tr></table></div>
          <div style="height: 300px"><div style="height: 50%; padding: 10px"><table id="chain" style="height: 100%"><tr><td><div></div></td></tr></table></div></div>
        </body></html>"#;
        let ids = ["content", "sizing", "clamped", "chain"];
        let [content, sizing, clamped, chain] = border_boxes(html, &ids)[..] else {
            unreachable!()
        };
        assert_eq!(
            content.height, 100.0,
            "the parent's content box, not its padding or border box"
        );
        assert_eq!(sizing.height, 60.0, "a border-box parent's content box");
        assert_eq!(clamped.height, 50.0, "the parent's height after its max-height");
        assert_eq!(chain.height, 150.0, "a padded percentage parent's content box");
    }

    /// An inline box around a table is not its containing block, and `height` does not apply to
    /// it (CSS 2 §10.1, §10.5): the percentage is of the block around the inline.
    #[test]
    fn a_tables_percentage_height_skips_an_inline_parent() {
        let html = r#"<html><head><style>
            table { border-spacing: 0; }
            td { padding: 0; }
            td div { width: 10px; height: 20px; }
          </style></head><body style="margin: 0">
          <div style="height: 200px"><span><table id="block" style="height: 50%"><tr><td><div></div></td></tr></table></span></div>
          <div><span style="height: 100px"><table id="inline" style="height: 50%"><tr><td><div></div></td></tr></table></span></div>
          <div><span style="height: 100px"><div id="div" style="height: 50%"><table id="nested" style="height: 500%"><tr><td><div></div></td></tr></table></div></span></div>
        </body></html>"#;
        let [block, inline, div, nested] = border_boxes(html, &["block", "inline", "div", "nested"])[..] else {
            unreachable!()
        };
        assert_eq!(block.height, 100.0, "50% of the div around the span");
        assert_eq!(inline.height, 20.0, "the span's height does not apply: auto");
        assert_eq!(div.height, 20.0, "auto, as the block is");
        assert_eq!(nested.height, 20.0, "auto, through the span");
    }

    /// An element with `display: contents` has no box to measure from, so the block around it
    /// counts. A floated or absolutely positioned span, or one that is a flex or grid item, is a
    /// block container whose own `height` the table's percentage is of (CSS 2 §9.7,
    /// css-display-3 §2.7).
    #[test]
    fn a_tables_percentage_height_is_of_a_blockified_inline_parent() {
        let html = r#"<html><head><style>
            table { border-spacing: 0; }
            td { padding: 0; }
            td div { width: 10px; height: 20px; }
          </style></head><body style="margin: 0">
          <div style="height: 200px"><div style="display: contents"><table id="contents" style="height: 50%"><tr><td><div></div></td></tr></table></div></div>
          <div style="height: 200px"><span style="float: left; height: 100px"><table id="float" style="height: 50%"><tr><td><div></div></td></tr></table></span></div>
          <div><span style="float: left; height: 100px"><table id="auto" style="height: 50%"><tr><td><div></div></td></tr></table></span></div>
          <div style="height: 300px"><span style="float: left; height: 50%"><table id="chain" style="height: 100%"><tr><td><div></div></td></tr></table></span></div>
          <div style="position: relative; height: 200px"><span style="position: absolute; height: 100px"><table id="abs" style="height: 50%"><tr><td><div></div></td></tr></table></span></div>
          <div style="display: flex; height: 200px"><span style="height: 100px"><table id="flex" style="height: 50%"><tr><td><div></div></td></tr></table></span></div>
          <div style="display: grid; height: 200px"><span style="height: 100px"><table id="grid" style="height: 50%"><tr><td><div></div></td></tr></table></span></div>
        </body></html>"#;
        let ids = ["contents", "float", "auto", "chain", "abs", "flex", "grid"];
        let [contents, float, auto, chain, abs, flex, grid] = border_boxes(html, &ids)[..] else {
            unreachable!()
        };
        assert_eq!(contents.height, 100.0, "display: contents: 50% of the div around it");
        assert_eq!(float.height, 50.0, "a floated span");
        assert_eq!(auto.height, 50.0, "a floated span in an auto-height block");
        assert_eq!(chain.height, 150.0, "a floated span's own percentage");
        assert_eq!(abs.height, 50.0, "an absolutely positioned span");
        assert_eq!(flex.height, 50.0, "a flex item");
        assert_eq!(grid.height, 50.0, "a grid item");
    }

    /// An absolutely positioned table with a percentage height leaves its positioned ancestor as
    /// tall as its in-flow content. Its percentage is not resolved in the table pass: the
    /// ancestor's height there is still the one from before a sibling table was resized (here
    /// 88 in the first pass, 80 once lattice collapses the borders).
    #[test]
    fn an_absolutely_positioned_percentage_table_leaves_its_ancestor_alone() {
        let html = r#"<html><head><style>
            table { border-spacing: 0; }
            td { padding: 0; }
            td div { width: 10px; height: 20px; }
          </style></head><body style="margin: 0">
          <div id="ancestor" style="position: relative">
            <table style="border-collapse: collapse; border: 4px solid"><tr><td style="border: 30px solid"><div></div></td></tr></table>
            <table style="position: absolute; top: 0; height: 100%"><tr><td><div></div></td></tr></table>
          </div>
        </body></html>"#;
        let [ancestor] = border_boxes(html, &["ancestor"])[..] else {
            unreachable!()
        };
        assert_eq!(ancestor.height, 80.0);
    }

    /// After a table changes height, the block around it is as tall as its in-flow content: an
    /// absolutely positioned or fixed child takes no room in it (CSS 2 §10.6.3). The collapsed
    /// table here is 88px in the first pass and 80px once lattice collapses its borders.
    #[test]
    fn an_out_of_flow_child_does_not_hold_up_a_block_after_a_table_resizes() {
        let html = r#"<html><head><style>
            table { border-spacing: 0; }
            td { padding: 0; }
            td div { width: 10px; height: 20px; }
            .shrinks { border-collapse: collapse; border: 4px solid; }
            .shrinks td { border: 30px solid; }
            .p { position: relative; }
          </style></head><body style="margin: 0">
          <div id="min" class="p">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
            <table id="t" style="position: absolute; top: 0; min-height: 100px"><tr><td><div></div></td></tr></table>
          </div>
          <div id="height" class="p">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
            <table style="position: absolute; top: 0; height: 100px"><tr><td><div></div></td></tr></table>
          </div>
          <div id="div" class="p">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
            <div style="position: absolute; top: 0; height: 100px; width: 10px"></div>
          </div>
          <div id="fixed" class="p">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
            <table style="position: fixed; top: 0; min-height: 100px"><tr><td><div></div></td></tr></table>
          </div>
          <div id="after" style="height: 5px"></div>
          <div id="grows" class="p">
            <table style="height: 100px"><caption><p style="margin: 0; height: 22px"></p></caption><tr><td><div></div></td></tr></table>
            <div style="position: absolute; top: 0; height: 300px; width: 5px"></div>
          </div>
          <div id="flex" class="p" style="display: flex">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
            <div style="position: absolute; top: 0; height: 300px; width: 5px"></div>
          </div>
          <div id="grid" class="p" style="display: grid">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
            <div style="position: absolute; top: 0; height: 300px; width: 5px"></div>
          </div>
          <div id="bottom" class="p">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
            <div id="pinned" style="position: absolute; bottom: 0; height: 10px; width: 5px"></div>
          </div>
        </body></html>"#;
        let ids = [
            "min", "t", "height", "div", "fixed", "after", "grows", "flex", "grid", "bottom", "pinned",
        ];
        let [min, t, height, div, fixed, after, grows, flex, grid, bottom, pinned] = border_boxes(html, &ids)[..]
        else {
            unreachable!()
        };
        assert_eq!(t.height, 100.0, "the min-height table itself");
        assert_eq!(min.height, 80.0, "beside an abspos min-height table");
        assert_eq!(height.height, 80.0, "beside an abspos table with a height");
        assert_eq!(div.height, 80.0, "beside an abspos div");
        assert_eq!(fixed.height, 80.0, "beside a fixed table");
        assert_eq!(after.y, 320.0, "what follows moves up with them");
        assert_eq!(
            grows.height, 122.0,
            "a growing table is not hidden by a taller abspos child"
        );
        assert_eq!(flex.height, 80.0, "a flex container");
        assert_eq!(grid.height, 80.0, "a grid container");
        assert_eq!(pinned.y - bottom.y, 70.0, "a bottom: 0 child sits at the new bottom");
    }

    /// A block with a definite height keeps it when a table in it shrinks, also when a taller
    /// absolutely positioned child no longer counts as its lowest child (CSS 2 §10.6.3, §10.5):
    /// a fixed height, a percentage of one, an absolutely positioned box with a height, and one
    /// holding an abspos child sized by its insets.
    #[test]
    fn a_definite_height_block_keeps_its_height_beside_an_out_of_flow_child() {
        let html = r#"<html><head><style>
            table { border-spacing: 0; }
            td { padding: 0; }
            td div { width: 10px; height: 20px; }
            .shrinks { border-collapse: collapse; border: 4px solid; }
            .shrinks td { border: 30px solid; }
            .p { position: relative; }
            .tall { position: absolute; top: 0; height: 300px; width: 5px; }
          </style></head><body style="margin: 0">
          <div id="fixed" class="p" style="height: 200px"><table class="shrinks"><tr><td><div></div></td></tr></table><div class="tall"></div></div>
          <div id="outer" style="height: 400px"><div id="percent" class="p" style="height: 50%"><table class="shrinks"><tr><td><div></div></td></tr></table><div class="tall"></div></div></div>
          <div class="p" style="height: 250px"><div id="abs" style="position: absolute; top: 0; height: 200px; width: 100px"><table class="shrinks"><tr><td><div></div></td></tr></table><div class="tall"></div></div></div>
          <div id="insets" class="p" style="height: 200px"><table class="shrinks"><tr><td><div></div></td></tr></table><div style="position: absolute; top: 0; bottom: 0; width: 5px"></div></div>
        </body></html>"#;
        let ids = ["fixed", "outer", "percent", "abs", "insets"];
        let [fixed, outer, percent, abs, insets] = border_boxes(html, &ids)[..] else {
            unreachable!()
        };
        assert_eq!(fixed.height, 200.0, "a fixed height");
        assert_eq!(percent.height, 200.0, "a percentage of a fixed height");
        assert_eq!(outer.height, 400.0, "and the block around it");
        assert_eq!(abs.height, 200.0, "an absolutely positioned box with a height");
        assert_eq!(insets.height, 200.0, "holding an abspos child sized by its insets");
    }

    /// An absolutely positioned or fixed box is out of the flow, so its later siblings stay where
    /// they are when it grows or shrinks around a table (CSS 2 §9.6). The collapsed table here is
    /// 88px in the first pass and 80px once lattice collapses its borders.
    #[test]
    fn an_out_of_flow_box_that_resizes_does_not_move_its_siblings() {
        let html = r#"<html><head><style>
            table { border-spacing: 0; }
            td { padding: 0; }
            td div { width: 10px; height: 20px; }
            .shrinks { border-collapse: collapse; border: 4px solid; }
            .shrinks td { border: 30px solid; }
            .p { position: relative; }
            .abs { position: absolute; top: 0; width: 100px; }
            .spacer { height: 200px; }
            .next { height: 5px; }
          </style></head><body style="margin: 0">
          <div id="tall" class="p">
            <div id="wrapper" class="abs">
              <table class="shrinks"><tr><td><div></div></td></tr></table>
              <div style="position: absolute; top: 0; height: 300px; width: 5px"></div>
            </div>
            <div class="spacer"></div><div id="tall_next" class="next"></div>
          </div>
          <div id="shrinks" class="p">
            <div class="abs"><table class="shrinks"><tr><td><div></div></td></tr></table></div>
            <div class="spacer"></div><div id="shrinks_next" class="next"></div>
          </div>
          <div id="fixed" class="p">
            <div style="position: fixed; top: 0; width: 100px"><table class="shrinks"><tr><td><div></div></td></tr></table></div>
            <div class="spacer"></div><div id="fixed_next" class="next"></div>
          </div>
          <div id="static" class="p">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
            <div id="static_abs" style="position: absolute; width: 5px; height: 5px"></div>
          </div>
        </body></html>"#;
        let ids = [
            "tall",
            "wrapper",
            "tall_next",
            "shrinks",
            "shrinks_next",
            "fixed",
            "fixed_next",
            "static",
            "static_abs",
        ];
        let [tall, wrapper, tall_next, shrinks, shrinks_next, fixed, fixed_next, static_, static_abs] =
            border_boxes(html, &ids)[..]
        else {
            unreachable!()
        };
        assert_eq!(wrapper.height, 80.0, "the wrapper shrinks with its table");
        assert_eq!(tall_next.y - tall.y, 200.0, "a wrapper with a taller abspos child");
        assert_eq!(shrinks_next.y - shrinks.y, 200.0, "an abspos wrapper");
        assert_eq!(fixed_next.y - fixed.y, 200.0, "a fixed wrapper");
        assert_eq!(
            static_abs.y - static_.y,
            80.0,
            "an abspos box still moves with the table above it"
        );
    }

    /// An ancestor that a table shrinks or grows in keeps to its `min-height` and `max-height`
    /// (CSS 2 §10.7): it follows its content only between them. The collapsed table here is 88px
    /// in the first pass and 80px once lattice collapses its borders.
    #[test]
    fn an_ancestor_a_table_resizes_in_keeps_its_min_and_max_height() {
        let html = r#"<html><head><style>
            table { border-spacing: 0; }
            td { padding: 0; }
            td div { width: 10px; height: 20px; }
            .shrinks { border-collapse: collapse; border: 4px solid; }
            .shrinks td { border: 30px solid; }
          </style></head><body style="margin: 0">
          <div id="abs" style="position: relative; min-height: 200px">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
            <div style="position: absolute; top: 0; height: 300px; width: 5px"></div>
          </div>
          <div id="min" style="min-height: 200px">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
          </div>
          <div id="padded" style="min-height: 200px; padding: 10px 0">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
          </div>
          <div id="border_box" style="min-height: 200px; padding: 10px 0; box-sizing: border-box">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
          </div>
          <div id="between" style="min-height: 84px">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
          </div>
          <div id="low_min" style="min-height: 50px">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
          </div>
          <div id="max" style="max-height: 60px">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
          </div>
          <div style="height: 300px">
            <div id="percent" style="min-height: 50%">
              <table class="shrinks"><tr><td><div></div></td></tr></table>
            </div>
          </div>
          <div id="free">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
          </div>
          <div id="next" style="height: 5px"></div>
        </body></html>"#;
        let ids = [
            "abs",
            "min",
            "padded",
            "border_box",
            "between",
            "low_min",
            "max",
            "percent",
            "free",
            "next",
        ];
        let [abs, min, padded, border_box, between, low_min, max, percent, free, next] = border_boxes(html, &ids)[..]
        else {
            unreachable!()
        };
        assert_eq!(abs.height, 200.0, "min-height, with a taller abspos child");
        assert_eq!(min.height, 200.0, "min-height");
        assert_eq!(padded.height, 220.0, "min-height with padding");
        assert_eq!(border_box.height, 200.0, "min-height, border-box");
        assert_eq!(between.height, 84.0, "shrinks down to its min-height");
        assert_eq!(low_min.height, 80.0, "a min-height below its content");
        assert_eq!(max.height, 60.0, "max-height");
        assert_eq!(percent.height, 150.0, "a percentage min-height");
        assert_eq!(free.height, 80.0, "no min or max");
        assert_eq!(next.y, free.y + 80.0, "what follows moves with the boxes above it");
    }

    /// An absolutely positioned box with `height: auto` between a `top` and a `bottom` takes its
    /// height from its containing block (CSS 2 §10.6.4), so in a containing block that keeps its
    /// height it keeps its own when the table in it shrinks from 88px to 80px. One with only a
    /// `top` shrinks with its table.
    #[test]
    fn an_inset_sized_abspos_box_keeps_its_height_when_its_table_resizes() {
        let html = r#"<html><head><style>
            table { border-spacing: 0; }
            td { padding: 0; }
            td div { width: 10px; height: 20px; }
            .shrinks { border-collapse: collapse; border: 4px solid; }
            .shrinks td { border: 30px solid; }
            .cb { position: relative; height: 400px; }
            .inset { position: absolute; top: 0; bottom: 200px; width: 100px; }
            .tall { position: absolute; top: 0; height: 300px; width: 5px; }
          </style></head><body style="margin: 0">
          <div class="cb"><div id="tall" class="inset">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div class="tall"></div>
          </div></div>
          <div class="cb"><div id="alone" class="inset">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div id="after" style="height: 5px"></div>
          </div></div>
          <div class="cb"><div id="padded" class="inset" style="padding: 10px 0; border: 5px solid">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
          </div></div>
          <div class="cb"><div id="border_box" class="inset" style="padding: 10px 0; box-sizing: border-box">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
          </div></div>
          <div class="cb"><div id="percent" class="inset" style="top: 10%; bottom: 40%">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
          </div></div>
          <div class="cb"><div id="max" class="inset" style="max-height: 150px">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
          </div></div>
          <div class="cb"><div id="nested" class="inset">
            <div><table class="shrinks"><caption>c</caption><tr><td><div></div></td></tr></table></div>
          </div></div>
          <div class="cb"><div id="top_only" class="inset" style="bottom: auto">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div class="tall"></div>
          </div></div>
          <div id="fixed" style="position: fixed; top: 0; bottom: 400px; width: 100px">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
          </div>
        </body></html>"#;
        let ids = [
            "tall",
            "alone",
            "after",
            "padded",
            "border_box",
            "percent",
            "max",
            "nested",
            "top_only",
            "fixed",
        ];
        let [tall, alone, after, padded, border_box, percent, max, nested, top_only, fixed] =
            border_boxes(html, &ids)[..]
        else {
            unreachable!()
        };
        assert_eq!(tall.height, 200.0, "with a taller abspos child");
        assert_eq!(alone.height, 200.0, "the table alone");
        assert_eq!(after.y, alone.y + 80.0, "what follows the table in it moves");
        assert_eq!(padded.height, 200.0, "padding and border");
        assert_eq!(border_box.height, 200.0, "border-box");
        assert_eq!(percent.height, 200.0, "percentage insets");
        assert_eq!(max.height, 150.0, "max-height");
        assert_eq!(nested.height, 200.0, "a table with a caption, one level down");
        assert_eq!(top_only.height, 80.0, "only a top: shrinks to its table");
        assert_eq!(fixed.height, 200.0, "fixed");
    }

    /// An absolutely positioned box between a `top` and a `bottom` follows its containing block
    /// when a table resizes that block (CSS 2 §10.6.4), whatever the table in the box itself does.
    /// The shrinking table goes from 88px to 80px, the growing one from 96px to 144px; most
    /// containing blocks hold one of them and a 10px block.
    #[test]
    fn an_inset_sized_abspos_box_follows_its_containing_block_when_a_table_resizes_it() {
        let html = r#"<html><head><style>
            table { border-spacing: 0; }
            td { padding: 0; }
            td div { width: 10px; height: 20px; }
            .shrinks { border-collapse: collapse; border: 4px solid; }
            .shrinks td { border: 30px solid; }
            .grows { border-collapse: collapse; }
            .grows tr { height: 1in; }
            .grows td { border-top: 1in solid; width: 50px; }
            .cb { position: relative; }
            .ten { height: 10px; }
            .inset { position: absolute; top: 0; bottom: 0; width: 100px; }
            .tall { position: absolute; top: 0; height: 300px; width: 5px; }
          </style></head><body style="margin: 0">
          <div class="cb"><table class="shrinks"><tr><td><div></div></td></tr></table><div class="ten"></div>
            <div id="shrinks" class="inset"><table class="shrinks"><tr><td><div></div></td></tr></table></div>
          </div>
          <div class="cb"><table class="shrinks"><tr><td><div></div></td></tr></table><div class="ten"></div>
            <div id="tall" class="inset">
              <table class="shrinks"><tr><td><div></div></td></tr></table><div class="tall"></div>
            </div>
          </div>
          <div class="cb"><table class="shrinks"><tr><td><div></div></td></tr></table><div class="ten"></div>
            <div id="margins" class="inset" style="top: 5px; bottom: 5px; margin: 2px 0; padding: 3px 0">
              <table class="shrinks"><tr><td><div></div></td></tr></table>
            </div>
          </div>
          <div class="cb"><table class="shrinks"><tr><td><div></div></td></tr></table><div class="ten"></div>
            <div id="percent" class="inset" style="top: 10%; bottom: 10%">
              <table class="shrinks"><tr><td><div></div></td></tr></table>
            </div>
          </div>
          <div class="cb"><table class="shrinks"><tr><td><div></div></td></tr></table><div class="ten"></div>
            <div id="min" class="inset" style="min-height: 95px">
              <table class="shrinks"><tr><td><div></div></td></tr></table>
            </div>
          </div>
          <div class="cb" style="padding-bottom: 10px"><div>
            <table class="shrinks"><tr><td><div></div></td></tr></table>
            <div id="grandparent" class="inset"><table class="shrinks"><tr><td><div></div></td></tr></table></div>
          </div></div>
          <div class="cb"><table class="shrinks"><tr><td><div></div></td></tr></table>
            <div class="inset"><div id="nested" class="inset" style="bottom: 10px">
              <table class="shrinks"><tr><td><div></div></td></tr></table>
            </div></div>
          </div>
          <div class="cb"><table class="grows"><tr><td></td></tr></table>
            <div id="grows" class="inset"><table class="shrinks"><tr><td><div></div></td></tr></table></div>
          </div>
          <div class="cb" style="min-height: 200px"><table class="shrinks"><tr><td><div></div></td></tr></table>
            <div id="kept" class="inset"><table class="shrinks"><tr><td><div></div></td></tr></table></div>
          </div>
          <div class="cb"><table class="shrinks"><tr><td><div></div></td></tr></table>
            <div id="max_percent" class="inset" style="bottom: -20px; max-height: 100%">
              <table class="shrinks"><tr><td><div></div></td></tr></table>
            </div>
          </div>
          <div class="cb"><table class="shrinks"><tr><td><div></div></td></tr></table>
            <div id="max_half" class="inset" style="max-height: 50%">
              <table class="shrinks"><tr><td><div></div></td></tr></table>
            </div>
          </div>
          <table class="shrinks"><tr><td><div></div></td></tr></table>
          <div id="fixed" style="position: fixed; top: 0; bottom: 400px; width: 100px">
            <table class="grows"><tr><td></td></tr></table>
          </div>
        </body></html>"#;
        let ids = [
            "shrinks",
            "tall",
            "margins",
            "percent",
            "min",
            "grandparent",
            "nested",
            "grows",
            "kept",
            "max_percent",
            "max_half",
            "fixed",
        ];
        let [shrinks, tall, margins, percent, min, grandparent, nested, grows, kept, max_percent, max_half, fixed] =
            border_boxes(html, &ids)[..]
        else {
            unreachable!()
        };
        assert_eq!(shrinks.height, 90.0, "the containing block shrinks to 90px");
        assert_eq!(tall.height, 90.0, "with a taller abspos child");
        assert_eq!(margins.height, 76.0, "insets and margins come off");
        assert_eq!(percent.height, 72.0, "percentage insets, of the new height");
        assert_eq!(min.height, 95.0, "min-height");
        assert_eq!(grandparent.height, 90.0, "the containing block is not the parent");
        assert_eq!(nested.height, 70.0, "in another inset-sized box");
        assert_eq!(grows.height, 144.0, "the containing block grows");
        assert_eq!(kept.height, 200.0, "the containing block keeps its min-height");
        assert_eq!(max_percent.height, 80.0, "a percentage max-height, of the new height");
        assert_eq!(max_half.height, 40.0, "the same, below its insets");
        assert_eq!(fixed.height, 200.0, "fixed, in a body that shrinks");
    }

    /// The content of an ancestor at its `max-height` or `min-height` ends at the margin edge of
    /// its last in-flow child where that margin stays inside it, and at its border edge where the
    /// margin collapses through the ancestor (CSS 2 §8.3.1, §10.6.3). After the table shrinks from
    /// 88px to 80px, a table and a 10px block with a 40px bottom margin need 130px: a
    /// `max-height: 120px` box stays at 120px. The growing table goes from 96px to 144px.
    #[test]
    fn an_ancestor_at_its_limit_keeps_its_last_childs_bottom_margin() {
        let html = r#"<html><head><style>
            table { border-spacing: 0; }
            td { padding: 0; }
            td div { width: 10px; height: 20px; }
            .shrinks { border-collapse: collapse; border: 4px solid; }
            .shrinks td { border: 30px solid; }
            .grows { border-collapse: collapse; }
            .grows tr { height: 1in; }
            .grows td { border-top: 1in solid; width: 50px; }
            .margin { height: 10px; margin-bottom: 40px; }
            .tall { position: absolute; top: 0; height: 300px; width: 5px; }
          </style></head><body style="margin: 0">
          <div id="flow_root" style="display: flow-root; position: relative; max-height: 120px">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div class="margin"></div><div class="tall"></div>
          </div>
          <div id="flow_root_next" style="height: 5px"></div>
          <div id="alone" style="display: flow-root; max-height: 120px">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div class="margin"></div>
          </div>
          <div id="collapses" style="max-height: 120px">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div class="margin"></div>
          </div>
          <div id="collapses_next" style="height: 5px"></div>
          <div id="padded" style="max-height: 120px; padding-bottom: 5px">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div class="margin"></div>
          </div>
          <div id="bordered" style="max-height: 120px; border-bottom: 5px solid">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div class="margin"></div>
          </div>
          <div id="border_box" style="display: flow-root; max-height: 130px; padding: 5px 0; box-sizing: border-box">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div class="margin"></div>
          </div>
          <div id="overflow" style="overflow: hidden; max-height: 120px">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div class="margin"></div>
          </div>
          <div id="nested" style="display: flow-root; max-height: 120px">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div><div class="margin"></div></div>
          </div>
          <div id="column" style="display: flex; flex-direction: column; max-height: 120px">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div class="margin"></div>
          </div>
          <div id="grows_min" style="min-height: 160px">
            <table class="grows"><tr><td></td></tr></table><div class="margin"></div>
          </div>
          <div id="fold" style="display: flow-root; max-height: 95px">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
            <div style="margin-bottom: 40px"><div style="margin-bottom: -40px"><div style="height: 10px; margin-bottom: 30px"></div></div></div>
          </div>
          <div id="child_min" style="display: flow-root; max-height: 120px">
            <div style="min-height: 95px"><table class="shrinks"><tr><td><div></div></td></tr></table><div class="margin"></div></div>
          </div>
          <div id="child_above_min" style="display: flow-root; max-height: 134px">
            <div style="min-height: 60px"><table class="shrinks"><tr><td><div></div></td></tr></table><div class="margin"></div></div>
          </div>
          <div id="close_cap" style="display: flow-root; max-height: 134px">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div class="margin"></div>
          </div>
          <div id="close_cap_nested" style="display: flow-root; max-height: 134px">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div><div class="margin"></div></div>
          </div>
          <div id="close_cap_padded" style="max-height: 134px; padding-bottom: 5px">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div class="margin"></div>
          </div>
          <div id="empty_last" style="display: flow-root; min-height: 150px">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div class="margin"></div>
            <div style="margin-top: 20px; margin-bottom: 30px"></div>
          </div>
          <div id="empty_wrapper_last" style="display: flow-root; max-height: 134px">
            <table class="shrinks"><tr><td><div></div></td></tr></table><div class="margin"></div>
            <div><div style="margin-bottom: 30px"></div></div>
          </div>
          <div id="grows_max" style="display: flow-root; max-height: 140px">
            <table class="grows"><tr><td></td></tr></table><div class="margin"></div>
          </div>
          <div id="percent" style="display: flow-root; max-height: 120px; width: 400px">
            <table class="shrinks"><tr><td><div></div></td></tr></table>
            <div style="height: 10px; margin-bottom: 10%"></div>
          </div>
          <div id="child_min_percent" style="display: flow-root; max-height: 120px; width: 400px">
            <div style="min-height: 95px">
              <table class="shrinks"><tr><td><div></div></td></tr></table>
              <div style="height: 10px; margin-bottom: 10%"></div>
            </div>
          </div>
        </body></html>"#;
        let ids = [
            "flow_root",
            "flow_root_next",
            "alone",
            "collapses",
            "collapses_next",
            "padded",
            "bordered",
            "border_box",
            "overflow",
            "nested",
            "column",
            "grows_min",
            "fold",
            "child_min",
            "child_above_min",
            "close_cap",
            "close_cap_nested",
            "close_cap_padded",
            "empty_last",
            "empty_wrapper_last",
            "grows_max",
            "percent",
            "child_min_percent",
        ];
        let [flow_root, flow_root_next, alone, collapses, collapses_next, padded, bordered, border_box, overflow, nested, column, grows_min, fold, child_min, child_above_min, close_cap, close_cap_nested, close_cap_padded, empty_last, empty_wrapper_last, grows_max, percent, child_min_percent] =
            border_boxes(html, &ids)[..]
        else {
            unreachable!()
        };
        assert_eq!(flow_root.height, 120.0, "flow-root, with a taller abspos child");
        assert_eq!(flow_root_next.y, flow_root.y + 120.0, "what follows does not move");
        assert_eq!(alone.height, 120.0, "flow-root");
        assert_eq!(collapses.height, 90.0, "the margin collapses through it");
        assert_eq!(collapses_next.y, collapses.y + 130.0, "and stays below it");
        assert_eq!(padded.height, 125.0, "bottom padding");
        assert_eq!(bordered.height, 125.0, "bottom border");
        assert_eq!(border_box.height, 130.0, "border-box");
        assert_eq!(overflow.height, 120.0, "overflow: hidden");
        assert_eq!(nested.height, 120.0, "a margin collapsed through a child");
        assert_eq!(
            column.height, 120.0,
            "a flex column (with a cap closer to its content: GOS-637)"
        );
        assert_eq!(
            grows_min.height, 160.0,
            "the margin collapses through it, so it stays at its min-height"
        );
        assert_eq!(fold.height, 90.0, "margins of 40, -40 and 30 collapse to 0");
        assert_eq!(
            child_min.height, 95.0,
            "a child that comes down to its min-height keeps the margin in"
        );
        assert_eq!(child_above_min.height, 130.0, "a child that stays above its min-height");
        assert_eq!(close_cap.height, 130.0, "a cap between the old and new content height");
        assert_eq!(
            close_cap_nested.height, 130.0,
            "the same, the margin collapsed through a child"
        );
        assert_eq!(close_cap_padded.height, 135.0, "the same, with bottom padding");
        assert_eq!(
            empty_last.height, 150.0,
            "an empty last child the margins collapse through"
        );
        assert_eq!(empty_wrapper_last.height, 130.0, "the same, one level down");
        assert_eq!(grows_max.height, 140.0, "grows to its max-height");
        assert_eq!(percent.height, 120.0, "a percentage margin, of the width");
        assert_eq!(
            child_min_percent.height, 95.0,
            "the same, on a child that comes down to its min-height"
        );
    }

    /// A percentage `min-height` or `max-height` is of its containing block's used height, which
    /// that block's own `min-height` and `max-height` bound, percentages included (CSS 2 §10.7).
    /// The `height: 300px; max-height: 50%` block in a 400px one is 200px tall, so a
    /// `min-height: 50%` box in it with the shrinking table (88px to 80px) stays at 100px.
    #[test]
    fn a_percentage_limit_is_of_the_containing_blocks_bounded_height() {
        let html = r#"<html><head><style>
            table { border-spacing: 0; }
            td { padding: 0; }
            td div { width: 10px; height: 20px; }
            .shrinks { border-collapse: collapse; border: 4px solid; }
            .shrinks td { border: 30px solid; }
            .tall { position: absolute; top: 0; height: 300px; width: 5px; }
            .outer { height: 400px; }
          </style></head><body style="margin: 0">
          <div class="outer"><div style="height: 300px; max-height: 50%">
            <div id="max" style="position: relative; min-height: 50%">
              <table class="shrinks"><tr><td><div></div></td></tr></table><div class="tall"></div>
            </div>
          </div></div>
          <div class="outer"><div style="height: 300px; max-height: 50%">
            <div id="alone" style="min-height: 50%">
              <table class="shrinks"><tr><td><div></div></td></tr></table>
            </div>
          </div></div>
          <div class="outer"><div style="height: 300px; min-height: 80%">
            <div id="min" style="position: relative; min-height: 50%">
              <table class="shrinks"><tr><td><div></div></td></tr></table><div class="tall"></div>
            </div>
          </div></div>
          <div class="outer"><div style="height: 300px; max-height: 50%; padding: 10px 0; box-sizing: border-box">
            <div id="border_box" style="position: relative; min-height: 50%">
              <table class="shrinks"><tr><td><div></div></td></tr></table><div class="tall"></div>
            </div>
          </div></div>
          <div class="outer"><div style="height: 300px; max-height: 50%">
            <div id="capped" style="position: relative; max-height: 25%">
              <table class="shrinks"><tr><td><div></div></td></tr></table><div class="tall"></div>
            </div>
          </div></div>
          <div class="outer"><div style="height: 300px; max-height: 50%">
            <span id="inline_block" style="display: inline-block; height: 50%; width: 5px"></span>
          </div></div>
          <div style="position: relative; height: 380px; padding: 10px 0">
            <div style="position: absolute; top: 0; height: 100%; max-height: 50%; width: 100px">
              <div id="abspos" style="min-height: 50%"><table class="shrinks"><tr><td><div></div></td></tr></table></div>
            </div>
          </div>
          <div style="position: relative; height: 200px; padding: 50px 0">
            <div style="position: absolute; top: 0; height: 150px; max-height: 50%; width: 100px">
              <span id="abspos_line" style="display: inline-block; height: 50%; width: 5px"></span>
            </div>
          </div>
          <div class="outer"><div style="display: flex; flex-direction: column; height: 120px">
            <div id="column_item" style="height: 100px; max-height: 50%; flex-shrink: 0">
              <table class="shrinks"><tr><td><div></div></td></tr></table>
            </div>
          </div></div>
          <div style="height: 200px; padding: 20px 0">
            <div style="float: left; height: 300px; max-height: 50%; width: 50px">
              <span id="float_line" style="display: inline-block; height: 50%; width: 5px"></span>
            </div>
          </div>
          <div style="position: relative; height: 200px; padding-top: 0%">
            <div style="position: absolute; top: 0; height: 50%; width: 50px">
              <span id="percent_padding" style="display: inline-block; height: 50%; width: 5px"></span>
            </div>
          </div>
        </body></html>"#;
        let ids = [
            "max",
            "alone",
            "min",
            "border_box",
            "capped",
            "inline_block",
            "abspos",
            "abspos_line",
            "column_item",
            "float_line",
            "percent_padding",
        ];
        let [max, alone, min, border_box, capped, inline_block, abspos, abspos_line, column_item, float_line, percent_padding] =
            border_boxes(html, &ids)[..]
        else {
            unreachable!()
        };
        assert_eq!(max.height, 100.0, "max-height: 50%, with a taller abspos child");
        assert_eq!(alone.height, 100.0, "max-height: 50%");
        assert_eq!(min.height, 160.0, "min-height: 80%");
        assert_eq!(border_box.height, 90.0, "border-box");
        assert_eq!(capped.height, 50.0, "a percentage max-height of its own");
        assert_eq!(inline_block.height, 100.0, "a percentage height on a line");
        assert_eq!(
            abspos.height, 100.0,
            "an abspos block's percentages are of the padding box"
        );
        assert_eq!(abspos_line.height, 75.0, "the same for its max-height");
        assert_eq!(column_item.height, 60.0, "a flex column item's definite height");
        assert_eq!(float_line.height, 50.0, "a float's percentages are of the content box");
        assert_eq!(percent_padding.height, 50.0, "a 0% padding on the containing block");
    }

    /// A deep chain of blocks whose height, `min-height` and `max-height` are all percentages
    /// resolves each containing block once: asking for it per percentage took 3^depth steps.
    #[test]
    fn a_deep_chain_of_percentage_limits_resolves_in_linear_time() {
        let level = r#"<div style="height: 100%; min-height: 100%; max-height: 100%">"#;
        let html = format!(
            r#"<html><body style="margin: 0"><div style="height: 400px">{}<span id="x" style="display: inline-block; height: 50%; width: 5px"></span>{}</div></body></html>"#,
            level.repeat(16),
            "</div>".repeat(16)
        );
        let start = std::time::Instant::now();
        let [x] = border_boxes(&html, &["x"])[..] else {
            unreachable!()
        };
        assert_eq!(x.height, 200.0);
        assert!(start.elapsed().as_secs() < 10, "took {:?}", start.elapsed());
    }

    /// A root element made a table measures its percentage height from the viewport.
    #[test]
    fn a_root_tables_percentage_height_is_of_the_viewport() {
        let html = r#"<html id="root" style="display: table; height: 100%"><body>x</body></html>"#;
        let [root] = border_boxes(html, &["root"])[..] else {
            unreachable!()
        };
        assert_eq!(root.height, 600.0);
    }

    /// `html, body { height: 100% }` hands a table's percentage the viewport's height.
    #[test]
    fn a_tables_percentage_height_reaches_the_viewport_through_the_root() {
        let html = r#"<html style="height: 100%"><body style="height: 100%; margin: 0">
          <table id="full" style="height: 100%"><tr><td>x</td></tr></table>
        </body></html>"#;
        let [full] = border_boxes(html, &["full"])[..] else {
            unreachable!()
        };
        assert_eq!(full.height, 600.0);
    }

    /// Without a viewport the initial containing block has no definite height, so a percentage
    /// height at the root counts as `auto` (CSS 2 §10.5), and so does a table's percentage
    /// through it. A length on the way still gives a basis.
    #[test]
    fn a_tables_percentage_height_is_auto_through_the_root_without_a_viewport() {
        let html = r#"<html style="height: 100%"><head><style>
            table { border-spacing: 0; }
            td { padding: 0; }
            td div { width: 10px; height: 20px; }
          </style></head><body style="height: 100%; margin: 0">
          <table id="max" style="height: 200px; max-height: 10%"><tr><td><div></div></td></tr></table>
          <table id="full" style="height: 100%"><tr><td><div></div></td></tr></table>
          <table id="min" style="min-height: 100%"><tr><td><div></div></td></tr></table>
          <div style="height: 300px"><table id="px" style="height: 50%"><tr><td><div></div></td></tr></table></div>
        </body></html>"#;
        let ids = ["max", "full", "min", "px"];
        let [max, full, min, px] = border_boxes_in(html, &ids, None)[..] else {
            unreachable!()
        };
        assert_eq!(max.height, 200.0, "max-height is none");
        assert_eq!(full.height, 20.0, "height is auto: the rows' height");
        assert_eq!(min.height, 20.0, "min-height is 0");
        assert_eq!(px.height, 150.0, "50% of a 300px block");

        let root = r#"<html id="root" style="display: table; height: 100%"><body style="margin: 0"><div style="height: 20px; width: 10px"></div></body></html>"#;
        let [root] = border_boxes_in(root, &["root"], None)[..] else {
            unreachable!()
        };
        assert_eq!(root.height, 20.0, "a root table: auto");
    }

    /// A form control made `display: block` keeps its intrinsic width, as a replaced element does
    /// (CSS 2.1 §10.3.4), instead of filling its container: a block-level text field is as wide
    /// as an inline one. A width the page gives it, and a flex container's stretch, still apply.
    #[test]
    fn a_block_level_form_control_keeps_its_intrinsic_width() {
        let html = r#"<html><body style="margin: 0">
          <div><input id="inline"></div>
          <div><input id="input" style="display: block"></div>
          <div><select id="select" style="display: block"><option>aa</option></select></div>
          <div><textarea id="textarea" style="display: block"></textarea></div>
          <div><input id="full" style="display: block; width: 100%; box-sizing: border-box"></div>
          <div style="display: flex; flex-direction: column"><input id="column"></div>
        </body></html>"#;
        let [inline, input, select, textarea, full, column] =
            border_boxes(html, &["inline", "input", "select", "textarea", "full", "column"])[..]
        else {
            unreachable!()
        };
        assert_eq!(
            input.width, inline.width,
            "a block-level input is as wide as an inline one"
        );
        assert!(
            select.width < 200.0,
            "a block-level select fits its options, got {select:?}"
        );
        assert!(
            textarea.width < 400.0,
            "a block-level textarea is `cols` wide, got {textarea:?}"
        );
        assert_eq!(full.width, 800.0, "`width: 100%` still fills the container");
        assert_eq!(column.width, 800.0, "a column flex container still stretches it");
    }

    /// A script can nest `<optgroup>`s as deep as it likes. The select still finds its options
    /// when it is laid out, without running out of stack.
    #[test]
    fn a_select_with_deeply_nested_optgroups_is_laid_out() {
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout as _;
        use gosub_shared::attributes::Attributes;
        use gosub_shared::byte_stream::Location;

        let mut doc = html_compile::<Config>(r#"<body><select id="s"><option>top</option></select></body>"#);
        let mut parent = doc.node_by_named_id("s").expect("the select");
        let html = Some(gosub_html5::node::HTML_NAMESPACE);
        for _ in 0..5_000 {
            let group = doc.create_element("optgroup", html, Attributes::new(), Location::default());
            doc.attach_node(group, parent, None).expect("attached");
            parent = group;
        }
        let option = doc.create_element("option", html, Attributes::new(), Location::default());
        let text = doc.create_text("deep", Location::default());
        doc.attach_node(option, parent, None).expect("attached");
        doc.attach_node(text, option, None).expect("attached");
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());

        // A small stack stands for a deeper tree: the depth a page can reach is not bounded.
        let laid_out = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                let mut rt = RenderTree::new(Arc::new(GosubDocumentAdapter::<Config>::new(Arc::new(doc))));
                rt.parse().expect("a render tree");
                let viewport = crate::common::geo::Dimension::new(800.0, 600.0);
                !TaffyLayouter::new().layout(rt, Some(viewport), 1.0).arena.is_empty()
            })
            .expect("a thread")
            .join();
        assert!(matches!(laid_out, Ok(true)));
    }

    /// The same for `display: contents` elements, which the box tree and the counter walk
    /// splice away level by level.
    #[test]
    fn deeply_nested_display_contents_is_laid_out() {
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout as _;
        use gosub_shared::attributes::Attributes;
        use gosub_shared::byte_stream::Location;

        let mut doc = html_compile::<Config>(
            r#"<style>.c { display: contents; counter-increment: n } li::before { content: counter(n) }</style>
            <body><ol id="o"></ol></body>"#,
        );
        let mut parent = doc.node_by_named_id("o").expect("the list");
        let html = Some(gosub_html5::node::HTML_NAMESPACE);
        for _ in 0..5_000 {
            let mut attributes = Attributes::new();
            attributes.insert("class".to_string(), "c".to_string());
            let div = doc.create_element("div", html, attributes, Location::default());
            doc.attach_node(div, parent, None).expect("attached");
            parent = div;
        }
        let item = doc.create_element("li", html, Attributes::new(), Location::default());
        doc.attach_node(item, parent, None).expect("attached");
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());

        // as above: a small stack for a deeper tree
        let laid_out = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                let mut rt = RenderTree::new(Arc::new(GosubDocumentAdapter::<Config>::new(Arc::new(doc))));
                rt.parse().expect("a render tree");
                let viewport = crate::common::geo::Dimension::new(800.0, 600.0);
                !TaffyLayouter::new().layout(rt, Some(viewport), 1.0).arena.is_empty()
            })
            .expect("a thread")
            .join();
        assert!(matches!(laid_out, Ok(true)));
    }

    /// An inline box is broken around a block inside it (CSS 2.1 §9.2.1.1): the block starts on a
    /// line of its own at the containing block's left edge, and what follows it goes below. It
    /// was laid out as a flex item of the inline box, beside the text before it, so an input
    /// made `display: block` inside a `<label>` sat next to the label text.
    #[test]
    fn an_inline_is_broken_around_a_block_inside_it() {
        let html = r#"<html><body style="margin: 0; font-family: monospace; font-size: 16px">
          <label id="l">Name <div id="d" style="height: 20px">x</div> <span id="t">tail</span></label>
          <p><label>Date <input id="i" style="display: block"></label></p>
          <div id="w"><span>Wrapped <label>in two <div id="nd">nested</div></label></span></div>
          <p><label id="l3">Plain <input id="i3"></label></p>
        </body></html>"#;
        // A `<div>` start tag closes an open `<p>`, so the nested case sits in a `<div>`.
        let [d, t, i, w, nd, l3, i3] = border_boxes(html, &["d", "t", "i", "w", "nd", "l3", "i3"])[..] else {
            unreachable!()
        };

        assert!(
            d.x < 0.5 && d.y >= 15.0,
            "the block goes under the label text, got {d:?}"
        );
        assert!(
            (d.width - 800.0).abs() < 0.5,
            "the block is as wide as the body, got {d:?}"
        );
        assert!(
            t.x < 0.5 && t.y >= d.y + d.height - 0.5,
            "the text after the block starts a line below it, got {t:?}"
        );
        assert!(i.x < 0.5, "a block input goes under its label text, got {i:?}");
        assert!(
            nd.x < 0.5 && nd.y >= w.y + 15.0,
            "an inline around the label is broken too, got {nd:?} in {w:?}"
        );
        assert!(
            (i3.y - l3.y).abs() < 0.5 && i3.x > 0.0,
            "an inline input stays beside its label text, got {l3:?} and {i3:?}"
        );
    }

    /// A space after an empty inline element collapses into the one before it, in an element
    /// laid out in its parent's line as much as anywhere. Wikipedia's main-menu label
    /// (`<label><span class="icon"></span> <span>Main menu</span></label>` after a space) kept
    /// both and moved its text a space to the right.
    #[test]
    fn a_flattened_inline_collapses_a_space_after_an_empty_element() {
        let x_of_word = |inner: &str| {
            let html = format!(
                r#"<html><body style="margin: 0; font-family: monospace; font-size: 16px">
                  <p>Menu <label>{inner}<span id="w">word</span></label></p>
                </body></html>"#
            );
            border_boxes(&html, &["w"])[0].x
        };
        let with_icon = x_of_word("<span></span> ");
        let without = x_of_word("");
        assert!(
            (with_icon - without).abs() < 0.5,
            "one space before the word either way, got {with_icon} and {without}"
        );
    }

    /// An inline-block is a block container inside (CSS Display 3 §2: `inline flow-root`), so
    /// its block children stack. It was mapped onto a non-wrapping flex row, which put them
    /// side by side: Beacon's "did you mean" box showed its label, title and address on one line.
    #[test]
    fn an_inline_blocks_block_children_stack() {
        let html = r#"<html><body style="margin: 0; font-family: monospace; font-size: 16px">
          before <span id="ib" style="display: inline-block; padding: 4px"><div id="a">first line</div><div id="b">second</div></span> after
        </body></html>"#;
        let [ib, a, b] = border_boxes(html, &["ib", "a", "b"])[..] else {
            unreachable!()
        };

        assert!(
            b.y >= a.y + a.height - 0.5,
            "the second block goes under the first, got {a:?} and {b:?}"
        );
        assert!(
            (a.x - b.x).abs() < 0.5,
            "both start at the content edge, got {a:?} and {b:?}"
        );
        // Shrink-to-fit: as wide as the longer child, not the line.
        assert!(
            ib.width < 400.0 && (ib.width - (a.width + 8.0)).abs() < 1.0,
            "the inline-block wraps its widest child, got {ib:?} around {a:?}"
        );
        assert!(ib.x > 0.0, "it stays on the line after \"before\", got {ib:?}");
    }

    /// A `flow-root` establishes a block formatting context (css-display-3 §2.2): it grows to
    /// contain its floats, and its first child's top margin stays inside it instead of collapsing
    /// through. A plain block next to it shows both going the other way.
    #[test]
    fn a_flow_root_contains_its_floats_and_keeps_its_childs_margin() {
        let html = r#"<html><body style="margin: 0">
          <div id="root" style="display: flow-root"><div style="float: left; width: 50px; height: 40px"></div></div>
          <div id="plain"><div style="float: left; width: 50px; height: 40px"></div></div>
          <div id="m-root" style="display: flow-root; margin-top: 100px"><div id="m-root-child" style="margin-top: 10px; height: 5px"></div></div>
          <div id="m-plain" style="margin-top: 100px"><div id="m-plain-child" style="margin-top: 10px; height: 5px"></div></div>
        </body></html>"#;
        let [root, plain, m_root, m_root_child, m_plain, m_plain_child] = border_boxes(
            html,
            &["root", "plain", "m-root", "m-root-child", "m-plain", "m-plain-child"],
        )[..] else {
            unreachable!()
        };

        assert!(
            (root.height - 40.0).abs() < 0.5,
            "the flow-root grows to its float, got {root:?}"
        );
        assert!(plain.height < 0.5, "a plain block does not, got {plain:?}");

        assert!(
            (m_root_child.y - m_root.y - 10.0).abs() < 0.5,
            "the child's margin stays inside the flow-root, got {m_root:?} around {m_root_child:?}"
        );
        assert!(
            (m_plain_child.y - m_plain.y).abs() < 0.5,
            "in a plain block it collapses through, got {m_plain:?} around {m_plain_child:?}"
        );
    }

    /// The children of a `display: contents` element are laid out as children of its parent
    /// (css-display-3 §2.5): inside a flex container they are flex items, side by side, and the
    /// wrapper's padding has no box to apply to.
    #[test]
    fn a_contents_wrappers_children_are_its_parents_flex_items() {
        let html = r#"<html><body style="margin: 0">
          <div id="row" style="display: flex">
            <div id="a" style="width: 50px; height: 20px"></div>
            <div style="display: contents; padding: 30px"><div id="b" style="width: 50px; height: 20px"></div><div id="c" style="width: 50px; height: 20px"></div></div>
          </div>
        </body></html>"#;
        let [row, a, b, c] = border_boxes(html, &["row", "a", "b", "c"])[..] else {
            unreachable!()
        };

        assert!(
            (a.y - b.y).abs() < 0.5 && (b.y - c.y).abs() < 0.5,
            "all three share the flex row, got {a:?} {b:?} {c:?}"
        );
        assert!(
            (b.x - 50.0).abs() < 0.5 && (c.x - 100.0).abs() < 0.5,
            "one after the other with no padding in between, got {b:?} {c:?}"
        );
        assert!((row.height - 20.0).abs() < 0.5, "the row is one item tall, got {row:?}");
    }

    /// Inside a line, a `display: contents` span leaves its content on the line, in order.
    #[test]
    fn a_contents_span_keeps_its_content_on_the_line() {
        let html = r#"<html><body style="margin: 0; font-family: monospace; font-size: 16px">
          <p><i id="a">a</i> <span style="display: contents">b <b id="c">c</b></span> <i id="d">d</i></p>
        </body></html>"#;
        let [a, c, d] = border_boxes(html, &["a", "c", "d"])[..] else {
            unreachable!()
        };

        assert!(
            (a.y - c.y).abs() < 0.5 && (c.y - d.y).abs() < 0.5,
            "one line, got {a:?} {c:?} {d:?}"
        );
        assert!(a.x < c.x && c.x < d.x, "in document order, got {a:?} {c:?} {d:?}");
    }

    /// `height` does not apply to a non-replaced inline box (CSS 2 §10.6.1), so a percentage on
    /// one is not turned into the block's height: the span stays one line tall.
    #[test]
    fn a_percentage_height_on_an_inline_span_is_ignored() {
        let html = r#"<html><body style="margin: 0; font-size: 16px">
          <div style="height: 100px"><span id="s" style="height: 100%">text</span></div>
        </body></html>"#;
        let [s] = border_boxes(html, &["s"])[..] else {
            unreachable!()
        };
        assert!(s.height < 50.0, "one line, not the block's 100px, got {s:?}");
    }

    /// An absolutely positioned inline-block's percentage height is taken of its containing block,
    /// the positioned ancestor (CSS 2 §10.1, here 300px), not of the block its line is in.
    #[test]
    fn a_percentage_height_on_an_abspos_line_item_is_of_its_containing_block() {
        let html = r#"<html><body style="margin: 0">
          <div style="position: relative; height: 300px"><div style="height: 100px"><span id="p" style="position: absolute; display: inline-block; width: 50px; height: 50%"></span></div></div>
        </body></html>"#;
        let [p] = border_boxes(html, &["p"])[..] else {
            unreachable!()
        };
        assert!(
            (p.height - 150.0).abs() < 0.5,
            "50% of the 300px containing block, got {p:?}"
        );
    }

    /// A box measured against an absolutely positioned ancestor that was itself corrected takes
    /// its percentage of the corrected size: the outer box is 50% of 300px, the inner one 50% of
    /// that, through a static wrapper that is neither box's containing block.
    #[test]
    fn a_nested_abspos_percentage_follows_its_corrected_ancestor() {
        let html = r#"<html><body style="margin: 0">
          <div style="position: relative; height: 300px"><div style="height: 100px"><span id="outer" style="position: absolute; display: inline-block; width: 50px; height: 50%"><div style="height: 20px"><div id="inner" style="position: absolute; width: 10px; height: 50%"></div></div></span></div></div>
        </body></html>"#;
        let [outer, inner] = border_boxes(html, &["outer", "inner"])[..] else {
            unreachable!()
        };
        assert!((outer.height - 150.0).abs() < 0.5, "50% of 300px, got {outer:?}");
        assert!(
            (inner.height - 75.0).abs() < 0.5,
            "50% of the outer 150px, got {inner:?}"
        );
    }

    /// A line inside an inline box is still in the block around it: a percentage height on an
    /// inline-block inside a plain `<span>` resolves against that block, not the span's auto height.
    #[test]
    fn a_percentage_height_inside_an_inline_span_resolves_against_the_block() {
        let html = r#"<html><body style="margin: 0">
          <div style="height: 100px"><span><span id="a" style="display: inline-block; width: 50px; height: 100%"></span></span></div>
        </body></html>"#;
        let [a] = border_boxes(html, &["a"])[..] else {
            unreachable!()
        };
        assert!((a.height - 100.0).abs() < 0.5, "100% of the 100px block, got {a:?}");
    }

    /// A block whose percentage height resolves against a definite parent is definite too, so a
    /// line item's percentage resolves through it: 100% of 50% of 300px.
    #[test]
    fn a_percentage_height_resolves_through_a_percentage_height_block() {
        let html = r#"<html><body style="margin: 0">
          <div style="height: 300px"><div style="height: 50%"><span id="b" style="display: inline-block; width: 50px; height: 100%"></span></div></div>
        </body></html>"#;
        let [b] = border_boxes(html, &["b"])[..] else {
            unreachable!()
        };
        assert!((b.height - 150.0).abs() < 0.5, "100% of a 150px block, got {b:?}");
    }

    /// A line item's percentage height that rests on the viewport, through percentage heights up
    /// to the root, follows a resize that only recomputes geometry (`relayout`).
    #[test]
    fn a_viewport_based_line_percentage_follows_a_relayout() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout as _;

        let html = r#"<html style="height: 100%"><body style="margin: 0; height: 100%">
          <div style="height: 50%"><span id="c" style="display: inline-block; width: 50px; height: 100%"></span></div>
        </body></html>"#;
        let rt = parse_to_rendertree(html);
        let doc = rt.doc.clone();
        let mut layouter = TaffyLayouter::new();
        let mut tree = layouter.layout(
            rt,
            Some(Dimension {
                width: 800.0,
                height: 600.0,
            }),
            1.0,
        );
        let height = |tree: &crate::layouter::LayoutTree| {
            tree.arena
                .values()
                .find(|el| {
                    doc.get_node_by_id(el.dom_node_id).is_some_and(|n| match n.node_type {
                        crate::common::document::node::NodeType::Element(ref d) => {
                            d.attributes.get("id").is_some_and(|v| v == "c")
                        }
                        _ => false,
                    })
                })
                .expect("#c in the layout tree")
                .box_model
                .border_box
                .height
        };
        assert!(
            (height(&tree) - 300.0).abs() < 0.5,
            "50% of 600px, got {}",
            height(&tree)
        );
        layouter.relayout(
            &mut tree,
            Some(Dimension {
                width: 800.0,
                height: 400.0,
            }),
        );
        assert!(
            (height(&tree) - 200.0).abs() < 0.5,
            "50% of 400px, got {}",
            height(&tree)
        );
    }

    /// A replaced box keeps its intrinsic size between opposing insets: with `width: auto` the
    /// insets are over-constrained and the end one is ignored (CSS 2 §10.3.8, §10.6.5) - unless
    /// the margins on that axis are `auto`, which then split what is left and center the box.
    /// Stretching is for non-replaced boxes, and the semi-replaced `<input>`.
    #[test]
    fn a_replaced_box_keeps_its_size_between_opposing_insets() {
        use crate::common::geo::Dimension;
        use crate::common::MediaStore;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout;
        use base64::Engine;
        use gosub_fontmanager::ParleyFontSystem;
        use image::ImageEncoder;
        use parking_lot::Mutex;

        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&[255; 100 * 20 * 4], 100, 20, image::ExtendedColorType::Rgba8)
            .expect("encode");
        let src = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        );
        let html = format!(
            r#"<html><body style="margin: 0">
              <div style="position: relative; width: 100px; height: 100px">
                <img id="wide" src="{src}" style="position: absolute; left: -25px; right: -25px; top: 0">
              </div>
              <div style="position: relative; width: 400px; height: 100px">
                <img id="narrow" src="{src}" style="position: absolute; left: 0; right: 0; top: 0; bottom: 0">
              </div>
              <div style="position: relative; width: 400px; height: 100px">
                <input id="input" style="position: absolute; left: 0; right: 0; top: 0">
              </div>
              <div style="position: relative; width: 400px; height: 100px">
                <img id="centered" src="{src}" style="position: absolute; left: 0; right: 0; top: 0;
                  margin: 0 auto">
              </div>
              <div style="position: relative; width: 400px; height: 100px">
                <img id="centered-sized" src="{src}" style="position: absolute; left: 0; right: 0; top: 0;
                  height: 20px; margin: 0 auto">
              </div>
              <div style="position: relative; width: 400px; height: 100px">
                <img id="middle" src="{src}" style="position: absolute; left: 0; top: 0; bottom: 0;
                  margin: auto 0">
              </div>
              <div style="position: relative; width: 400px; height: 100px">
                <img id="pushed" src="{src}" style="position: absolute; left: 0; right: 10px; top: 0;
                  margin-left: auto">
              </div>
              <div style="position: relative; width: 200px; height: 100px">
                <div style="width: 400px">
                  <img id="sized" src="{src}" style="position: absolute; left: 0; right: 0; top: 0;
                    width: 100px; margin: 0 auto">
                </div>
              </div>
              <div style="position: relative; width: 400px; height: 100px">
                <div style="width: 200px">
                  <img id="percent" src="{src}" style="position: absolute; left: 0; right: 0; top: 0;
                    margin-left: auto; margin-right: 10%">
                </div>
              </div>
            </body></html>"#
        );

        let mut doc = html_compile::<Config>(&html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        let root = adapter.doc.root();
        let ids = [
            "wide",
            "narrow",
            "input",
            "centered",
            "centered-sized",
            "middle",
            "pushed",
            "sized",
            "percent",
        ]
        .map(|id| find_node_by_id_attr(&adapter.doc, root, id).expect(id));
        let mut render_tree = RenderTree::new(Arc::new(adapter));
        render_tree.parse().expect("render tree");
        let store = Arc::new(MediaStore::new());
        store.set_synchronous_fetch(true);
        let mut layouter =
            TaffyLayouter::with_font_system_and_media_store(Arc::new(Mutex::new(ParleyFontSystem::new())), store);
        let layout_tree = layouter.layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);
        let [wide, narrow, input, centered, centered_sized, middle, pushed, sized, percent] = ids.map(|dom| {
            let b = layout_tree
                .arena
                .values()
                .find(|el| el.dom_node_id == dom)
                .expect("laid out")
                .box_model
                .border_box;
            (b.x, b.y, b.width, b.height)
        });
        // `left` wins over `right`; the size is the image's own.
        assert_eq!(wide, (-25.0, 0.0, 100.0, 20.0));
        assert_eq!(narrow, (0.0, 100.0, 100.0, 20.0));
        assert_eq!((input.0, input.2), (0.0, 400.0));
        // `auto` margins take up what the image leaves: 150px either side, 40px above and below.
        assert_eq!(centered, (150.0, 300.0, 100.0, 20.0));
        assert_eq!(centered_sized, (150.0, 400.0, 100.0, 20.0));
        assert_eq!(middle, (0.0, 540.0, 100.0, 20.0));
        // One `auto` margin takes all of it.
        assert_eq!(pushed, (290.0, 600.0, 100.0, 20.0));
        // Centered in the containing block, not in the wider parent taffy measured from.
        assert_eq!(sized, (50.0, 700.0, 100.0, 20.0));
        // A percentage margin is of the containing block too: 10% of 400px.
        assert_eq!(percent, (260.0, 800.0, 100.0, 20.0));
    }

    /// An absolutely positioned box whose percentage width was rebased onto its containing block
    /// follows a resize that only recomputes geometry (`relayout`): the rebased length is of the
    /// old width, so the tree has to be built again. In a line and below a static block alike.
    #[test]
    fn a_rebased_abspos_width_follows_a_relayout() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout as _;

        let html = r#"<html><body style="margin: 0">
          <div style="position: relative; padding: 0 20px">Foo <b>x</b>
            <span id="line" style="position: absolute; top: 0; left: 0; height: 10px; width: 100%"></span>
          </div>
          <div style="position: relative; padding: 0 20px"><div>
            <div id="block" style="position: absolute; top: 0; left: 0; height: 10px; width: 100%"></div>
          </div></div>
        </body></html>"#;
        let rt = parse_to_rendertree(html);
        let doc = rt.doc.clone();
        let mut layouter = TaffyLayouter::new();
        let mut tree = layouter.layout(
            rt,
            Some(Dimension {
                width: 800.0,
                height: 600.0,
            }),
            1.0,
        );
        let width = |tree: &crate::layouter::LayoutTree, id: &str| {
            tree.arena
                .values()
                .find(|el| {
                    doc.get_node_by_id(el.dom_node_id).is_some_and(|n| match n.node_type {
                        crate::common::document::node::NodeType::Element(ref d) => {
                            d.attributes.get("id").is_some_and(|v| v == id)
                        }
                        _ => false,
                    })
                })
                .expect("in the layout tree")
                .box_model
                .border_box
                .width
        };
        assert_eq!((width(&tree, "line"), width(&tree, "block")), (800.0, 800.0));
        layouter.relayout(
            &mut tree,
            Some(Dimension {
                width: 900.0,
                height: 600.0,
            }),
        );
        assert_eq!((width(&tree, "line"), width(&tree, "block")), (900.0, 900.0));
    }

    /// A resize that moves a rebased box without resizing it keeps the tree, and the box still
    /// lands where its insets put it at the new size.
    #[test]
    fn a_rebased_abspos_box_that_only_moves_follows_a_relayout() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout as _;

        let html = r#"<html style="height: 100%"><body style="margin: 0; height: 100%">
          <div style="position: relative; height: 100%">
            <span id="c" style="position: absolute; left: 0; width: 10px; top: 50%; bottom: calc(50% - 30px)"></span>
          </div>
        </body></html>"#;
        let rt = parse_to_rendertree(html);
        let doc = rt.doc.clone();
        let mut layouter = TaffyLayouter::new();
        let mut tree = layouter.layout(
            rt,
            Some(Dimension {
                width: 800.0,
                height: 600.0,
            }),
            1.0,
        );
        let top_and_height = |tree: &crate::layouter::LayoutTree| {
            let b = tree
                .arena
                .values()
                .find(|el| {
                    doc.get_node_by_id(el.dom_node_id).is_some_and(|n| match n.node_type {
                        crate::common::document::node::NodeType::Element(ref d) => {
                            d.attributes.get("id").is_some_and(|v| v == "c")
                        }
                        _ => false,
                    })
                })
                .expect("#c in the layout tree")
                .box_model
                .border_box;
            (b.y, b.height)
        };
        assert_eq!(top_and_height(&tree), (300.0, 30.0));
        layouter.relayout(
            &mut tree,
            Some(Dimension {
                width: 800.0,
                height: 700.0,
            }),
        );
        assert_eq!(top_and_height(&tree), (350.0, 30.0));
    }

    /// A percentage height on an inline-level box resolves against the block it sits in, through
    /// the anonymous line box the layouter puts around it. Taken from WPT
    /// `max-height-applies-to-017` and `intrinsic-percent-replaced-021`, which an inline-block
    /// laid out as a block container first exposed: its children moved into line boxes.
    #[test]
    fn a_percentage_height_on_the_line_resolves_against_the_block() {
        let html = r#"<html><body style="margin: 0">
          <div id="block" style="height: 100px"><span id="a" style="display: inline-block; width: 50px; height: 100%"></span></div>
          <div id="ib" style="display: inline-block; height: 200px; max-height: 80px; padding: 5px; box-sizing: border-box"><span id="b" style="display: inline-block; width: 50px; height: 50%"></span></div>
        </body></html>"#;
        let [a, b] = border_boxes(html, &["a", "b"])[..] else {
            unreachable!()
        };
        assert!((a.height - 100.0).abs() < 0.5, "100% of a 100px block, got {a:?}");
        // max-height 80px, less 10px of padding under border-box: a 70px content box.
        assert!((b.height - 35.0).abs() < 0.5, "50% of a 70px content box, got {b:?}");
    }

    /// The items on a line share a baseline (CSS 2 §10.8.1). An inline-block's is the baseline of
    /// its last line box, so text after a three-line box sits level with its last line. Every
    /// item used to sit at the top of the line instead, which put "after" level with "one".
    #[test]
    fn text_after_an_inline_block_sits_on_its_last_line() {
        let html = r#"<html><body style="margin: 0; font-family: monospace; font-size: 16px">
          <div>before <span id="ib" style="display: inline-block">one<br>two<br>three</span> <span id="after">after</span></div>
        </body></html>"#;
        let [ib, after] = border_boxes(html, &["ib", "after"])[..] else {
            unreachable!()
        };
        // Same font throughout, so equal baselines mean equal bottoms.
        assert!(
            (after.y + after.height - (ib.y + ib.height)).abs() < 1.0,
            "\"after\" ends where the box's last line does, got {after:?} beside {ib:?}"
        );
        assert!(
            ib.y.abs() < 1.0,
            "the box itself is the tallest thing on the line, got {ib:?}"
        );
    }

    /// An inline-block with no line boxes has its bottom margin edge as its baseline, so text
    /// beside an empty 50px box sits on the box's bottom - unless the box asks for `top`.
    #[test]
    fn an_empty_inline_block_puts_its_baseline_at_its_bottom() {
        let html = r#"<html><body style="margin: 0; font-family: monospace; font-size: 16px">
          <div><span id="box" style="display: inline-block; width: 20px; height: 50px"></span><span id="t">text</span></div>
          <div><span id="top" style="display: inline-block; width: 20px; height: 50px; vertical-align: top"></span><span id="t2">text</span></div>
        </body></html>"#;
        let [boxed, t, top, t2] = border_boxes(html, &["box", "t", "top", "t2"])[..] else {
            unreachable!()
        };
        assert!(boxed.y.abs() < 0.5, "the box sets the line's top, got {boxed:?}");
        assert!(
            t.y > boxed.y + 25.0 && t.y + t.height > boxed.y + boxed.height,
            "the text sits on the box's bottom edge, its descent below it, got {t:?} beside {boxed:?}"
        );
        assert!(
            (t2.y - top.y).abs() < 0.5,
            "vertical-align: top is not baseline-aligned, got {t2:?} beside {top:?}"
        );
    }

    /// A larger font on the same line moves the smaller text down to share its baseline.
    #[test]
    fn mixed_font_sizes_share_a_baseline() {
        let html = r#"<html><body style="margin: 0; font-family: monospace; font-size: 16px">
          <div><span id="small">small</span> <span id="big" style="font-size: 40px">big</span></div>
        </body></html>"#;
        let [small, big] = border_boxes(html, &["small", "big"])[..] else {
            unreachable!()
        };
        assert!(
            small.y > big.y + 10.0,
            "the small text drops to the big text's baseline, got {small:?} beside {big:?}"
        );
    }

    /// Text after a link that wraps continues on the link's last line. A link was laid out as one
    /// box, so a title wrapping onto two lines made it a two-line rectangle and pushed what came
    /// after it to a third: the " (site)" after a long Hacker News title sat on a line of its own.
    #[test]
    fn text_after_a_wrapped_link_continues_its_last_line() {
        let html = r#"<html><body style="margin: 0; font-family: monospace; font-size: 16px">
          <div style="width: 300px"><span class="titleline"><a id="title" href="/x">Show HN: a title that is long enough to wrap onto a second line</a><span id="site"> (<a href="/from"><span>example.com</span></a>)</span></span></div>
        </body></html>"#;
        let [title, site] = border_boxes(html, &["title", "site"])[..] else {
            unreachable!()
        };
        assert!(title.height > 20.0, "the title wraps, got {title:?}");
        assert!(
            site.y < title.y + title.height,
            "the site starts on the title's last line, not below it, got {site:?} after {title:?}"
        );
        assert!(site.x > 0.0, "the site follows the title's last word, got {site:?}");
    }

    /// A line breaks only at a space. `(` and the link straight after it touch, so they stay on
    /// one line together; each was its own flex item, and the line broke between them.
    #[test]
    fn touching_text_does_not_break_apart() {
        let html = r#"<html><body style="margin: 0; font-family: monospace; font-size: 16px">
          <div style="width: 300px">words to fill this line up <span id="open">(</span><a id="site" href="/x">site.example</a>) more</div>
          <div id="second" style="width: 300px">aaaa <a id="b" href="/b">bbbb</a> cccc dddd eeee ffff gggg hhhh iiii jjjj kkkk</div>
        </body></html>"#;
        let [open, site, second, b] = border_boxes(html, &["open", "site", "second", "b"])[..] else {
            unreachable!()
        };
        assert!(
            (open.y - site.y).abs() < 0.5,
            "the ( and the link share a line, got {open:?} and {site:?}"
        );
        assert!(
            (open.x + open.width - site.x).abs() < 0.5,
            "the link follows the ( directly, got {open:?} and {site:?}"
        );
        assert!(
            (b.y - second.y).abs() < 0.5 && b.x > 0.0 && second.height > 30.0,
            "the second block wraps at its spaces and keeps the link on its first line, got {b:?} in {second:?}"
        );
    }

    /// The space at the end of a line is removed, so it does not make the line taller. Hacker
    /// News sets its small site name in a span that starts with that space; when the site
    /// wraps after a long title, the space ends the title's line, and moved down to share the
    /// title's baseline it pushed the site's line 4px further down.
    #[test]
    fn a_space_ending_a_line_does_not_make_it_taller() {
        let html = r#"<html><body style="margin: 0; font-family: Verdana, sans-serif">
          <table><tr><td style="width: 360px; font-size: 11pt; line-height: 14pt"><span><a id="title" href="/x">The tilde in your PATH may not be your HOME</a><span style="font-size: 8pt"> (<a href="/f"><span id="site">disconnect3d.pl</span></a>)</span></span></td></tr></table>
        </body></html>"#;
        let [title, site] = border_boxes(html, &["title", "site"])[..] else {
            unreachable!()
        };
        assert!(
            site.y > title.y + 1.0,
            "the site wraps onto a line of its own, got {site:?} after {title:?}"
        );
        // Its line starts where the title's ends: the site sits as far into it as it does on a
        // line that starts after a `<br>`, below the top by what the strut's ascent has over its own.
        let broken = r#"<html><body style="margin: 0; font-family: Verdana, sans-serif">
          <table><tr><td style="width: 360px; font-size: 11pt; line-height: 14pt"><a id="title" href="/x">The tilde</a><br><span style="font-size: 8pt"><span id="site">disconnect3d.pl</span></span></td></tr></table>
        </body></html>"#;
        let [line_top, own] = border_boxes(broken, &["title", "site"])[..] else {
            unreachable!()
        };
        let into_line = own.y - (line_top.y + line_top.height);
        assert!(
            (site.y - (title.y + title.height) - into_line).abs() < 0.5,
            "the site's line starts where the title's ends, got {site:?} after {title:?}, {into_line} into it"
        );
    }

    /// Every line box starts with a strut in its block's font (CSS 2 §10.8.1). So text in that
    /// font adds nothing to a line's height or baseline: a line of boxes alone is as tall as the
    /// same line with a letter in it, and its boxes sit where they do there.
    #[test]
    fn a_line_without_text_is_as_tall_as_its_strut() {
        let boxes = [
            (
                "small",
                r#"<span id="b" style="display: inline-block; width: 12px; height: 10px"></span>"#,
            ),
            (
                "tall",
                r#"<span id="b" style="display: inline-block; width: 12px; height: 40px"></span>"#,
            ),
            (
                "with margin",
                r#"<span id="b" style="display: inline-block; width: 12px; height: 10px; margin: 3px 0 5px"></span>"#,
            ),
            (
                "top",
                r#"<span id="b" style="display: inline-block; width: 12px; height: 10px; vertical-align: top"></span>"#,
            ),
            (
                "bottom",
                r#"<span id="b" style="display: inline-block; width: 12px; height: 10px; vertical-align: bottom"></span>"#,
            ),
            (
                "middle",
                r#"<span id="b" style="display: inline-block; width: 12px; height: 10px; vertical-align: middle"></span>"#,
            ),
            ("small text", r#"<span id="b" style="font-size: 10px">small</span>"#),
            (
                "two",
                r#"<span id="b" style="display: inline-block; width: 12px; height: 10px"></span><span style="display: inline-block; width: 12px; height: 30px"></span>"#,
            ),
        ];
        let blocks = [
            ("16px", "font-size: 16px"),
            ("40px", "font-size: 40px"),
            ("line-height 1.5", "font-size: 16px; line-height: 1.5"),
            ("line-height 30px", "font-size: 16px; line-height: 30px"),
            ("line-height 8px", "font-size: 16px; line-height: 8px"),
            ("padding, border", "font-size: 16px; padding: 4px; border: 3px solid"),
        ];
        for (what, inline) in boxes {
            for (block_name, block) in blocks {
                for cell in [false, true] {
                    let html = |extra: &str| {
                        let p = format!(r#"<div id="p" style="{block}">{inline}{extra}</div>"#);
                        let p = if cell {
                            format!("<table><tr><td>{p}</td></tr></table>")
                        } else {
                            p
                        };
                        format!(r#"<html><body style="margin: 0; font-family: sans-serif">{p}</body></html>"#)
                    };
                    let [alone_p, alone_b] = border_boxes(&html(""), &["p", "b"])[..] else {
                        unreachable!()
                    };
                    let [text_p, text_b] = border_boxes(&html("x"), &["p", "b"])[..] else {
                        unreachable!()
                    };
                    let case = format!("{what} in {block_name}{}", if cell { " in a cell" } else { "" });
                    assert!(
                        (alone_p.height - text_p.height).abs() < 0.5,
                        "{case}: as tall as with text, got {} and {}",
                        alone_p.height,
                        text_p.height
                    );
                    assert!(
                        (alone_b.y - text_b.y).abs() < 0.5,
                        "{case}: where it is with text, got {alone_b:?} and {text_b:?}"
                    );
                }
            }
        }
    }

    /// A line of only empty inline boxes and collapsed spaces is zero-height, strut and all
    /// (CSS 2 §9.4.2). An inline box with padding, a replaced box or an inline-block still
    /// makes a line.
    #[test]
    fn a_line_of_nothing_has_no_height() {
        const LINE: f64 = -1.0;
        let cases = [
            ("empty anchor", r#"<div id="p"><a name="x"></a></div>"#, 0.0),
            ("empty span", r#"<div id="p"><span></span></div>"#, 0.0),
            ("spaces around", r#"<div id="p"> <span> </span> </div>"#, 0.0),
            ("nested", r#"<div id="p"><b><i></i></b></div>"#, 0.0),
            ("comment", r#"<div id="p"><span><!-- c --></span></div>"#, 0.0),
            (
                "in an item",
                r#"<ul style="margin: 0; padding: 0"><li id="p"><span></span></li></ul>"#,
                0.0,
            ),
            (
                "next to a float",
                r#"<div id="p"><span style="float: left; width: 5px; height: 5px"></span><span></span></div>"#,
                0.0,
            ),
            (
                "next to an abspos box",
                r#"<div id="p"><span style="position: absolute"></span><span></span></div>"#,
                0.0,
            ),
            (
                "before a block",
                r#"<div id="p"><span></span><p style="margin: 0">x</p></div>"#,
                LINE,
            ),
            (
                "after a block",
                r#"<div id="p"><p style="margin: 0">x</p><span></span></div>"#,
                LINE,
            ),
            ("after a break", r#"<div id="p">x<br><span></span></div>"#, LINE),
            (
                "span with padding",
                r#"<div id="p"><span style="padding-left: 1px"></span></div>"#,
                LINE,
            ),
            (
                "span with a border",
                r#"<div id="p"><span style="border-left: 1px solid"></span></div>"#,
                LINE,
            ),
            (
                "span with 0% padding",
                r#"<div id="p"><span style="padding-left: 0%"></span></div>"#,
                0.0,
            ),
            (
                "span with 0% margin",
                r#"<div id="p"><span style="margin-right: 0%"></span></div>"#,
                0.0,
            ),
            (
                "span with 10% padding",
                r#"<div id="p"><span style="padding-left: 10%"></span></div>"#,
                LINE,
            ),
            (
                "empty inline-block",
                r#"<div id="p"><span style="display: inline-block"></span></div>"#,
                LINE,
            ),
            (
                "preserved space",
                r#"<div id="p" style="white-space: pre"><span> </span></div>"#,
                LINE,
            ),
            ("a letter", r#"<div id="p"><span>x</span></div>"#, LINE),
        ];
        // One line of the block's font, whatever font `sans-serif` is here.
        let html = |p: &str| format!(r#"<html><body style="margin: 0; font-family: sans-serif">{p}</body></html>"#);
        let [line] = border_boxes(&html(r#"<div id="p">x</div>"#), &["p"])[..] else {
            unreachable!()
        };
        assert!(line.height > 0.0);
        for (what, p, expected) in cases {
            let expected = if expected == LINE { line.height } else { expected };
            let [p] = border_boxes(&html(p), &["p"])[..] else {
                unreachable!()
            };
            assert!(
                (p.height - expected).abs() < 0.5,
                "{what}: {expected} tall, got {}",
                p.height
            );
        }
        // In a cell: the cell's own 1px padding on each side, and nothing in between.
        let html = r#"<html><body style="margin: 0; font-family: sans-serif"><table><tr><td id="p"><span></span></td></tr></table></body></html>"#;
        let [cell] = border_boxes(html, &["p"])[..] else {
            unreachable!()
        };
        assert!(
            (cell.height - 2.0).abs() < 0.5,
            "an empty span in a cell: 2 tall, got {}",
            cell.height
        );
    }

    /// A row reaches the strut's descent whatever order its items come in: the short one first
    /// must not leave the line as tall as the tall one.
    #[test]
    fn a_line_reaches_the_strut_whatever_its_order() {
        let short =
            r#"<span id="s" style="display: inline-block; width: 4px; height: 1px; vertical-align: top"></span>"#;
        let tall =
            r#"<span id="t" style="display: inline-block; width: 4px; height: 25px; vertical-align: top"></span>"#;
        let height = |inner: String| {
            let html = format!(
                r#"<html><body style="margin: 0; font-family: sans-serif"><div id="p" style="font-size: 16px; line-height: 40px">{inner}</div></body></html>"#
            );
            border_boxes(&html, &["p"])[0].height
        };
        for (what, inner) in [
            ("short first", format!("{short}{tall}")),
            ("tall first", format!("{tall}{short}")),
            ("short alone", short.to_string()),
        ] {
            let got = height(inner);
            assert!((got - 40.0).abs() < 0.5, "{what}: 40 tall, got {got}");
        }
    }

    /// The strut's descent reaches below a box on the baseline, but it is the line's: the box's
    /// margin box (what a hit region covers) ends at its own CSS margin.
    #[test]
    fn the_strut_leaves_a_box_its_own_margin() {
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout as _;
        for (what, inline, margins) in [
            (
                "inline-block",
                r#"<span id="b" style="display: inline-block; width: 10px; height: 10px; margin: 3px"></span>"#,
                6.0,
            ),
            (
                "checkbox",
                r#"<input id="b" type="checkbox" style="margin: 2px 0 5px">"#,
                7.0,
            ),
        ] {
            let html = format!(
                r#"<html><body style="margin: 0; font-family: sans-serif"><div id="p" style="font-size: 40px">{inline}</div></body></html>"#
            );
            let rt = parse_to_rendertree(&html);
            let doc = rt.doc.clone();
            let tree = TaffyLayouter::new().layout(
                rt,
                Some(crate::common::geo::Dimension {
                    width: 800.0,
                    height: 600.0,
                }),
                1.0,
            );
            let boxes = |id: &str| {
                let el = tree
                    .arena
                    .values()
                    .find(|el| {
                        doc.get_node_by_id(el.dom_node_id).is_some_and(|n| match n.node_type {
                            crate::common::document::node::NodeType::Element(ref d) => {
                                d.attributes.get("id").is_some_and(|v| v == id)
                            }
                            _ => false,
                        })
                    })
                    .expect("laid out");
                (el.box_model.border_box, el.box_model.margin_box)
            };
            let ((line, _), (border, margin)) = (boxes("p"), boxes("b"));
            assert!(
                line.height > border.height + margins + 5.0,
                "{what}: the strut reaches below it, line {} tall",
                line.height
            );
            assert!(
                (margin.height - (border.height + margins)).abs() < 0.5,
                "{what}: margin box {} tall, got {margin:?} around {border:?}",
                border.height + margins
            );
        }
    }

    /// The strut's ascent and descent are centred in the line height (CSS 2 §10.8.1), so a line
    /// height below the font's own pulls the strut in: under `line-height: 0` a box alone on a
    /// line is all there is, the usual way to lose the gap under an image.
    #[test]
    fn a_small_line_height_shrinks_the_strut() {
        let ib = r#"<span id="b" style="display: inline-block; width: 12px; height: 10px"></span>"#;
        let cases = [
            ("line-height 0", "line-height: 0", 10.0, 0.0),
            ("line-height 8px", "line-height: 8px", 10.0, 0.0),
        ];
        for (what, block, height, y) in cases {
            let html = format!(
                r#"<html><body style="margin: 0; font-family: sans-serif"><div id="p" style="{block}">{ib}</div></body></html>"#
            );
            let [p, b] = border_boxes(&html, &["p", "b"])[..] else {
                unreachable!()
            };
            assert!(
                (p.height - height).abs() < 0.5,
                "{what}: {height} tall, got {}",
                p.height
            );
            assert!((b.y - y).abs() < 0.5, "{what}: the box at {y}, got {}", b.y);
        }
        // A line height of 1: the line is 16px whether it holds a letter or only the box.
        let line = |inner: &str| {
            let html = format!(
                r#"<html><body style="margin: 0; font-family: sans-serif"><div id="p" style="font-size: 16px; line-height: 1">{inner}</div></body></html>"#
            );
            border_boxes(&html, &["p"])[0].height
        };
        assert!(
            (line("x") - 16.0).abs() < 0.5,
            "text under line-height 1: {}",
            line("x")
        );
        assert!((line(ib) - 16.0).abs() < 0.5, "a box under line-height 1: {}", line(ib));
    }

    /// A space right after another collapses into it, across the edges of inline elements and
    /// past an element that holds nothing. Hacker News puts an empty `<span>` between two
    /// spaces in `4 hours ago <span id="unv_1"></span> | hide`, and both spaces were drawn.
    #[test]
    fn spaces_either_side_of_an_empty_element_collapse_to_one() {
        let html = r#"<html><body style="margin: 0; font-family: monospace; font-size: 16px">
          <div><span><a href="/i">ago</a></span> <span></span> | <a id="hide" href="/h">hide</a></div>
          <div><span><a href="/i">ago</a></span> | <a id="one" href="/h">hide</a></div>
          <div>a <span><b>x </b></span> <span id="after">b</span></div>
          <div>a <span><b>x </b></span><span id="after_one">b</span></div>
        </body></html>"#;
        let [hide, one, after, after_one] = border_boxes(html, &["hide", "one", "after", "after_one"])[..] else {
            unreachable!()
        };
        assert!(
            (hide.x - one.x).abs() < 0.5,
            "the empty element changes nothing, got {hide:?} against {one:?}"
        );
        assert!(
            (after.x - after_one.x).abs() < 0.5,
            "a space after one that ends an inline element collapses into it, got {after:?} against {after_one:?}"
        );
    }

    /// The space a collapse keeps is the first one, inside the element, so the element keeps
    /// it: `a<span> </span> b` has one space, not none.
    #[test]
    fn a_space_kept_inside_an_element_still_separates() {
        let html = r#"<html><body style="margin: 0; font-family: monospace; font-size: 16px">
          <div><span id="a">a</span><span> </span> <span id="b">b</span></div>
          <div><span id="c">a</span> <span id="d">b</span></div>
        </body></html>"#;
        let [a, b, c, d] = border_boxes(html, &["a", "b", "c", "d"])[..] else {
            unreachable!()
        };
        assert!(
            b.x > a.x + a.width + 1.0,
            "a space is left between them, got {b:?} after {a:?}"
        );
        assert!(
            ((b.x - a.x) - (d.x - c.x)).abs() < 0.5,
            "exactly one space, got {b:?} after {a:?} against {d:?} after {c:?}"
        );
    }

    /// A wrapped line starts with its first word, not with the space before it. The space was a
    /// box of its own that wrapped with the word, so the second line of a long Hacker News title
    /// started one space in. The title's shape matters: a link inside a span, its words joining
    /// the span's line, and a first word too long for the line, so the space cannot end it.
    #[test]
    fn a_wrapped_line_does_not_start_with_a_space() {
        let html = r#"<html><body style="margin: 0; font-family: monospace; font-size: 16px">
          <div style="width: 5ch"><span class="titleline"><a href="/x">aaaaaaaaaa <b id="g">gggg</b></a><span> (<a href="/f">site</a>)</span></span></div>
        </body></html>"#;
        let [g] = border_boxes(html, &["g"])[..] else {
            unreachable!()
        };
        assert!(g.y > 10.0, "gggg wraps onto the second line, got {g:?}");
        assert!(g.x.abs() < 0.5, "the second line starts at the left edge, got {g:?}");
    }

    /// An inline element only gives up its box when the box shows nothing. One with a background
    /// keeps it, and with it a place among its parent's children.
    #[test]
    fn an_inline_element_that_draws_keeps_its_box() {
        use crate::common::geo::Dimension;
        use crate::layouter::taffy::TaffyLayouter;
        use crate::layouter::CanLayout as _;

        let html = r#"<html><body style="margin: 0; font-family: monospace; font-size: 16px">
          <div>one <a id="plain" href="/a">two</a> <a id="drawn" href="/b" style="background: red">three</a> <a id="spaced" href="/c" style="padding: 0 4px">four</a> <a id="graded" href="/d" style="background: linear-gradient(red, blue)">five</a> six</div>
        </body></html>"#;
        let rt = parse_to_rendertree(html);
        let doc = rt.doc.clone();
        let tree = TaffyLayouter::new().layout(
            rt,
            Some(Dimension {
                width: 800.0,
                height: 600.0,
            }),
            1.0,
        );
        let has_own_box = |id: &str| {
            let el = tree
                .arena
                .values()
                .find(|el| {
                    doc.get_node_by_id(el.dom_node_id).is_some_and(|n| match n.node_type {
                        crate::common::document::node::NodeType::Element(ref d) => {
                            d.attributes.get("id").is_some_and(|v| v == id)
                        }
                        _ => false,
                    })
                })
                .unwrap_or_else(|| panic!("#{id} in the layout tree"));
            let parent = el.parent.and_then(|p| tree.arena.get(&p)).expect("a parent");
            parent.children.contains(&el.id)
                || parent
                    .children
                    .iter()
                    .filter_map(|c| tree.arena.get(c))
                    .any(|c| c.children.contains(&el.id))
        };
        assert!(!has_own_box("plain"), "a plain link's words join the line");
        assert!(has_own_box("drawn"), "a link with a background keeps its box");
        assert!(has_own_box("spaced"), "a link with padding keeps its box");
        assert!(has_own_box("graded"), "a link with a gradient background keeps its box");
    }

    /// A flattened link still has a box where its words are: focus, hover and `#fragment` look
    /// an element up by its DOM node, and an anchor in the second line has to scroll there.
    #[test]
    fn a_flattened_link_has_the_box_around_its_words() {
        let html = r#"<html><body style="margin: 0; font-family: monospace; font-size: 16px">
          <div style="width: 300px">first line of text that wraps here <a id="link" href="/x">and the link</a> after</div>
        </body></html>"#;
        let [link] = border_boxes(html, &["link"])[..] else {
            unreachable!()
        };
        assert!(
            link.width > 0.0 && link.height > 0.0,
            "the link has a box, got {link:?}"
        );
        assert!(link.y > 10.0, "the box is on the line its words are on, got {link:?}");
    }

    /// A link's words are boxes of their own, with no entry in the DOM-to-layout map. When lattice
    /// moves a table cell after the first pass they have to move with it: Hacker News comment
    /// headers stayed at their first-pass position and were drawn over the comment above.
    #[test]
    fn a_flattened_link_moves_with_its_table_cell() {
        let html = r#"<html><body style="margin: 0; font-family: monospace; font-size: 16px">
          <table>
            <tr><td><table><tr><td>a<br>tall<br>first<br>row</td></tr></table></td></tr>
            <tr><td><table><tr><td id="cell"><a id="link" href="/x">link</a> text</td></tr></table></td></tr>
          </table>
        </body></html>"#;
        let [cell, link] = border_boxes(html, &["cell", "link"])[..] else {
            unreachable!()
        };
        assert!(
            link.y >= cell.y && link.y + link.height <= cell.y + cell.height,
            "the link is inside its cell: cell {cell:?}, link {link:?}"
        );
    }
}

#[cfg(test)]
mod abspos_insets;
#[cfg(test)]
mod abspos_tables;
#[cfg(test)]
mod anonymous_table_boxes;
#[cfg(test)]
mod background_origin_clip;
#[cfg(test)]
mod collapsed_borders;
#[cfg(test)]
mod counters;
#[cfg(test)]
mod interaction;
#[cfg(test)]
mod list_markers;
#[cfg(test)]
mod overflow_clip;
#[cfg(test)]
mod preserved_white_space;
#[cfg(test)]
mod raster_scale;
#[cfg(test)]
mod shadow_dom;
#[cfg(test)]
mod table_backgrounds;
#[cfg(test)]
mod table_cell_sizing;
#[cfg(test)]
mod table_cells;
#[cfg(test)]
mod table_flow;
#[cfg(test)]
mod table_visibility_collapse;
#[cfg(test)]
mod text_decoration;
#[cfg(test)]
mod text_indent;
#[cfg(test)]
mod text_shadow;
#[cfg(test)]
mod text_wrapping;
#[cfg(test)]
mod transforms;
