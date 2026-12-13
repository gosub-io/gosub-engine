use crate::node::{MATHML_NAMESPACE, SVG_NAMESPACE, XLINK_NAMESPACE, XMLNS_NAMESPACE};
use gosub_interface::config::HasDocument;
use gosub_interface::document::Document;
use gosub_interface::node::NodeType;
use gosub_shared::node::NodeId;

/// Generates a tree output that can be used for matching with the expected output
pub struct TreeOutputGenerator<C: HasDocument> {
    document: C::Document,
}

impl<C: HasDocument> TreeOutputGenerator<C> {
    /// Initializes a new tree output generator
    #[must_use]
    pub fn new(document: C::Document) -> Self {
        Self { document }
    }

    /// Generates a tree starting from `start`, treating it as the implicit root (not printed).
    pub fn generate_from(&self, start: NodeId) -> Vec<String> {
        /// A node to print at an indent level, or a line that goes out as it is.
        enum Step {
            Node(NodeId, usize),
            Line(String),
        }

        let mut output = Vec::new();
        // A stack, not recursion: template contents nest as deep as the input does.
        let mut stack = vec![Step::Node(start, 0)];
        while let Some(step) = stack.pop() {
            let (node_id, indent_level) = match step {
                Step::Line(line) => {
                    output.push(line);
                    continue;
                }
                Step::Node(node_id, indent_level) => (node_id, indent_level),
            };
            let mut children_of = node_id;
            let mut child_level = indent_level + 1;
            // Pushed after the children, so they pop first: printed between the node and them.
            let mut before_children = Vec::new();

            // Skip the document root - it's always the implicit container
            if indent_level > 0 {
                output.push(format!(
                    "| {}{}",
                    "  ".repeat(indent_level - 1),
                    self.output_node(node_id)
                ));

                if self.document.node_type(node_id) == NodeType::ElementNode {
                    if let Some(attrs) = self.document.attributes(node_id) {
                        let mut sorted_attrs: Vec<(&String, &String)> = attrs.iter().collect();
                        sorted_attrs.sort_by(|a, b| a.0.cmp(b.0));

                        for (key, value) in &sorted_attrs {
                            output.push(format!(r#"| {}{}="{}""#, "  ".repeat(indent_level), key, value));
                        }
                    }

                    // A shadow host's tree is printed under the host, before its light children,
                    // since the shadow root is not one of them.
                    if let Some(shadow_root) = self.document.shadow_root(node_id) {
                        before_children.push(Step::Node(shadow_root, indent_level + 1));
                    }

                    // Template tags have an extra "content" node in the test tree output, with
                    // the contents' children under it.
                    let is_html_template = self.document.tag_name(node_id) == Some("template")
                        && self.document.namespace(node_id) == Some(crate::node::HTML_NAMESPACE);
                    if is_html_template {
                        before_children.push(Step::Line(format!("| {}content", "  ".repeat(indent_level))));
                        child_level += 1;
                        if let Some(contents) = self
                            .document
                            .template_contents(node_id)
                            .filter(|&contents| self.document.node_type(contents) == NodeType::DocumentFragmentNode)
                        {
                            children_of = contents;
                        }
                    }
                }
            }

            stack.extend(
                self.document
                    .children(children_of)
                    .iter()
                    .rev()
                    .map(|&child| Step::Node(child, child_level)),
            );
            stack.extend(before_children.into_iter().rev());
        }
        output
    }

    /// Generate the output string for a single node
    fn output_node(&self, node_id: NodeId) -> String {
        match self.document.node_type(node_id) {
            NodeType::ElementNode => {
                let name = self.document.tag_name(node_id).unwrap_or("<unknown>");
                let ns_prefix = match self.document.namespace(node_id).unwrap_or("") {
                    MATHML_NAMESPACE => "math ",
                    SVG_NAMESPACE => "svg ",
                    XMLNS_NAMESPACE => "xml ",
                    XLINK_NAMESPACE => "xlink ",
                    _ => "",
                };
                format!("<{}{}>", ns_prefix, name)
            }
            NodeType::TextNode => {
                let value = self.document.text_value(node_id).unwrap_or("<unknown>");
                format!(r#""{}""#, value)
            }
            NodeType::CommentNode => {
                let value = self.document.comment_value(node_id).unwrap_or("");
                format!("<!-- {} -->", value)
            }
            NodeType::DocTypeNode => {
                let name = self.document.doctype_name(node_id).unwrap_or("");
                let pub_id = self.document.doctype_public_id(node_id).unwrap_or("");
                let sys_id = self.document.doctype_system_id(node_id).unwrap_or("");
                let doctype_text = if pub_id.is_empty() && sys_id.is_empty() {
                    name.to_owned()
                } else {
                    format!(r#"{name} "{pub_id}" "{sys_id}""#)
                };
                format!("<!DOCTYPE {}>", doctype_text.trim())
            }
            NodeType::ShadowRootNode => {
                let mode = self
                    .document
                    .shadow_root_init(node_id)
                    .map_or("open", |init| init.mode.as_attribute());
                format!("#shadow-root ({mode})")
            }
            NodeType::DocumentNode | NodeType::DocumentFragmentNode => String::new(),
        }
    }
}
