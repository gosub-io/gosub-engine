//! List markers: which elements get a `::marker` box, what text it holds, and how it is styled.

use std::sync::Arc;

use gosub_css3::system::Css3System;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::html_compile;
use gosub_html5::parser::Html5Parser;
use gosub_interface::config::ModuleConfiguration;
use gosub_interface::css3::CssSystem as _;
use gosub_interface::document::Document as _;
use gosub_interface::style::{Color, Display, LengthPercentage};
use gosub_shared::node::NodeId;

use crate::common::document::node::NodeType;
use crate::common::document::pipeline_doc::{is_marker_box, GosubDocumentAdapter, PipelineDocument};

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

fn adapter(html: &str) -> GosubDocumentAdapter<Config> {
    let mut doc = html_compile::<Config>(html);
    doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
    GosubDocumentAdapter::<Config>::new(Arc::new(doc))
}

fn element(a: &GosubDocumentAdapter<Config>, id: &str) -> NodeId {
    fn find(a: &GosubDocumentAdapter<Config>, node: NodeId, id: &str) -> Option<NodeId> {
        if a.doc.attribute(node, "id") == Some(id) {
            return Some(node);
        }
        a.doc.children(node).iter().find_map(|&child| find(a, child, id))
    }
    find(a, a.doc.root(), id).unwrap_or_else(|| panic!("no element with id {id}"))
}

/// The marker box of the element with this `id`, if it has one.
fn marker_of(a: &GosubDocumentAdapter<Config>, id: &str) -> Option<NodeId> {
    a.children(element(a, id))
        .into_iter()
        .find(|&child| is_marker_box(child))
}

/// A relative `url()` in a sheet fetched from a URL resolves against that sheet, not the page
/// (css-values-4 §4.5.1), for a list image and a background alike; in an `@import`ed sheet,
/// against the imported one. One written in the page keeps it as written, for layout to resolve
/// against the document's base URL.
#[test]
fn a_url_resolves_against_the_sheet_it_is_in() {
    let parse = |css: &str, url: &str| {
        let config = gosub_shared::config::ParserConfig {
            ignore_errors: true,
            ..Default::default()
        };
        Css3System::parse_str(css, config, gosub_interface::css3::CssOrigin::Author, url).expect("parses")
    };
    let rules = r#"#a { list-style-image: url(dot.png) } #b { background-image: url("../img/bg.png") } #c { list-style-image: url(data:image/png;base64,AAAA) } #g { list-style-image: url() } #h { list-style-image: url(#frag) }"#;
    let mut fetched = parse(rules, "https://cdn.test/css/site.css");
    Css3System::set_stylesheet_fetched(&mut fetched);
    let inline = parse(rules, "https://page.test/doc.html#inline");
    let mut importing = parse(r#"@import "deep/more.css";"#, "https://page.test/doc.html#inline");
    Css3System::resolve_imports(&mut importing, &mut |_, requested: &str| {
        (requested == "deep/more.css").then(|| {
            (
                "https://cdn.test/css/deep/more.css".to_string(),
                "#d { list-style-image: url(sub.png) } #e { background: url(../bg.png) }".to_string(),
            )
        })
    });

    let html = r#"<ul><li id="a">a</li><li id="b">b</li><li id="c">c</li><li id="d">d</li><li id="e">e</li><li id="f" style="list-style-image: url(own.png)">f</li><li id="g">g</li><li id="h">h</li></ul>"#;
    let style_of = |sheet| {
        let mut doc = html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        doc.add_stylesheet(sheet);
        let a = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
        move |id: &str| {
            let style = a.computed_style(element(&a, id));
            let image = style.inherited.list_style_image.as_deref().map(str::to_string);
            let background = style.background.first_url().map(|(url, _)| url.to_string());
            (image, background)
        }
    };
    let owned = |url: &str| Some(url.to_string());

    let fetched = style_of(fetched);
    assert_eq!(fetched("a").0, owned("https://cdn.test/css/dot.png"));
    assert_eq!(fetched("b").1, owned("https://cdn.test/img/bg.png"));
    assert_eq!(fetched("c").0, owned("data:image/png;base64,AAAA"));
    assert_eq!(fetched("f").0, owned("own.png"), "the style attribute");
    assert_eq!(fetched("g").0, None, "an empty url() is no image");
    assert_eq!(fetched("h").0, owned("#frag"), "a fragment stays in the document");

    let inline = style_of(inline);
    assert_eq!(inline("a").0, owned("dot.png"));
    assert_eq!(inline("b").1, owned("../img/bg.png"));

    let imported = style_of(importing);
    assert_eq!(imported("d").0, owned("https://cdn.test/css/deep/sub.png"));
    assert_eq!(
        imported("e").1,
        owned("https://cdn.test/css/bg.png"),
        "through the shorthand"
    );
}

/// The text of the marker of the element with this `id`; `None` when it has no marker.
fn marker_text(a: &GosubDocumentAdapter<Config>, id: &str) -> Option<String> {
    let marker = marker_of(a, id)?;
    let text = a
        .children(marker)
        .into_iter()
        .find_map(|child| match a.get_node_by_id(child)?.node_type {
            NodeType::Text(text) => Some(text),
            _ => None,
        });
    Some(text.unwrap_or_default())
}

#[test]
fn bullets_change_with_the_nesting_depth() {
    let a = adapter(r#"<ul><li id="one">a<ul><li id="two">b<ul><li id="three">c</li></ul></li></ul></li></ul>"#);
    assert_eq!(marker_text(&a, "one").as_deref(), Some("\u{2022} "));
    assert_eq!(marker_text(&a, "two").as_deref(), Some("\u{25E6} "));
    assert_eq!(marker_text(&a, "three").as_deref(), Some("\u{25AA} "));
}

#[test]
fn an_ordered_list_counts_its_items() {
    let a = adapter(r#"<ol><li id="a">a</li><li id="b">b</li><!-- c --><p>not an item</p><li id="c">c</li></ol>"#);
    assert_eq!(marker_text(&a, "a").as_deref(), Some("1. "));
    assert_eq!(marker_text(&a, "b").as_deref(), Some("2. "));
    assert_eq!(marker_text(&a, "c").as_deref(), Some("3. "));
}

#[test]
fn start_reversed_and_value_set_the_ordinal() {
    let a = adapter(
        r#"
        <ol start="5"><li id="s1">a</li><li id="s2">b</li></ol>
        <ol reversed><li id="r1">a</li><li id="r2">b</li><li id="r3">c</li></ol>
        <ol reversed start="10"><li id="rs1">a</li><li id="rs2">b</li></ol>
        <ol><li id="v1">a</li><li id="v2" value="10">b</li><li id="v3">c</li></ol>
        "#,
    );
    let text = |id| marker_text(&a, id);
    assert_eq!(text("s1").as_deref(), Some("5. "));
    assert_eq!(text("s2").as_deref(), Some("6. "));
    assert_eq!(text("r1").as_deref(), Some("3. "));
    assert_eq!(text("r3").as_deref(), Some("1. "));
    assert_eq!(text("rs1").as_deref(), Some("10. "));
    assert_eq!(text("rs2").as_deref(), Some("9. "));
    assert_eq!(text("v1").as_deref(), Some("1. "));
    assert_eq!(text("v2").as_deref(), Some("10. "));
    assert_eq!(text("v3").as_deref(), Some("11. "));
}

#[test]
fn list_style_type_picks_the_counter_style() {
    let a = adapter(
        r#"<style>
            #roman { list-style-type: upper-roman }
            #alpha { list-style: lower-alpha inside }
            #string { list-style-type: "-> " }
        </style>
        <ol id="roman"><li>a</li><li>b</li><li>c</li><li id="iv">d</li></ol>
        <ol id="alpha"><li>a</li><li id="b">b</li></ol>
        <ul id="string"><li id="arrow">a</li></ul>"#,
    );
    assert_eq!(marker_text(&a, "iv").as_deref(), Some("IV. "));
    assert_eq!(marker_text(&a, "b").as_deref(), Some("b. "));
    assert_eq!(marker_text(&a, "arrow").as_deref(), Some("-> "));
}

#[test]
fn only_a_list_item_with_a_marker_type_gets_a_marker() {
    let a = adapter(
        r#"<style>
            nav ul { list-style: none }
            .block { display: block }
            .item { display: list-item; list-style-type: square }
        </style>
        <nav><ul><li id="plain">a</li></ul></nav>
        <ul><li id="block" class="block">b</li></ul>
        <div id="div" class="item">c</div>
        <p id="para">d</p>"#,
    );
    assert_eq!(marker_text(&a, "plain"), None);
    assert_eq!(marker_text(&a, "block"), None);
    assert_eq!(marker_text(&a, "div").as_deref(), Some("\u{25AA} "));
    assert_eq!(marker_text(&a, "para"), None);
}

#[test]
fn marker_content_replaces_the_counter() {
    let a = adapter(
        r#"<style>
            #arrow::marker { content: "\2192  " }
            #none::marker { content: none }
            #normal::marker { content: normal }
        </style>
        <ul><li id="arrow">a</li><li id="none">b</li><li id="normal">c</li></ul>"#,
    );
    assert_eq!(marker_text(&a, "arrow").as_deref(), Some("\u{2192} "));
    assert_eq!(marker_text(&a, "none"), None);
    assert_eq!(marker_text(&a, "normal").as_deref(), Some("\u{2022} "));
}

/// A quoted string in `content` is text, whatever keyword it spells.
#[test]
fn a_marker_string_that_spells_a_keyword_is_text() {
    let a = adapter(
        r#"<style>
            ul { list-style-image: url(dot.png) }
            #normal::marker { content: "normal" }
            #none::marker { content: "none" }
            #quote::marker { content: "open-quote" }
        </style>
        <ul><li id="normal">a</li><li id="none">b</li><li id="quote">c</li></ul>"#,
    );
    assert_eq!(marker_text(&a, "normal").as_deref(), Some("normal"));
    assert_eq!(marker_parts(&a, "normal"), ["text"], "no image: content is not normal");
    assert_eq!(marker_text(&a, "none").as_deref(), Some("none"));
    assert_eq!(marker_text(&a, "quote").as_deref(), Some("open-quote"));
}

#[test]
fn the_marker_takes_its_own_style_and_stays_inline() {
    let a = adapter(
        r#"<style>
            li { color: blue }
            #red::marker { color: red; display: block }
        </style>
        <ul><li id="red">a</li><li id="blue">b</li></ul>"#,
    );
    let red = a.computed_style(marker_of(&a, "red").expect("marker"));
    assert_eq!(red.inherited.color, Color::rgba(255, 0, 0, 255));
    assert_eq!(red.box_group.display, Display::Inline);
    // `white-space: pre` from the UA sheet, so the space after the bullet is kept.
    assert!(red.inherited.white_space.preserves_spaces());

    let blue = a.computed_style(marker_of(&a, "blue").expect("marker"));
    assert_eq!(blue.inherited.color, Color::rgba(0, 0, 255, 255));
}

/// The `style` attribute styles its element, not the element's pseudo-elements: a padded item
/// used to pad its marker too, and a padded span its `::before`.
#[test]
fn the_style_attribute_stays_off_the_pseudo_elements() {
    let a = adapter(
        r#"<style>#span::before { content: "x" }</style>
        <ul><li id="item" style="padding-top: 7px; color: red">a</li></ul>
        <span id="span" style="padding-left: 9px">b</span>"#,
    );
    let marker = a.computed_style(marker_of(&a, "item").expect("marker"));
    assert_eq!(marker.padding.top, LengthPercentage::ZERO);
    // What inherits still comes down from the item.
    assert_eq!(marker.inherited.color, Color::rgba(255, 0, 0, 255));

    let before = a.children(element(&a, "span"))[0];
    assert_eq!(a.computed_style(before).padding.left, LengthPercentage::ZERO);
    assert_eq!(
        a.computed_style(element(&a, "span")).padding.left,
        LengthPercentage::Px(9.0)
    );
}

#[test]
fn the_marker_comes_before_before() {
    let a = adapter(
        r#"<style>#item::before { content: "x" }</style>
        <ol><li id="item">a</li></ol>"#,
    );
    let item = element(&a, "item");
    let children = a.children(item);
    assert!(is_marker_box(children[0]), "the first box child is the marker");
    assert!(!is_marker_box(children[1]));
    assert_eq!(a.parent(children[0]), Some(item));
}

#[test]
fn a_summary_shows_its_disclosure_triangle() {
    let a = adapter(
        r#"<details><summary id="closed">more</summary>x</details>
        <details open><summary id="open">less</summary>y</details>"#,
    );
    assert_eq!(marker_text(&a, "closed").as_deref(), Some("\u{25B8} "));
    assert_eq!(marker_text(&a, "open").as_deref(), Some("\u{25BE} "));
}

/// Lay `html` out in an 800x600 viewport and return the border box of the marker of the element
/// with `id`, and of the first piece of text (top line, leftmost) in the element with `text_in`.
fn marker_and_text_boxes(html: &str, id: &str, text_in: &str) -> (crate::common::geo::Rect, crate::common::geo::Rect) {
    use crate::common::document::pipeline_doc::pseudo_owner;
    use crate::common::geo::Dimension;
    use crate::layouter::taffy::TaffyLayouter;
    use crate::layouter::{CanLayout as _, ElementContext};
    use crate::rendertree_builder::tree::RenderTree;

    let a = adapter(html);
    let item = element(&a, id);
    let text_parent = element(&a, text_in);
    let mut rt = RenderTree::new(Arc::new(a));
    rt.parse().expect("render tree");
    let tree = TaffyLayouter::new().layout(rt, Some(Dimension::new(800.0, 600.0)), 1.0);
    let marker = tree
        .arena
        .values()
        .find(|el| is_marker_box(el.dom_node_id) && pseudo_owner(el.dom_node_id) == Some(item))
        .expect("the marker is laid out");
    let text = tree
        .arena
        .values()
        .filter(|el| {
            matches!(el.context, ElementContext::Text(_))
                && pseudo_owner(el.dom_node_id).is_none()
                && tree.render_tree.doc.parent(el.dom_node_id) == Some(text_parent)
        })
        // The first piece in reading order: the layout arena is a map, so its own order is not.
        .min_by(|a, b| {
            let (a, b) = (a.box_model.border_box, b.box_model.border_box);
            a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x))
        })
        .expect("the item's text is laid out");
    (marker.box_model.border_box, text.box_model.border_box)
}

#[test]
fn an_outside_marker_hangs_before_the_first_line() {
    let (marker, text) = marker_and_text_boxes(
        r#"<body style="margin: 0"><ul style="margin: 0; padding-left: 40px"><li id="item">first item</li></ul></body>"#,
        "item",
        "item",
    );
    // The text starts at the item's content edge, and the marker ends there.
    assert_eq!(text.x, 40.0, "the text is not moved by the marker");
    assert!(marker.width > 0.0, "the marker has its text's width");
    assert!(
        (marker.x + marker.width - 40.0).abs() < 0.5,
        "the marker ends at the content edge: {marker:?}"
    );
    assert!(
        (marker.y - text.y).abs() < 0.5,
        "on the first line: {marker:?} {text:?}"
    );
}

#[test]
fn an_outside_marker_hangs_beside_a_block_in_the_item() {
    let (marker, text) = marker_and_text_boxes(
        r#"<body style="margin: 0"><ol style="margin: 0; padding: 20px 0 0 40px">
            <li id="item" style="padding-top: 7px"><p id="para" style="margin: 0">two<br>lines</p></li>
        </ol></body>"#,
        "item",
        "para",
    );
    assert_eq!(text.x, 40.0);
    assert!(
        (marker.y - text.y).abs() < 0.5,
        "level with the first line: {marker:?} {text:?}"
    );
    // The item's padding is its own, not its marker's.
    assert_eq!(marker.height, text.height, "one line tall");
}

/// The marker hangs off the item's border box, so the item's border and padding stay between it
/// and the text, as in Firefox. Each case: the item's style, where its border box starts, and
/// where its text starts. The list's content edge is at 40px and 760px wide.
#[test]
fn an_outside_marker_hangs_outside_the_items_border_and_padding() {
    let cases = [
        ("", 40.0, 40.0),
        ("border-left: 4px solid", 40.0, 44.0),
        ("padding-left: 10px", 40.0, 50.0),
        ("padding-left: 10%", 40.0, 116.0),
        ("border-left: 4px solid; padding-left: 10px", 40.0, 54.0),
        (
            "border-left: 4px solid; padding-left: 10px; box-sizing: border-box; width: 300px",
            40.0,
            54.0,
        ),
        ("border: 3px solid; padding: 5px 6px", 40.0, 49.0),
        ("margin-left: 20px; border-left: 4px solid", 60.0, 64.0),
    ];
    for (style, edge, text_x) in cases {
        let (marker, text) = marker_and_text_boxes(
            &format!(
                r#"<body style="margin: 0"><ul style="margin: 0; padding-left: 40px">
                    <li id="item" style="{style}">first item</li>
                </ul></body>"#
            ),
            "item",
            "item",
        );
        assert!((text.x - text_x).abs() < 0.5, "{style}: text at {text:?}");
        assert!(
            (marker.x + marker.width - edge).abs() < 0.5,
            "{style}: the marker ends at the border edge {edge}: {marker:?}"
        );
        assert!(
            (marker.y - text.y).abs() < 0.5,
            "{style}: on the first line: {marker:?} {text:?}"
        );
    }
}

/// A nested list's marker hangs off its own item, past the outer item's border.
#[test]
fn a_nested_outside_marker_hangs_off_its_own_item() {
    let (marker, text) = marker_and_text_boxes(
        r#"<body style="margin: 0"><ul style="margin: 0; padding-left: 40px">
            <li style="border-left: 4px solid; padding-left: 6px">outer
                <ul style="margin: 0; padding-left: 30px"><li id="inner" style="border-left: 2px solid">inner</li></ul>
            </li>
        </ul></body>"#,
        "inner",
        "inner",
    );
    // 40 + 4 + 6 + 30 = 80, the inner item's border box.
    assert!((text.x - 82.0).abs() < 0.5, "{text:?}");
    assert!((marker.x + marker.width - 80.0).abs() < 0.5, "{marker:?}");
}

/// A border on the list, not the item, moves the item and its marker together.
#[test]
fn a_border_on_the_list_moves_the_marker_with_the_item() {
    let (marker, text) = marker_and_text_boxes(
        r#"<body style="margin: 0"><ul style="margin: 0; padding-left: 40px; border-left: 5px solid">
            <li id="item">first item</li>
        </ul></body>"#,
        "item",
        "item",
    );
    assert!((text.x - 45.0).abs() < 0.5, "{text:?}");
    assert!((marker.x + marker.width - 45.0).abs() < 0.5, "{marker:?}");
}

#[test]
fn an_inside_marker_starts_the_first_line() {
    let (marker, text) = marker_and_text_boxes(
        r#"<body style="margin: 0"><ul style="margin: 0; padding-left: 40px; list-style-position: inside"><li id="item">first item</li></ul></body>"#,
        "item",
        "item",
    );
    assert_eq!(marker.x, 40.0, "the marker is where the line starts");
    assert!(
        text.x >= marker.x + marker.width - 0.5,
        "the text follows it: {marker:?} {text:?}"
    );
    assert!((marker.y - text.y).abs() < 0.5);
}

#[test]
fn the_type_attribute_sets_the_style() {
    let a = adapter(
        r#"<ol type="A"><li>a</li><li id="b">b</li></ol>
        <ol type="i"><li>a</li><li id="ii">b</li><li id="override" type="1">c</li></ol>
        <ul type="square"><li id="sq">a</li></ul>
        <style>.styled { list-style-type: circle }</style>
        <ul type="square" class="styled"><li id="css">a</li></ul>"#,
    );
    assert_eq!(marker_text(&a, "b").as_deref(), Some("B. "));
    assert_eq!(marker_text(&a, "ii").as_deref(), Some("ii. "));
    assert_eq!(marker_text(&a, "override").as_deref(), Some("3. "));
    assert_eq!(marker_text(&a, "sq").as_deref(), Some("\u{25AA} "));
    // A hint loses to any author rule.
    assert_eq!(marker_text(&a, "css").as_deref(), Some("\u{25E6} "));
}

/// The parts of the marker of the element with this `id`: "image", "space" and "text".
fn marker_parts(a: &GosubDocumentAdapter<Config>, id: &str) -> Vec<&'static str> {
    use crate::common::document::pipeline_doc::{is_marker_image, is_marker_space, is_marker_text};
    let marker = marker_of(a, id).expect("marker");
    a.children(marker)
        .into_iter()
        .map(|part| {
            if is_marker_image(part) {
                "image"
            } else if is_marker_space(part) {
                "space"
            } else if is_marker_text(part) {
                "text"
            } else {
                "other"
            }
        })
        .collect()
}

#[test]
fn a_marker_image_comes_with_a_space_and_keeps_its_text() {
    use crate::common::document::pipeline_doc::is_marker_image;
    let a = adapter(
        r#"<style>
            ul { list-style-image: url(dot.png) }
            #none { list-style-type: none }
            #content::marker { content: "x " }
            #off { list-style-image: none }
        </style>
        <ul><li id="image">a</li><li id="none">b</li><li id="content">c</li><li id="off">d</li></ul>"#,
    );
    assert_eq!(marker_parts(&a, "image"), ["image", "space", "text"]);
    let image = a.children(marker_of(&a, "image").expect("marker"))[0];
    assert!(is_marker_image(image));
    assert_eq!(a.marker_image(image).as_deref(), Some("dot.png"));
    assert_eq!(marker_text(&a, "image").as_deref(), Some(" "), "the space comes first");

    // With no type to fall back on, the marker is there for the image alone.
    assert_eq!(marker_parts(&a, "none"), ["image", "space"]);
    // `content` on the marker wins over the image (css-lists-3 §3.3).
    assert_eq!(marker_parts(&a, "content"), ["text"]);
    assert_eq!(marker_text(&a, "content").as_deref(), Some("x "));
    assert_eq!(marker_parts(&a, "off"), ["text"]);
    // The text and the image's nodes are anonymous boxes of the marker.
    let marker = marker_of(&a, "image").expect("marker");
    for part in a.children(marker) {
        assert_eq!(a.parent(part), Some(marker));
    }
}

/// A `width` x `height` opaque PNG as a data URL.
fn png(width: u32, height: u32) -> String {
    data_url(&png_bytes(width, height))
}

/// A PNG whose header reads, so its size is known, but whose pixels do not decode.
fn png_without_pixels(width: u32, height: u32) -> String {
    let mut bytes = png_bytes(width, height);
    let idat = bytes.windows(4).position(|w| w == b"IDAT").expect("IDAT") + 4;
    bytes[idat..idat + 8].fill(0xff);
    data_url(&bytes)
}

fn data_url(bytes: &[u8]) -> String {
    use base64::Engine;
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

fn png_bytes(width: u32, height: u32) -> Vec<u8> {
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
    bytes
}

/// What a laid-out list item shows: its marker's image and its marker's text (`None` when that
/// part has no box), and the first piece of its own text.
struct Laid {
    image: Option<crate::common::geo::Rect>,
    marker_text: Option<crate::common::geo::Rect>,
    text: crate::common::geo::Rect,
    /// The content boxes of the elements with id `cell` and `cell2`, those there are.
    cells: Vec<crate::common::geo::Rect>,
}

/// Lay `html` out in an 800x600 viewport, with images fetched in place when `loaded` and in the
/// background (so not yet there) otherwise.
fn lay_out(html: &str, id: &str, text_in: &str, loaded: bool) -> Laid {
    use crate::common::document::pipeline_doc::{is_marker_image, pseudo_owner};
    use crate::common::geo::Dimension;
    use crate::common::media::MediaStore;
    use crate::layouter::taffy::TaffyLayouter;
    use crate::layouter::{CanLayout as _, ElementContext};
    use crate::rendertree_builder::tree::RenderTree;

    let a = adapter(html);
    let item = element(&a, id);
    let text_parent = element(&a, text_in);
    let cells: Vec<_> = ["cell", "cell2"]
        .into_iter()
        .filter(|id| html.contains(&format!(r#"id="{id}""#)))
        .map(|id| element(&a, id))
        .collect();
    let mut rt = RenderTree::new(Arc::new(a));
    rt.parse().expect("render tree");
    let store = Arc::new(MediaStore::new());
    store.set_synchronous_fetch(loaded);
    let mut layouter = TaffyLayouter::with_font_system_and_media_store(
        Arc::new(parking_lot::Mutex::new(gosub_fontmanager::ParleyFontSystem::new())),
        store,
    );
    let tree = layouter.layout(rt, Some(Dimension::new(800.0, 600.0)), 1.0);
    let first = |pred: &dyn Fn(&crate::layouter::LayoutElementNode) -> bool| {
        tree.arena
            .values()
            .filter(|el| pred(el))
            .map(|el| el.box_model.border_box)
            .min_by(|a, b| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)))
    };
    let of_marker = |el: &crate::layouter::LayoutElementNode| pseudo_owner(el.dom_node_id) == Some(item);
    let is_text = |el: &crate::layouter::LayoutElementNode| matches!(el.context, ElementContext::Text(_));
    let image = first(&|el| {
        is_marker_image(el.dom_node_id)
            && of_marker(el)
            && matches!(el.context, ElementContext::Image(_) | ElementContext::Svg(_))
    });
    let marker_text = first(&|el| {
        crate::common::document::pipeline_doc::is_marker_text(el.dom_node_id) && of_marker(el) && is_text(el)
    });
    let text = first(&|el| {
        is_text(el)
            && pseudo_owner(el.dom_node_id).is_none()
            && tree.render_tree.doc.parent(el.dom_node_id) == Some(text_parent)
    })
    .expect("the item's text is laid out");
    let cells = cells
        .iter()
        .filter_map(|cell| tree.arena.values().find(|el| el.dom_node_id == *cell))
        .map(|el| el.box_model.content_box)
        .collect();
    Laid {
        image,
        marker_text,
        text,
        cells,
    }
}

/// How far below the top of a line's text the bottom of a `width` x `height` inline image on
/// that line sits, in a `font_size` px font: where an image on the text's baseline ends.
fn baseline_below_text_top(font_size: f64, width: u32, height: u32) -> f64 {
    let html = format!(
        r#"<body style="margin: 0"><p id="p" style="margin: 0; font-size: {font_size}px"><img id="img" src="{}">first item</p></body>"#,
        png(width, height)
    );
    let laid = lay_out_image(&html, "img", "p");
    laid.0.y + laid.0.height - laid.1.y
}

/// The border box of the `<img>` with id `img` and of the first text in `text_in`.
fn lay_out_image(html: &str, img: &str, text_in: &str) -> (crate::common::geo::Rect, crate::common::geo::Rect) {
    use crate::common::geo::Dimension;
    use crate::common::media::MediaStore;
    use crate::layouter::taffy::TaffyLayouter;
    use crate::layouter::{CanLayout as _, ElementContext};
    use crate::rendertree_builder::tree::RenderTree;
    let a = adapter(html);
    let img = element(&a, img);
    let text_parent = element(&a, text_in);
    let mut rt = RenderTree::new(Arc::new(a));
    rt.parse().expect("render tree");
    let store = Arc::new(MediaStore::new());
    store.set_synchronous_fetch(true);
    let mut layouter = TaffyLayouter::with_font_system_and_media_store(
        Arc::new(parking_lot::Mutex::new(gosub_fontmanager::ParleyFontSystem::new())),
        store,
    );
    let tree = layouter.layout(rt, Some(Dimension::new(800.0, 600.0)), 1.0);
    let image = tree
        .arena
        .values()
        .find(|el| el.dom_node_id == img)
        .expect("the img is laid out")
        .box_model
        .border_box;
    let text = tree
        .arena
        .values()
        .filter(|el| {
            matches!(el.context, ElementContext::Text(_))
                && tree.render_tree.doc.parent(el.dom_node_id) == Some(text_parent)
        })
        .map(|el| el.box_model.border_box)
        .min_by(|a, b| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)))
        .expect("the text is laid out");
    (image, text)
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.5
}

fn list(list_style: &str, item_style: &str, item: &str) -> String {
    format!(
        r#"<body style="margin: 0"><ul style="margin: 0; padding: 60px 0 0 40px; {list_style}"><li id="item" style="{item_style}">{item}</li></ul></body>"#
    )
}

/// The marker's image ends one space before the item's border edge, at its natural size, with
/// its bottom on the item's first baseline. Each case: the item's style, its font size, where its
/// border box starts, and where its text starts. The list's content edge is at 40px.
#[test]
fn an_outside_marker_image_hangs_on_the_first_baseline() {
    let cases = [
        ("", 16.0, 40.0, 40.0),
        ("padding-top: 7px", 16.0, 40.0, 40.0),
        ("border-top: 3px solid; border-left: 4px solid", 16.0, 40.0, 44.0),
        ("padding-left: 10px; font-size: 30px", 30.0, 40.0, 50.0),
        ("margin-left: 20px; padding-left: 10%", 16.0, 60.0, 136.0),
        (
            "box-sizing: border-box; width: 300px; padding: 5px 6px",
            16.0,
            40.0,
            46.0,
        ),
    ];
    for (style, font_size, edge, text_x) in cases {
        let laid = lay_out(
            &list(&format!("list-style-image: url({})", png(12, 10)), style, "first item"),
            "item",
            "item",
            true,
        );
        let image = laid.image.unwrap_or_else(|| panic!("{style}: the image is laid out"));
        assert!(laid.marker_text.is_none(), "{style}: no bullet next to the image");
        assert_eq!(
            (image.width, image.height),
            (12.0, 10.0),
            "{style}: at its natural size"
        );
        assert!(close(laid.text.x, text_x), "{style}: text at {:?}", laid.text);
        // One space in the marker's font between image and edge: a few px at 16px.
        let gap = edge - (image.x + image.width);
        assert!(
            gap > font_size / 8.0 && gap < font_size / 2.0,
            "{style}: one space, not {gap}"
        );
        assert!(
            close(
                image.y + image.height - laid.text.y,
                baseline_below_text_top(font_size, 12, 10)
            ),
            "{style}: the image's bottom on the baseline: {image:?} {:?}",
            laid.text
        );
    }
}

/// The first baseline is the item's first line wherever that is: in a block inside it, in a
/// bigger font than the marker's, or under an image taller than the line.
#[test]
fn an_outside_marker_image_follows_the_items_first_line() {
    let small = png(12, 10);
    let laid = lay_out(
        &list(
            &format!("list-style-image: url({small})"),
            "",
            r#"<p id="para" style="margin: 0; font-size: 30px">first<br>second</p>"#,
        ),
        "item",
        "para",
        true,
    );
    let image = laid.image.expect("image");
    assert!(
        close(
            image.y + image.height - laid.text.y,
            baseline_below_text_top(30.0, 12, 10)
        ),
        "on the 30px line's baseline: {image:?} {:?}",
        laid.text
    );

    let laid = lay_out(
        &list(&format!("list-style-image: url({})", png(12, 40)), "", "first item"),
        "item",
        "item",
        true,
    );
    let image = laid.image.expect("image");
    assert_eq!(image.height, 40.0);
    assert!(
        close(
            image.y + image.height - laid.text.y,
            baseline_below_text_top(16.0, 12, 10)
        ),
        "a tall image ends on the baseline too: {image:?} {:?}",
        laid.text
    );
    assert!(image.y < laid.text.y, "and reaches above the line: {image:?}");
}

/// An inside marker's image starts the first line, on its baseline, and the text follows it and
/// its space. One taller than the line makes the line taller.
#[test]
fn an_inside_marker_image_starts_the_first_line() {
    for height in [10, 40] {
        let laid = lay_out(
            &list(
                &format!("list-style: url({}) inside", png(12, height)),
                "",
                "first item",
            ),
            "item",
            "item",
            true,
        );
        let image = laid.image.expect("image");
        assert!(laid.marker_text.is_none(), "no bullet next to the image");
        assert!(close(image.x, 40.0), "{height}: at the line's start: {image:?}");
        let gap = laid.text.x - (image.x + image.width);
        assert!(
            gap > 2.0 && gap < 8.0,
            "{height}: one space between image and text, not {gap}"
        );
        assert!(
            close(
                image.y + image.height - laid.text.y,
                baseline_below_text_top(16.0, 12, height)
            ),
            "{height}: on the baseline: {image:?} {:?}",
            laid.text
        );
        // The line starts at 60px and holds all of the image.
        assert!(image.y > 59.5, "{height}: in the line: {image:?}");
        if height == 40 {
            assert!(close(image.y, 60.0), "the tall image sets the line's top: {image:?}");
        }
    }
}

/// Until the image is there, and when it cannot be decoded, the item shows its type's marker.
#[test]
fn a_marker_image_that_is_not_there_leaves_the_type_marker() {
    let bullet = lay_out(&list("", "", "first item"), "item", "item", true)
        .marker_text
        .expect("the bullet");
    let broken = "data:image/png;base64,AAAA";
    let cases = [
        (format!("list-style-image: url({})", png(12, 10)), false),
        (format!("list-style-image: url({broken})"), true),
        (format!("list-style: url({broken}) inside"), true),
        // Loaded from its header alone, as a synchronous load is: it fails when it is decoded.
        (format!("list-style-image: url({})", png_without_pixels(12, 10)), true),
        (format!("list-style: url({}) inside", png_without_pixels(12, 10)), true),
    ];
    for (list_style, loaded) in cases {
        let laid = lay_out(&list(&list_style, "", "first item"), "item", "item", loaded);
        assert!(laid.image.is_none(), "{list_style}: no image");
        let text = laid.marker_text.unwrap_or_else(|| panic!("{list_style}: the bullet"));
        if list_style.contains("inside") {
            assert!(close(text.x, 40.0), "{list_style}: {text:?}");
        } else {
            assert_eq!(text, bullet, "{list_style}: where the bullet always is");
        }
    }

    // With no type either, there is nothing to show.
    let laid = lay_out(
        &list(&format!("list-style: none url({broken})"), "", "first item"),
        "item",
        "item",
        true,
    );
    assert!(laid.image.is_none() && laid.marker_text.is_none());
    assert!(close(laid.text.x, 40.0));
}

/// `list-style-type: none` drops the text, not the image.
#[test]
fn a_marker_image_shows_without_a_marker_type() {
    let laid = lay_out(
        &list(&format!("list-style: none url({})", png(12, 10)), "", "first item"),
        "item",
        "item",
        true,
    );
    let image = laid.image.expect("image");
    assert!(laid.marker_text.is_none());
    let gap = 40.0 - (image.x + image.width);
    assert!(gap > 2.0 && gap < 8.0, "the image keeps its space, not {gap}");
}

/// An SVG is drawn at the size it gives. What it leaves out comes from the default sizing
/// algorithm against a 1em square (css-lists-3 §3.3, css-images-3 §5.3): a viewBox-only SVG is
/// fitted into it, one without size or viewBox fills it.
#[test]
fn an_svg_marker_image_has_its_own_size_or_one_em() {
    use base64::Engine;
    let cases = [
        (r#"width="14" height="8""#, "", (14.0, 8.0)),
        (r#"width="48" viewBox="0 0 24 12""#, "", (48.0, 24.0)),
        (r#"height="10" viewBox="0 0 24 12""#, "", (20.0, 10.0)),
        (r#"viewBox="0 0 24 24""#, "", (16.0, 16.0)),
        (r#"viewBox="0 0 24 12""#, "", (16.0, 8.0)),
        (r#"viewBox="0 0 12 24""#, "", (8.0, 16.0)),
        (r#"width="100%" height="100%" viewBox="0 0 24 24""#, "", (16.0, 16.0)),
        ("", "", (16.0, 16.0)),
        (r#"width="20""#, "", (20.0, 16.0)),
        (r#"viewBox="0 0 24 24""#, "font-size: 30px", (30.0, 30.0)),
        (r#"viewBox="0 0 24 24""#, "font-size: 10px", (10.0, 10.0)),
    ];
    for (attributes, item_style, expected) in cases {
        let svg = format!(
            "data:image/svg+xml;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" {attributes}><rect width="24" height="24"/></svg>"#
            ))
        );
        let laid = lay_out(
            &list(&format!("list-style-image: url({svg})"), item_style, "first item"),
            "item",
            "item",
            true,
        );
        let image = laid.image.unwrap_or_else(|| panic!("{attributes} {item_style}: image"));
        assert_eq!((image.width, image.height), expected, "{attributes} {item_style}");
    }
}

/// A nested list inherits the image; one that says `none` shows its own bullet again.
#[test]
fn a_nested_list_inherits_the_marker_image() {
    let dot = png(12, 10);
    let html = |inner: &str| {
        format!(
            r#"<body style="margin: 0"><ul style="margin: 0; padding-left: 40px; list-style-image: url({dot})">
                <li>outer<ul style="{inner}"><li id="inner">inner</li></ul></li>
            </ul></body>"#
        )
    };
    let laid = lay_out(&html(""), "inner", "inner", true);
    assert!(laid.image.is_some() && laid.marker_text.is_none(), "inherited");
    let laid = lay_out(&html("list-style-image: none"), "inner", "inner", true);
    assert!(laid.image.is_none() && laid.marker_text.is_some(), "taken away again");
}

/// The marker's image is painted where it was laid out.
#[test]
fn a_marker_image_is_painted() {
    use crate::common::browser_state::{BrowserState, WireframeState};
    use crate::common::document::pipeline_doc::is_marker_image;
    use crate::common::geo::{Dimension, Rect};
    use crate::common::media::MediaStore;
    use crate::layering::layer::LayerList;
    use crate::layouter::taffy::TaffyLayouter;
    use crate::layouter::CanLayout as _;
    use crate::painter::commands::brush::Brush;
    use crate::painter::commands::PaintCommand;
    use crate::painter::Painter;
    use crate::rendertree_builder::tree::RenderTree;

    let a = adapter(&list(
        &format!("list-style-image: url({})", png(12, 10)),
        "",
        "first item",
    ));
    let mut rt = RenderTree::new(Arc::new(a));
    rt.parse().expect("render tree");
    let store = Arc::new(MediaStore::new());
    store.set_synchronous_fetch(true);
    let mut layouter = TaffyLayouter::with_font_system_and_media_store(
        Arc::new(parking_lot::Mutex::new(gosub_fontmanager::ParleyFontSystem::new())),
        store,
    );
    let tree = layouter.layout(rt, Some(Dimension::new(800.0, 600.0)), 1.0);
    let (id, image) = tree
        .arena
        .iter()
        .find(|(_, el)| is_marker_image(el.dom_node_id))
        .map(|(id, el)| (*id, el.box_model.border_box))
        .expect("the marker image is laid out");

    let layer_list = Arc::new(LayerList::new(Arc::new(tree)));
    let state = BrowserState {
        visible_layer_list: vec![true; layer_list.layer_ids.read().len()],
        wireframed: WireframeState::None,
        debug_hover: false,
        current_hovered_element: None,
        show_tilegrid: false,
        debug_table_cells: false,
        viewport: Rect::new(0.0, 0.0, 800.0, 600.0),
        tile_list: None,
        dpi_scale_factor: 1.0,
    };
    let painted: Vec<Rect> = Painter::new(layer_list, None)
        .paint_element(id, &state)
        .into_iter()
        .filter_map(|cmd| match cmd {
            PaintCommand::Rectangle(r) if matches!(r.background(), Some(Brush::Image(..))) => Some(r.rect()),
            _ => None,
        })
        .collect();
    assert_eq!(painted.len(), 1, "one image: {painted:?}");
    let r = painted[0];
    // Snapped to whole pixels.
    assert!(
        (r.x - image.x).abs() < 1.0 && (r.y - image.y).abs() < 1.0,
        "{r:?} for {image:?}"
    );
    assert_eq!((r.width.round(), r.height.round()), (12.0, 10.0));
}

/// `white-space` applies to `::marker` (css-pseudo-4 §3.1.1). Where it collapses the space after
/// the image, the image still sits on the baseline, outside and inside.
#[test]
fn a_marker_image_sits_on_the_baseline_whatever_its_white_space() {
    let baseline = baseline_below_text_top(16.0, 12, 10);
    for position in ["outside", "inside"] {
        for white_space in ["pre", "normal", "nowrap", "pre-wrap"] {
            let laid = lay_out(
                &format!(
                    "<style>li::marker {{ white-space: {white_space} }}</style>{}",
                    list(
                        &format!("list-style: url({}) {position}", png(12, 10)),
                        "",
                        "first item"
                    )
                ),
                "item",
                "item",
                true,
            );
            let image = laid.image.unwrap_or_else(|| panic!("{position} {white_space}: image"));
            assert!(
                close(image.y + image.height - laid.text.y, baseline),
                "{position} {white_space}: on the baseline: {image:?} {:?}",
                laid.text
            );
        }
    }
}

/// A list in a table cell is laid out again with the cell (`relayout_cell`); the marker's image
/// stays on the item's baseline there. So does the marker of an inline list item, which sits at
/// the start of its line as an inside one does.
#[test]
fn a_marker_image_sits_on_the_baseline_in_a_cell_and_in_an_inline_item() {
    let baseline = baseline_below_text_top(16.0, 12, 10);
    let dot = png(12, 10);
    let in_cell = format!(
        r#"<body style="margin: 0"><table><tr><td><ul style="margin: 0; padding: 60px 0 0 40px; list-style-image: url({dot})"><li id="item">first item</li></ul></td></tr></table></body>"#
    );
    let inline = list(
        &format!("list-style-image: url({dot})"),
        "display: inline list-item",
        "first item",
    );
    for (name, html) in [("cell", in_cell), ("inline item", inline)] {
        let laid = lay_out(&html, "item", "item", true);
        let image = laid.image.unwrap_or_else(|| panic!("{name}: image"));
        assert!(
            close(image.y + image.height - laid.text.y, baseline),
            "{name}: on the baseline: {image:?} {:?}",
            laid.text
        );
        if name == "inline item" {
            assert!(close(image.x, 40.0), "at the line's start: {image:?}");
        }
    }
}

/// Laying the same tree out again, at another width, puts the marker's image where a fresh
/// layout does: the margin that moves it onto the baseline is not added a second time.
#[test]
fn a_relayout_keeps_the_marker_image_on_the_baseline() {
    use crate::common::document::pipeline_doc::is_marker_image;
    use crate::common::geo::Dimension;
    use crate::common::media::MediaStore;
    use crate::layouter::taffy::TaffyLayouter;
    use crate::layouter::CanLayout as _;
    use crate::rendertree_builder::tree::RenderTree;

    let html = list(
        &format!("list-style-image: url({})", png(12, 10)),
        "font-size: 30px",
        "first item that wraps when the list is narrow",
    );
    let fresh = |width: f64| {
        let laid = lay_out_at(&html, width);
        laid.0.y + laid.0.height
    };
    let a = adapter(&html);
    let mut rt = RenderTree::new(Arc::new(a));
    rt.parse().expect("render tree");
    let store = Arc::new(MediaStore::new());
    store.set_synchronous_fetch(true);
    let mut layouter = TaffyLayouter::with_font_system_and_media_store(
        Arc::new(parking_lot::Mutex::new(gosub_fontmanager::ParleyFontSystem::new())),
        store,
    );
    let mut tree = layouter.layout(rt, Some(Dimension::new(800.0, 600.0)), 1.0);
    let bottom = |tree: &crate::layouter::LayoutTree| {
        let image = tree
            .arena
            .values()
            .find(|el| is_marker_image(el.dom_node_id))
            .expect("the marker image is laid out")
            .box_model
            .border_box;
        image.y + image.height
    };
    for width in [500.0, 501.0, 300.0, 800.0] {
        layouter.relayout(&mut tree, Some(Dimension::new(width, 600.0)));
        assert!(
            close(bottom(&tree), fresh(width)),
            "at {width}px: {} after a relayout, {} fresh",
            bottom(&tree),
            fresh(width)
        );
    }
}

/// The marker image's border box after a fresh layout of `html` at `width`, and the item's text.
fn lay_out_at(html: &str, width: f64) -> (crate::common::geo::Rect, crate::common::geo::Rect) {
    use crate::common::document::pipeline_doc::is_marker_image;
    use crate::common::geo::Dimension;
    use crate::common::media::MediaStore;
    use crate::layouter::taffy::TaffyLayouter;
    use crate::layouter::{CanLayout as _, ElementContext};
    use crate::rendertree_builder::tree::RenderTree;
    let a = adapter(html);
    let item = element(&a, "item");
    let mut rt = RenderTree::new(Arc::new(a));
    rt.parse().expect("render tree");
    let store = Arc::new(MediaStore::new());
    store.set_synchronous_fetch(true);
    let mut layouter = TaffyLayouter::with_font_system_and_media_store(
        Arc::new(parking_lot::Mutex::new(gosub_fontmanager::ParleyFontSystem::new())),
        store,
    );
    let tree = layouter.layout(rt, Some(Dimension::new(width, 600.0)), 1.0);
    let image = tree
        .arena
        .values()
        .find(|el| is_marker_image(el.dom_node_id))
        .expect("the marker image is laid out")
        .box_model
        .border_box;
    let text = tree
        .arena
        .values()
        .filter(|el| {
            matches!(el.context, ElementContext::Text(_)) && tree.render_tree.doc.parent(el.dom_node_id) == Some(item)
        })
        .map(|el| el.box_model.border_box)
        .min_by(|a, b| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)))
        .expect("text");
    (image, text)
}

/// An item that starts with a table has the table's first baseline (css-tables-3 §3.10.2): its
/// first row's, where lattice put it, whatever spacing and borders taffy's guess left out. A
/// row with a cell on the baseline has that cell's; one without (the user-agent sheet makes
/// cells `middle`) has the bottom content edge of its lowest cell. A caption takes no part.
#[test]
fn an_outside_marker_image_sits_on_a_tables_first_baseline() {
    let dot = png(12, 10);
    let baseline = baseline_below_text_top(16.0, 12, 10);
    // (table style, first cell style, second cell style, on the first cell's text baseline)
    let cases = [
        ("", "", "", false),
        ("border-spacing: 10px", "padding: 7px", "", false),
        ("border-collapse: collapse", "border: 6px solid", "", false),
        ("border: 5px solid; padding: 3px", "", "", false),
        ("", "vertical-align: top; height: 60px", "", false),
        ("", "vertical-align: baseline", "", true),
        (
            "border-spacing: 10px",
            "vertical-align: baseline; padding: 7px",
            "",
            true,
        ),
        (
            "border-collapse: collapse",
            "vertical-align: baseline; border: 6px solid",
            "",
            true,
        ),
        // Both on the baseline, the second deeper: the first cell's text moves down to it.
        (
            "",
            "vertical-align: baseline",
            "vertical-align: baseline; padding-top: 20px",
            true,
        ),
    ];
    for (table, first, second, on_text) in cases {
        for caption in ["", "<caption>cap</caption>"] {
            let html = format!(
                r#"<body style="margin: 0"><ul style="margin: 0; padding: 60px 0 0 40px; list-style-image: url({dot})"><li id="item"><table style="{table}">{caption}<tr><td id="cell" style="{first}">first</td><td id="cell2" style="{second}">x</td></tr><tr><td>second</td></tr></table></li></ul></body>"#
            );
            let laid = lay_out(&html, "item", "cell", true);
            let image = laid.image.unwrap_or_else(|| panic!("{table} {first}: image"));
            let bottom = image.y + image.height;
            let lowest = laid
                .cells
                .iter()
                .map(|cell| cell.y + cell.height)
                .fold(f64::MIN, f64::max);
            let expected = if on_text { laid.text.y + baseline } else { lowest };
            assert!(
                close(bottom, expected),
                "{table} | {first} | {second} | {caption}: image bottom {bottom}, expected {expected}; cells {:?} text {:?}",
                laid.cells, laid.text
            );
        }
    }
}

/// The first row is the first in table order, where lattice puts it: the first header group at
/// the top, the first footer group at the bottom. A row that `position: relative` moves above it
/// on screen does not take its place.
#[test]
fn an_outside_marker_image_follows_the_first_row_in_table_order() {
    let dot = png(12, 10);
    for rows in [
        r#"<tr><td id="cell">first</td></tr><tr style="position: relative; top: -60px"><td style="padding-top: 30px">second</td></tr>"#,
        r#"<tbody><tr><td id="cell">first</td></tr><tr style="position: relative; top: -60px"><td style="padding-top: 30px">second</td></tr></tbody>"#,
        r#"<tfoot><tr><td>foot</td></tr></tfoot><tbody><tr><td id="cell">first</td></tr></tbody>"#,
        r#"<tbody><tr><td>body</td></tr></tbody><thead><tr><td id="cell">head</td></tr></thead>"#,
        r#"<thead></thead><tbody><tr><td id="cell">first</td></tr></tbody>"#,
    ] {
        let html = format!(
            r#"<body style="margin: 0"><ul style="margin: 0; padding: 90px 0 0 40px; list-style-image: url({dot})"><li id="item"><table style="border-spacing: 10px">{rows}</table></li></ul></body>"#
        );
        let laid = lay_out(&html, "item", "cell", true);
        let image = laid.image.unwrap_or_else(|| panic!("{rows}: image"));
        let cell = laid.cells[0];
        assert!(
            close(image.y + image.height, cell.y + cell.height),
            "{rows}: image bottom {}, expected {}",
            image.y + image.height,
            cell.y + cell.height
        );
    }
}

/// A cell whose first line a `<br>` leaves blank has that line's baseline, the strut's, not the
/// baseline of its first text on the line after (CSS 2 §10.8.1). For the marker and for a cell
/// next to it on the baseline alike.
#[test]
fn a_blank_first_line_in_a_cell_has_the_struts_baseline() {
    let dot = png(12, 10);
    let ascent = baseline_below_text_top(16.0, 12, 10);
    // (cell content, the element holding the text, extra above the blank line)
    for (content, text_in, above) in [
        (r#"<br>first"#, "cell", 0.0),
        (r#"<span><br></span>first"#, "cell", 0.0),
        (
            r#"<div id="inner" style="padding-top: 5px"><br>first</div>"#,
            "inner",
            5.0,
        ),
    ] {
        let html = format!(
            r#"<body style="margin: 0"><ul style="margin: 0; padding: 60px 0 0 40px; list-style-image: url({dot})"><li id="item"><table style="border-spacing: 10px"><tr><td id="cell" style="vertical-align: baseline; padding: 7px">{content}</td></tr></table></li></ul></body>"#
        );
        let laid = lay_out(&html, "item", text_in, true);
        let image = laid.image.unwrap_or_else(|| panic!("{content}: image"));
        let expected = laid.cells[0].y + above + ascent;
        assert!(
            close(image.y + image.height, expected),
            "{content}: image bottom {}, expected {expected}; cell {:?} text {:?}",
            image.y + image.height,
            laid.cells[0],
            laid.text
        );
    }
    // The cell next to it lines its first line up with the blank one.
    let html = r#"<body style="margin: 0"><ul style="margin: 0; padding: 60px 0 0 40px"><li id="item"><table style="border-spacing: 10px"><tr><td id="cell" style="vertical-align: baseline"><br>first</td><td id="cell2" style="vertical-align: baseline">next</td></tr></table></li></ul></body>"#;
    let laid = lay_out(html, "item", "cell2", true);
    assert!(
        close(laid.text.y, laid.cells[0].y),
        "next to it: text {:?}, cells {:?}",
        laid.text,
        laid.cells
    );
    let row = |content: &str| {
        let html = format!(
            r#"<body style="margin: 0"><ul style="margin: 0; padding: 60px 0 0 40px"><li id="item"><table style="border-spacing: 10px"><tr><td id="cell" style="vertical-align: baseline">{content}</td><td id="cell2" style="vertical-align: baseline">next</td></tr></table></li></ul></body>"#
        );
        (
            lay_out(&html, "item", "cell", true),
            lay_out(&html, "item", "cell2", true),
        )
    };
    // A box out of flow is on no line: the first line is the text's, and the cell next to it
    // lines up with that.
    let (first, next) = row(r#"<div style="position: absolute; top: 300px"><br></div>first"#);
    assert!(
        close(next.text.y, first.text.y),
        "out of flow: next {:?}, first {:?}",
        next.text,
        first.text
    );
    // Here something before the `<br>` makes the first line taller than the strut or puts it
    // lower than the cell's top, so it is not the blank line of the strut, and the cell next to
    // it does not line up with the cell's top. Where it should line up is not tested here.
    let image = png(12, 30);
    for content in [
        format!(r#"<img src="{image}"><br>first"#),
        r#"<div style="height: 20px"></div><br>first"#.to_string(),
        r#"<span style="padding: 0 3px; font-size: 40px"></span><br>first"#.to_string(),
        r#"<span style="font-size: 40px"><br></span>first"#.to_string(),
    ] {
        let (first, next) = row(&content);
        assert!(
            next.text.y > next.cells[1].y + 1.0,
            "{content}: next {:?} at the top of its cell {:?}; first {:?}",
            next.text,
            next.cells[1],
            first.text
        );
    }
}

/// A `<br>` that is not displayed breaks no line, so it leaves no blank line either: the cell's
/// baseline is that of the text on its first line, here larger than the cell's own font.
#[test]
fn a_hidden_break_leaves_no_blank_first_line() {
    let span = r#"style="font-size: 40px; line-height: 40px""#;
    let html = format!(
        r#"<body style="margin: 0"><ul style="margin: 0; padding: 60px 0 0 40px"><li id="item"><table><tr><td style="vertical-align: baseline"><br style="display: none"><span id="one" {span}>first</span></td><td style="vertical-align: baseline"><span id="two" {span}>next</span></td></tr></table></li></ul></body>"#
    );
    let one = lay_out(&html, "item", "one", true).text;
    let two = lay_out(&html, "item", "two", true).text;
    assert!(close(one.y, two.y), "first {one:?}, next {two:?}");
}

/// A table with no text in it still gives the item its first baseline: the bottom of its first
/// row's lowest cell, not the line after the table.
#[test]
fn an_outside_marker_image_sits_on_a_table_of_empty_cells() {
    let dot = png(12, 10);
    for (wrap, cells) in [
        ("", r#"<td id="cell" style="height: 40px"></td>"#),
        (
            "",
            r#"<td id="cell" style="height: 40px"></td><td id="cell2" style="height: 25px"></td>"#,
        ),
        ("<div>", r#"<td id="cell" style="height: 40px; padding: 5px"></td>"#),
    ] {
        let close_wrap = if wrap.is_empty() { "" } else { "</div>" };
        let html = format!(
            r#"<body style="margin: 0"><ul style="margin: 0; padding: 60px 0 0 40px; list-style-image: url({dot})"><li id="item">{wrap}<table style="border-spacing: 10px"><tr>{cells}</tr></table>{close_wrap}<p id="after">after</p></li></ul></body>"#
        );
        let laid = lay_out(&html, "item", "after", true);
        let image = laid.image.unwrap_or_else(|| panic!("{cells}: image"));
        let lowest = laid
            .cells
            .iter()
            .map(|cell| cell.y + cell.height)
            .fold(f64::MIN, f64::max);
        assert!(
            close(image.y + image.height, lowest),
            "{wrap}{cells}: image bottom {}, expected {lowest}; cells {:?} text {:?}",
            image.y + image.height,
            laid.cells,
            laid.text
        );
    }
}

/// A table with no rows has no baseline, and the item takes its first baseline from what comes
/// after it: here the next table, whose first row has no baseline-aligned cell, so its baseline
/// is the bottom of the cell's content (CSS 2 §17.5.3). With no empty table first, the same.
#[test]
fn an_outside_marker_image_passes_a_table_without_rows() {
    let dot = png(12, 10);
    for empty in [
        "",
        r#"<table style="border-spacing: 10px"></table>"#,
        r#"<table style="border-spacing: 10px"><tbody></tbody></table>"#,
    ] {
        let html = format!(
            r#"<body style="margin: 0"><ul style="margin: 0; padding: 60px 0 0 40px; list-style-image: url({dot})"><li id="item">{empty}<table style="border-spacing: 10px"><tr><td id="cell">first</td></tr></table></li></ul></body>"#
        );
        let laid = lay_out(&html, "item", "cell", true);
        let image = laid.image.unwrap_or_else(|| panic!("{empty}: image"));
        let expected = laid.cells[0].y + laid.cells[0].height;
        assert!(
            close(image.y + image.height, expected),
            "{empty}: image bottom {}, expected {expected}; cell {:?}",
            image.y + image.height,
            laid.cells[0]
        );
    }
}

/// A cell that says nothing about `vertical-align` is on the baseline, its initial value, so the
/// table's first baseline is its first line's (css-tables-3 §3.10.2). So is the anonymous cell
/// around what sits in a `display: table` box itself (§2.2.1).
#[test]
fn an_outside_marker_image_sits_on_the_first_line_of_a_cell_with_no_vertical_align() {
    let dot = png(12, 10);
    let baseline = baseline_below_text_top(16.0, 12, 10);
    for table in [
        r#"<div style="display: table"><span id="cell">first</span></div>"#,
        r#"<div style="display: table; padding: 5px; border: 3px solid"><span id="cell">first</span></div>"#,
        r#"<div style="display: table"><div style="display: table-cell; padding-top: 9px"><span id="cell">first</span></div></div>"#,
        // the second cell's deeper baseline moves the first cell's text down to it
        r#"<div style="display: table"><div style="display: table-row"><div style="display: table-cell"><span id="cell">first</span></div><div style="display: table-cell; font-size: 30px">x</div></div></div>"#,
        // declared, as inherited from a table that says nothing: the initial value too
        r#"<div style="display: table"><div style="display: table-cell; vertical-align: inherit"><span id="cell">first</span></div></div>"#,
        // a table's or row's value is not the cell's: `vertical-align` does not inherit
        r#"<div style="display: table; vertical-align: top"><div style="display: table-cell"><span id="cell">first</span></div></div>"#,
        r#"<div style="display: table"><div style="display: table-row; vertical-align: middle"><div style="display: table-cell"><span id="cell">first</span></div></div></div>"#,
        // a length is the baseline too, not the row's `middle`
        r#"<table><tr><td style="vertical-align: 5px"><span id="cell">first</span></td></tr></table>"#,
    ] {
        let html = format!(
            r#"<body style="margin: 0"><ul style="margin: 0; padding: 60px 0 0 40px; list-style-image: url({dot})"><li id="item">{table}</li></ul></body>"#
        );
        let laid = lay_out(&html, "item", "cell", true);
        let image = laid.image.unwrap_or_else(|| panic!("{table}: image"));
        let expected = laid.text.y + baseline;
        assert!(
            close(image.y + image.height, expected),
            "{table}: image bottom {}, expected {expected}; text {:?}",
            image.y + image.height,
            laid.text
        );
    }
}

/// A table's first baseline is its first row's, and a row's comes from its cells
/// (css-tables-3 §3.10.2): a table whose first row has no cell has none, and the marker goes on
/// to the next one.
#[test]
fn an_outside_marker_image_passes_a_table_whose_first_row_has_no_cell() {
    let dot = png(12, 10);
    let empty_first_row =
        r#"<table style="border-spacing: 10px"><tbody><tr></tr><tr><td>second</td></tr></tbody></table>"#;
    // (what comes first in the item, then the table or text with the first baseline)
    let table = r#"<table style="border-spacing: 10px"><tr><td id="cell">first</td></tr></table>"#;
    let text = r#"<span id="cell">first</span>"#;
    let cases = [
        (
            r#"<table style="border-spacing: 10px"><tr></tr></table>"#.to_string(),
            table,
        ),
        (empty_first_row.to_string(), table),
        (
            r#"<table style="border-spacing: 10px"><thead><tr> </tr></thead><tr><td>body</td></tr></table>"#
                .to_string(),
            table,
        ),
        (
            r#"<div style="display: table"><div style="display: table-row"></div></div>"#.to_string(),
            table,
        ),
        (format!("<div>{empty_first_row}</div>"), table),
        (empty_first_row.to_string(), text),
        (format!("<div>{empty_first_row}</div>"), text),
    ];
    let baseline = baseline_below_text_top(16.0, 12, 10);
    for (empty, then) in cases {
        let html = format!(
            r#"<body style="margin: 0"><ul style="margin: 0; padding: 60px 0 0 40px; list-style-image: url({dot})"><li id="item">{empty}{then}</li></ul></body>"#
        );
        let laid = lay_out(&html, "item", "cell", true);
        let image = laid.image.unwrap_or_else(|| panic!("{empty}: image"));
        let expected = if then == text {
            laid.text.y + baseline
        } else {
            laid.cells[0].y + laid.cells[0].height
        };
        assert!(
            close(image.y + image.height, expected),
            "{empty} {then}: image bottom {}, expected {expected}; cell {:?} text {:?}",
            image.y + image.height,
            laid.cells[0],
            laid.text
        );
    }
}

/// The marker's own line (its white-space and font) does not move the image off the table's first
/// baseline: the strut that line gets stays out of the image's box.
#[test]
fn an_outside_marker_image_on_a_table_ignores_the_markers_own_line() {
    let dot = png(12, 10);
    for marker in [
        "",
        "white-space: normal",
        "white-space: nowrap",
        "white-space: normal; font-size: 30px",
        "font-size: 6px",
        "white-space: nowrap; font-size: 6px",
    ] {
        let html = format!(
            r#"<head><style>li::marker {{ {marker} }}</style></head><body style="margin: 0"><ul style="margin: 0; padding: 60px 0 0 40px; list-style-image: url({dot})"><li id="item"><table style="border-spacing: 10px"><tr><td id="cell" style="padding: 7px">first</td><td id="cell2">x</td></tr></table></li></ul></body>"#
        );
        let laid = lay_out(&html, "item", "cell", true);
        let image = laid.image.unwrap_or_else(|| panic!("{marker}: image"));
        let bottom = image.y + image.height;
        let lowest = laid
            .cells
            .iter()
            .map(|cell| cell.y + cell.height)
            .fold(f64::MIN, f64::max);
        assert!(
            close(bottom, lowest),
            "li::marker {{ {marker} }}: image bottom {bottom}, expected {lowest}; cells {:?}",
            laid.cells
        );
    }
}

/// The same inside an outer table's cell, where the inner table is laid out after the outer one,
/// and after a relayout of the same tree.
#[test]
fn a_marker_image_on_a_table_holds_in_a_cell_and_after_a_relayout() {
    let dot = png(12, 10);
    let list = format!(
        r#"<ul style="margin: 0; padding: 60px 0 0 40px; list-style-image: url({dot})"><li id="item"><table style="border-spacing: 10px"><tr><td id="cell" style="padding: 7px">first</td></tr></table></li></ul>"#
    );
    let in_cell = format!(r#"<body style="margin: 0"><table><tr><td>{list}</td></tr></table></body>"#);
    let laid = lay_out(&in_cell, "item", "cell", true);
    let image = laid.image.expect("image");
    let cell = laid.cells[0];
    assert!(
        close(image.y + image.height, cell.y + cell.height),
        "in a cell: {image:?} on {cell:?}"
    );

    use crate::common::document::pipeline_doc::is_marker_image;
    use crate::common::geo::Dimension;
    use crate::common::media::MediaStore;
    use crate::layouter::taffy::TaffyLayouter;
    use crate::layouter::CanLayout as _;
    use crate::rendertree_builder::tree::RenderTree;
    let html = format!(r#"<body style="margin: 0">{list}</body>"#);
    let a = adapter(&html);
    let cell = element(&a, "cell");
    let mut rt = RenderTree::new(Arc::new(a));
    rt.parse().expect("render tree");
    let store = Arc::new(MediaStore::new());
    store.set_synchronous_fetch(true);
    let mut layouter = TaffyLayouter::with_font_system_and_media_store(
        Arc::new(parking_lot::Mutex::new(gosub_fontmanager::ParleyFontSystem::new())),
        store,
    );
    let mut tree = layouter.layout(rt, Some(Dimension::new(800.0, 600.0)), 1.0);
    for width in [500.0, 800.0, 800.0] {
        layouter.relayout(&mut tree, Some(Dimension::new(width, 600.0)));
        let image = tree
            .arena
            .values()
            .find(|el| is_marker_image(el.dom_node_id))
            .expect("image")
            .box_model
            .border_box;
        let content = tree
            .arena
            .values()
            .find(|el| el.dom_node_id == cell)
            .expect("cell")
            .box_model
            .content_box;
        assert!(
            close(image.y + image.height, content.y + content.height),
            "at {width}px: {image:?} on {content:?}"
        );
    }
}

/// An item whose first line holds only a `<br>` still has that line, and its strut's baseline:
/// the image goes there, not onto the next line.
#[test]
fn a_marker_image_sits_on_a_first_line_that_holds_only_a_break() {
    let baseline = baseline_below_text_top(16.0, 12, 10);
    for position in ["outside", "inside"] {
        let laid = lay_out(
            &list(
                &format!("list-style: url({}) {position}", png(12, 10)),
                "",
                "<br>first item",
            ),
            "item",
            "item",
            true,
        );
        let image = laid.image.unwrap_or_else(|| panic!("{position}: image"));
        assert!(
            close(image.y + image.height, 60.0 + baseline),
            "{position}: on the first line's baseline: {image:?}, the text at {:?}",
            laid.text
        );
    }
}

/// The marker's own font sets the strut of the marker's line, not the item's: in a font larger
/// or smaller than the item's, or a line height of its own, the image still ends on the item's
/// baseline.
#[test]
fn a_marker_image_sits_on_the_baseline_in_a_font_of_its_own() {
    let baseline = baseline_below_text_top(16.0, 12, 10);
    for position in ["outside", "inside"] {
        for marker in [
            "font-size: 30px",
            "font-size: 8px",
            "line-height: 40px",
            "line-height: 0",
            "font: bold 24px monospace",
        ] {
            let laid = lay_out(
                &format!(
                    "<style>li::marker {{ {marker} }}</style>{}",
                    list(
                        &format!("list-style: url({}) {position}", png(12, 10)),
                        "",
                        "first item"
                    )
                ),
                "item",
                "item",
                true,
            );
            let image = laid.image.unwrap_or_else(|| panic!("{position} {marker}: image"));
            assert!(
                close(image.y + image.height - laid.text.y, baseline),
                "{position} {marker}: on the baseline: {image:?} {:?}",
                laid.text
            );
        }
    }
}
