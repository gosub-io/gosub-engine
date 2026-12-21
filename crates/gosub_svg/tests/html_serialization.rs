//! The HTML writer's SVG consumer must receive XML, including for mixed HTML/SVG trees.

use gosub_css3::system::Css3System;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::html_compile;
use gosub_html5::parser::Html5Parser;
use gosub_interface::config::ModuleConfiguration;
use gosub_interface::document::Document;
use gosub_shared::dom_string::DomString;
use gosub_svg::SVGDocument;

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

/// An HTML-parsed SVG reaches the XML decoder with escaped values and balanced foreign HTML tags.
#[test]
fn an_inline_svg_with_escaped_values_and_foreign_html_decodes() -> Result<(), Box<dyn std::error::Error>> {
    let doc = html_compile::<Config>(
        r#"<svg id="target" xmlns="http://www.w3.org/2000/svg" width="20" height="10">
          <desc data-value="&amp;&quot;&lt;&gt;&nbsp;">A &amp; B &lt; C &gt; D &nbsp; &amp;nbsp;</desc>
          <foreignObject><div><br><script>if (a < b && b > c) "&nbsp;";</script></div></foreignObject>
          <rect width="20" height="10"/>
        </svg>"#,
    );
    let id = doc.node_by_named_id("target").ok_or("inline SVG was not parsed")?;
    // Decoding can succeed even if descriptive or foreign HTML content was lost.
    let xml = doc.write_xml_from_node(id);
    assert!(xml.contains("data-value=\"&amp;&quot;&lt;&gt;\u{a0}\""));
    assert!(xml.contains("A &amp; B &lt; C &gt; D \u{a0} &amp;nbsp;"));
    assert!(xml.contains("<br></br>"));
    assert!(xml.contains(r#"<script>if (a &lt; b &amp;&amp; b &gt; c) "&amp;nbsp;";</script>"#));
    let svg = SVGDocument::from_html_doc::<Config>(id, doc)?;
    assert_eq!(svg.tree.size().width(), 20.0);
    assert_eq!(svg.tree.size().height(), 10.0);
    assert!(svg.tree.root().has_children(), "the rectangle must survive decoding");
    Ok(())
}

/// Names that differ only in a lone surrogate have the same text. XML must not get the same
/// name twice, or the decoder refuses the whole image, so such a name is left out of it.
#[test]
fn an_inline_svg_with_lone_surrogate_names_decodes() -> Result<(), Box<dyn std::error::Error>> {
    let mut doc = html_compile::<Config>(
        r#"<svg id="target" xmlns="http://www.w3.org/2000/svg" width="20" height="10">
          <rect width="20" height="10"/>
        </svg>"#,
    );
    let id = doc.node_by_named_id("target").ok_or("inline SVG was not parsed")?;
    doc.set_attribute(id, &DomString::from_utf16(&[0x61, 0xD800]), "1");
    doc.set_attribute(id, &DomString::from_utf16(&[0x61, 0xDC00]), "2");
    doc.set_attribute(id, "a\u{fffd}", "3");
    let xml = doc.write_xml_from_node(id);
    assert_eq!(xml.matches("a\u{fffd}=").count(), 1, "{xml}");
    assert!(xml.contains("a\u{fffd}=\"3\""));
    let svg = SVGDocument::from_html_doc::<Config>(id, doc)?;
    assert_eq!(svg.tree.size().width(), 20.0);
    assert!(svg.tree.root().has_children(), "the rectangle must survive decoding");
    Ok(())
}

#[test]
fn an_inline_svg_without_xmlns_declarations_decodes() -> Result<(), Box<dyn std::error::Error>> {
    let doc = html_compile::<Config>(
        r##"<svg id="target" width="20" height="10">
          <a xlink:href="#x"><rect width="20" height="10"/></a>
        </svg>"##,
    );
    let id = doc.node_by_named_id("target").ok_or("inline SVG was not parsed")?;
    let xml = doc.write_xml_from_node(id);

    assert!(xml.contains("xmlns=\"http://www.w3.org/2000/svg\""));
    assert!(xml.contains("xmlns:xlink=\"http://www.w3.org/1999/xlink\""));

    let svg = SVGDocument::from_html_doc::<Config>(id, doc)?;
    assert_eq!(svg.tree.size().width(), 20.0);
    assert!(svg.tree.root().has_children(), "the rectangle must survive decoding");
    Ok(())
}

/// An `xlink:` attribute that only a shadow tree inside `foreignObject` uses still gets its
/// declaration: the writer writes shadow trees out, so the scan for prefixes reads them too.
#[test]
fn an_xlink_attribute_in_a_shadow_tree_is_declared() -> Result<(), Box<dyn std::error::Error>> {
    let doc = html_compile::<Config>(
        r##"<svg id="target" width="20" height="10">
          <foreignObject><div><template shadowrootmode="open"><svg><a xlink:href="#x"></a></svg></template></div></foreignObject>
          <rect width="20" height="10"/>
        </svg>"##,
    );
    let id = doc.node_by_named_id("target").ok_or("inline SVG was not parsed")?;
    let xml = doc.write_xml_from_node(id);
    assert!(xml.contains("xlink:href"), "the shadow tree must be written: {xml}");
    assert!(xml.contains("xmlns:xlink=\"http://www.w3.org/1999/xlink\""), "{xml}");

    let svg = SVGDocument::from_html_doc::<Config>(id, doc)?;
    assert!(svg.tree.root().has_children(), "the rectangle must survive decoding");
    Ok(())
}
