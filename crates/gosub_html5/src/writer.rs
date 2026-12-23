use std::collections::HashMap;

use gosub_interface::config::HasDocument;
use gosub_interface::document::Document;
use gosub_interface::node::NodeType;
use gosub_shared::node::NodeId;

use crate::node::{HTML_NAMESPACE, SVG_NAMESPACE, XLINK_NAMESPACE};

/// Iterative HTML serialization and XML-compatible output for inline SVG consumers.
pub struct DocumentWriter;

impl DocumentWriter {
    /// Serialize a node and its descendants with HTML fragment serialization rules.
    pub fn write_from_node<C: HasDocument>(node_id: NodeId, doc: &C::Document) -> String {
        let mut buffer = String::new();
        write_node::<C>(node_id, doc, Format::Html, &|_| Vec::new(), &mut buffer);
        buffer
    }

    /// Serialize an inline SVG subtree for an XML consumer: escape all text, avoid HTML-only
    /// entities, and close every element, including HTML elements inside `foreignObject`.
    pub fn write_xml_from_node<C: HasDocument>(node_id: NodeId, doc: &C::Document) -> String {
        Self::write_svg_from_node::<C>(node_id, doc, &|_| Vec::new())
    }

    /// The same, with the attributes `attrs` gives for each element set on it in place of any
    /// attribute of the same name.
    pub fn write_svg_from_node<C: HasDocument>(
        node_id: NodeId,
        doc: &C::Document,
        attrs: &dyn Fn(NodeId) -> Vec<(&'static str, String)>,
    ) -> String {
        let mut buffer = String::new();
        write_node::<C>(node_id, doc, Format::Xml, attrs, &mut buffer);
        buffer
    }
}

/// The DOM's HTML output and its inline SVG decoder require different serialization rules.
#[derive(Clone, Copy, PartialEq)]
enum Format {
    Html,
    Xml,
}

/// Escape text or an attribute value without re-escaping the references written here.
/// HTML rules: <https://html.spec.whatwg.org/multipage/parsing.html#escapingString>.
fn write_escaped(value: &str, attribute: bool, format: Format, buf: &mut String) {
    for ch in value.chars() {
        match ch {
            '&' => buf.push_str("&amp;"),
            '\u{a0}' if format == Format::Html => buf.push_str("&nbsp;"),
            '<' => buf.push_str("&lt;"),
            '>' => buf.push_str("&gt;"),
            '"' if attribute => buf.push_str("&quot;"),
            // XML normalizes literal carriage returns, and attribute tabs/newlines, so use
            // character references to preserve the DOM values across the XML parse.
            '\r' if format == Format::Xml => buf.push_str("&#13;"),
            '\n' if format == Format::Xml && attribute => buf.push_str("&#10;"),
            '\t' if format == Format::Xml && attribute => buf.push_str("&#9;"),
            _ => buf.push(ch),
        }
    }
}

/// Only HTML elements give their text children a raw-text serialization context.
fn has_raw_text<C: HasDocument>(id: NodeId, doc: &C::Document) -> bool {
    if doc.namespace(id) != Some(HTML_NAMESPACE) {
        return false;
    }
    match doc.tag_name(id) {
        Some("style" | "script" | "xmp" | "iframe" | "noembed" | "noframes" | "plaintext") => true,
        Some("noscript") => doc.scripting_enabled(),
        _ => false,
    }
}

/// HTML void elements (including the obsolete serialization exceptions) have no contents or
/// closing tag. A foreign element with the same local name is not void.
fn serializes_as_void<C: HasDocument>(id: NodeId, name: &str, doc: &C::Document) -> bool {
    doc.namespace(id) == Some(HTML_NAMESPACE)
        && matches!(
            name,
            "area"
                | "base"
                | "basefont"
                | "bgsound"
                | "br"
                | "col"
                | "embed"
                | "frame"
                | "hr"
                | "img"
                | "input"
                | "keygen"
                | "link"
                | "meta"
                | "param"
                | "source"
                | "track"
                | "wbr"
        )
}

/// Write an attribute name back out as source text.
///
/// "Adjust foreign attributes" (HTML section 13.2.6.1) splits a namespaced attribute on a `<svg>` or
/// `<math>` element into a prefix and a local name, and the parser stores the pair space-joined
/// (`xlink:href` becomes `xlink href`, `xmlns` becomes `xmlns ` with an empty local name) because
/// that is the form the html5lib tree-construction tests expect. An attribute name can never
/// contain a space otherwise - the tokenizer ends the name there - so a space unambiguously marks
/// that pair, and serializing it verbatim would emit `xlink href="..."`, which is not well-formed.
/// Rejoin it with a colon.
fn write_attribute_name(name: &str, buf: &mut String) {
    match name.split_once(' ') {
        Some((prefix, "")) => buf.push_str(prefix),
        Some((prefix, local)) => {
            buf.push_str(prefix);
            buf.push(':');
            buf.push_str(local);
        }
        None => buf.push_str(name),
    }
}

/// Work stack for [`write_node`].
///
/// The pending work lives on the heap, so a page can nest as deep as it likes without running
/// out of stack. An inline `<svg>` is serialized on the layout path, on a 2 MiB tokio worker.
enum Step {
    /// Emit this node's own text, then queue its children.
    Enter(NodeId),
    /// Emit the closing tag of an element whose children have all been written.
    Close(NodeId),
    /// Emit a shadow root as the `<template shadowrootmode=...>` that declares it, then its
    /// children. Shadow trees can host further shadow trees, so this goes on the stack like
    /// anything else rather than recursing.
    ShadowRoot(NodeId),
    /// Close the template opened by [`Step::ShadowRoot`].
    CloseShadowRoot,
}

/// Check whether the root element needs namespace declarations for XML parsing.
/// HTML parsing can adjust foreign attributes without retaining their declarations.
/// Reads what is written: the attributes `attrs` gives as well, and shadow trees. What `attrs`
/// gives for each element goes into `overrides`, so the writer does not ask a second time.
fn missing_xml_namespaces<C: HasDocument>(
    root: NodeId,
    doc: &C::Document,
    attrs: &dyn Fn(NodeId) -> Vec<(&'static str, String)>,
    overrides: &mut HashMap<NodeId, Vec<(&'static str, String)>>,
) -> (bool, bool) {
    let mut pending = vec![root];
    let mut xlink_used = false;
    let mut root_xlink_declared = false;
    let mut root_default_declared = false;

    while let Some(id) = pending.pop() {
        // Only what `write_node` emits: elements with a name, and the shadow trees it writes out.
        match doc.node_type(id) {
            NodeType::ElementNode if doc.tag_name(id).is_some() => {}
            NodeType::ShadowRootNode if doc.shadow_root_init(id).is_some() => {
                pending.extend(doc.children(id).iter().copied());
                continue;
            }
            _ => continue,
        }
        let given = overrides.entry(id).or_insert_with(|| attrs(id));
        // a name with a lone surrogate is left out of XML, so it declares nothing
        let stored = doc
            .attributes(id)
            .into_iter()
            .flat_map(|attrs| attrs.iter_dom())
            .filter_map(|(name, _)| name.as_str());
        for name in stored.chain(given.iter().map(|(name, _)| *name)) {
            if name.starts_with("xlink ") || name.starts_with("xlink:") {
                xlink_used = true;
            }
            if id == root && (name == "xmlns xlink" || name == "xmlns:xlink") {
                root_xlink_declared = true;
            }
            if id == root && (name == "xmlns " || name == "xmlns") {
                root_default_declared = true;
            }
        }
        pending.extend(doc.children(id).iter().copied());
        pending.extend(doc.shadow_root(id));
    }

    let needs_svg_namespace = doc.namespace(root) == Some(SVG_NAMESPACE) && !root_default_declared;
    let needs_xlink_namespace = xlink_used && !root_xlink_declared;
    (needs_svg_namespace, needs_xlink_namespace)
}

/// Append a subtree in the selected format using a heap work stack to keep deep trees stack-safe.
/// Shadow roots are emitted as declarative templates before their host's light children.
fn write_node<C: HasDocument>(
    root: NodeId,
    doc: &C::Document,
    format: Format,
    attrs: &dyn Fn(NodeId) -> Vec<(&'static str, String)>,
    buf: &mut String,
) {
    let mut stack = vec![Step::Enter(root)];
    let mut scanned = HashMap::new();
    let (add_svg_namespace, add_xlink_namespace) =
        if format == Format::Xml && doc.node_type(root) == NodeType::ElementNode {
            missing_xml_namespaces::<C>(root, doc, attrs, &mut scanned)
        } else {
            (false, false)
        };

    while let Some(step) = stack.pop() {
        let id = match step {
            Step::Close(id) => {
                if let Some(name) = doc.tag_name(id) {
                    buf.push_str("</");
                    buf.push_str(name);
                    buf.push('>');
                }
                continue;
            }
            Step::CloseShadowRoot => {
                buf.push_str("</template>");
                continue;
            }
            Step::ShadowRoot(id) => {
                let Some(init) = doc.shadow_root_init(id) else {
                    continue;
                };
                buf.push_str("<template shadowrootmode=\"");
                buf.push_str(init.mode.as_attribute());
                buf.push('"');
                // The remaining declarative attributes are boolean; absent means the default.
                if init.delegates_focus {
                    buf.push_str(" shadowrootdelegatesfocus=\"\"");
                }
                if init.clonable {
                    buf.push_str(" shadowrootclonable=\"\"");
                }
                if init.serializable {
                    buf.push_str(" shadowrootserializable=\"\"");
                }
                buf.push('>');
                stack.push(Step::CloseShadowRoot);
                stack.extend(doc.children(id).iter().rev().copied().map(Step::Enter));
                continue;
            }
            Step::Enter(id) => id,
        };

        // Set by an element that hosts a shadow tree; pushed after its light children below.
        let mut shadow_root = None;
        // Whose children are written: a template writes its contents' (HTML 13.3, DOM Parsing).
        let mut children_of = id;

        match doc.node_type(id) {
            NodeType::DocumentNode => {}
            NodeType::DocTypeNode => {
                if let Some(name) = doc.doctype_name(id) {
                    buf.push_str("<!DOCTYPE ");
                    buf.push_str(name);
                    buf.push('>');
                }
            }
            NodeType::TextNode => {
                if let Some(value) = doc.text_value(id) {
                    if format == Format::Html && doc.parent(id).is_some_and(|parent| has_raw_text::<C>(parent, doc)) {
                        buf.push_str(value);
                    } else {
                        write_escaped(value, false, format, buf);
                    }
                }
            }
            NodeType::CommentNode => {
                if let Some(value) = doc.comment_value(id) {
                    buf.push_str("<!--");
                    buf.push_str(value);
                    buf.push_str("-->");
                }
            }
            NodeType::ElementNode => {
                // A nameless element writes nothing, children included.
                let Some(name) = doc.tag_name(id) else {
                    continue;
                };
                buf.push('<');
                buf.push_str(name);
                let overrides = scanned.remove(&id).unwrap_or_else(|| attrs(id));
                if let Some(attrs) = doc.attributes(id) {
                    for (attr_name, attr_value) in attrs.iter_dom() {
                        // A name with a lone surrogate is written as its text, with U+FFFD, so
                        // two such names can come out the same. HTML keeps the first on reparse;
                        // in XML a repeated name makes the whole document ill-formed, so there
                        // such a name is left out.
                        let attr_name = match (attr_name.as_str(), format) {
                            (Some(text), _) => text,
                            (None, Format::Html) => attr_name.lossy(),
                            (None, Format::Xml) => continue,
                        };
                        if overrides.iter().any(|(name, _)| *name == attr_name) {
                            continue;
                        }
                        buf.push(' ');
                        write_attribute_name(attr_name, buf);
                        buf.push_str("=\"");
                        write_escaped(attr_value.lossy(), true, format, buf);
                        buf.push('"');
                    }
                }
                for (attr_name, attr_value) in &overrides {
                    buf.push(' ');
                    buf.push_str(attr_name);
                    buf.push_str("=\"");
                    write_escaped(attr_value, true, format, buf);
                    buf.push('"');
                }
                if id == root && add_svg_namespace {
                    buf.push_str(" xmlns=\"");
                    buf.push_str(SVG_NAMESPACE);
                    buf.push('"');
                }
                if id == root && add_xlink_namespace {
                    buf.push_str(" xmlns:xlink=\"");
                    buf.push_str(XLINK_NAMESPACE);
                    buf.push('"');
                }
                buf.push('>');
                if format == Format::Html && serializes_as_void::<C>(id, name, doc) {
                    continue;
                }
                stack.push(Step::Close(id));

                // A shadow host's tree is written back out as the declarative template that
                // produced it, ahead of the light children - the form that reparses into the
                // same document. `getHTML()` emits only shadow roots flagged serializable; this
                // writer is a round-trip of the whole tree, so it emits every one.
                shadow_root = doc.shadow_root(id);
                if let Some(contents) = doc
                    .template_contents(id)
                    .filter(|&contents| doc.node_type(contents) == NodeType::DocumentFragmentNode)
                {
                    children_of = contents;
                }
            }
            // A host writes its shadow root through `Step::ShadowRoot`, wrapper included, and
            // never enters the root node itself - so this is only reached by a direct call on a
            // shadow root, which writes the tree's contents alone, like `shadowRoot.innerHTML`.
            // The declarative wrapper belongs to the host's serialization, not the root's.
            NodeType::ShadowRootNode => {}
            // Reached only by a direct call, which writes the fragment's children.
            NodeType::DocumentFragmentNode => {}
        }

        // Reversed, so they pop back in document order.
        stack.extend(doc.children(children_of).iter().rev().copied().map(Step::Enter));

        // Pushed last so it pops first: the shadow tree precedes the light children.
        if let Some(shadow_root) = shadow_root {
            stack.push(Step::ShadowRoot(shadow_root));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::write_attribute_name;

    fn name(input: &str) -> String {
        let mut buf = String::new();
        write_attribute_name(input, &mut buf);
        buf
    }

    #[test]
    fn adjusted_foreign_attributes_are_rejoined_with_a_colon() {
        // These are stored space-joined by "adjust foreign attributes". Written verbatim,
        // `xlink href="..."` is not valid XML.
        assert_eq!(name("xlink href"), "xlink:href");
        assert_eq!(name("xml space"), "xml:space");
        assert_eq!(name("xmlns xlink"), "xmlns:xlink");
    }

    #[test]
    fn an_empty_local_name_keeps_only_the_prefix() {
        // `xmlns` is stored as ("xmlns", ""), so the trailing space must not survive.
        assert_eq!(name("xmlns "), "xmlns");
    }

    #[test]
    fn ordinary_attribute_names_are_untouched() {
        assert_eq!(name("viewBox"), "viewBox");
        assert_eq!(name("data-foo"), "data-foo");
    }
}
