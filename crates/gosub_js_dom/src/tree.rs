//! The document as the bindings see it.
//!
//! [`DomTree`] is what every member reads and writes through. It is object-safe, so a realm
//! holds one document of any configuration (`Rc<RefCell<dyn DomTree>>`): a class's data is
//! one concrete type, and `#[interface]` takes no type parameter that could name the
//! document's. The required methods are one `Document` call each; the provided ones are the
//! DOM's definitions written over them (DOM section 4), for the reads `Document` has no
//! method for.

use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::node::HTML_NAMESPACE;
use gosub_interface::config::HasDocument;
use gosub_interface::document::Document;
use gosub_interface::node::NodeType;
use gosub_shared::node::NodeId;

/// A document, read through node ids.
pub trait DomTree {
    /// The document node.
    fn root(&self) -> NodeId;
    fn node_type(&self, id: NodeId) -> NodeType;
    fn parent(&self, id: NodeId) -> Option<NodeId>;
    /// In tree order. A shadow root is not among its host's children.
    fn children(&self, id: NodeId) -> &[NodeId];
    /// An element's local name; `None` for any other node.
    fn local_name(&self, id: NodeId) -> Option<&str>;
    /// An element's namespace; `None` for any other node, or an element in none.
    fn namespace(&self, id: NodeId) -> Option<&str>;
    /// A text node's data.
    fn text(&self, id: NodeId) -> Option<&str>;
    /// A comment's data.
    fn comment(&self, id: NodeId) -> Option<&str>;
    /// A doctype's name, public id and system id.
    fn doctype(&self, id: NodeId) -> Option<(&str, &str, &str)>;
    /// The first element in tree order whose id is `id`.
    fn element_by_id(&self, id: &str) -> Option<NodeId>;
    fn next_sibling(&self, id: NodeId) -> Option<NodeId>;
    /// Whether `id`'s shadow-including root is the document (DOM 4.2.2, "connected"): a
    /// node in the shadow tree of a connected host is connected.
    fn is_connected(&self, id: NodeId) -> bool;

    fn is_element(&self, id: NodeId) -> bool {
        self.node_type(id) == NodeType::ElementNode
    }

    /// Whether `id` is an element in the HTML namespace.
    fn is_html_element(&self, id: NodeId) -> bool {
        self.namespace(id) == Some(HTML_NAMESPACE)
    }

    /// A text node's or a comment's data: the `CharacterData` of DOM 4.10.
    fn character_data(&self, id: NodeId) -> Option<&str> {
        self.text(id).or_else(|| self.comment(id))
    }

    fn previous_sibling(&self, id: NodeId) -> Option<NodeId> {
        let siblings = self.children(self.parent(id)?);
        let at = siblings.iter().position(|&s| s == id)?;
        at.checked_sub(1).map(|before| siblings[before])
    }

    fn previous_element_sibling(&self, id: NodeId) -> Option<NodeId> {
        let siblings = self.children(self.parent(id)?);
        let at = siblings.iter().position(|&s| s == id)?;
        siblings[..at].iter().rev().copied().find(|&s| self.is_element(s))
    }

    fn next_element_sibling(&self, id: NodeId) -> Option<NodeId> {
        let siblings = self.children(self.parent(id)?);
        let at = siblings.iter().position(|&s| s == id)?;
        siblings[at + 1..].iter().copied().find(|&s| self.is_element(s))
    }

    fn first_element_child(&self, id: NodeId) -> Option<NodeId> {
        self.children(id).iter().copied().find(|&c| self.is_element(c))
    }

    fn last_element_child(&self, id: NodeId) -> Option<NodeId> {
        self.children(id).iter().rev().copied().find(|&c| self.is_element(c))
    }

    fn child_element_count(&self, id: NodeId) -> usize {
        self.children(id).iter().filter(|&&c| self.is_element(c)).count()
    }

    /// Whether `other` is `id` or one of its descendants.
    fn is_inclusive_ancestor(&self, id: NodeId, other: NodeId) -> bool {
        let mut at = Some(other);
        while let Some(node) = at {
            if node == id {
                return true;
            }
            at = self.parent(node);
        }
        false
    }

    /// `textContent` (DOM 4.4, "get text content"): the data of a text node or comment, the
    /// text of every text node below an element or fragment in tree order, and `None` for a
    /// document or doctype.
    fn text_content(&self, id: NodeId) -> Option<String> {
        match self.node_type(id) {
            NodeType::TextNode | NodeType::CommentNode => self.character_data(id).map(str::to_owned),
            NodeType::ElementNode | NodeType::ShadowRootNode => {
                let mut text = String::new();
                // a stack, not recursion: a parsed tree can be deeper than the call stack
                let mut stack: Vec<NodeId> = self.children(id).iter().rev().copied().collect();
                while let Some(node) = stack.pop() {
                    if let Some(data) = self.text(node) {
                        text.push_str(data);
                    }
                    stack.extend(self.children(node).iter().rev());
                }
                Some(text)
            }
            NodeType::DocumentNode | NodeType::DocTypeNode => None,
        }
    }

    /// The document element: the document's element child.
    fn document_element(&self) -> Option<NodeId> {
        self.first_element_child(self.root())
    }

    /// The first `head` child of the `html` document element (HTML 3.1.4, "the head
    /// element").
    fn head(&self) -> Option<NodeId> {
        let html = self.document_element().filter(|&e| self.is_html_named(e, "html"))?;
        self.children(html)
            .iter()
            .copied()
            .find(|&c| self.is_html_named(c, "head"))
    }

    /// The first `body` or `frameset` child of the `html` document element (HTML 3.1.4,
    /// "the body element").
    fn body(&self) -> Option<NodeId> {
        let html = self.document_element().filter(|&e| self.is_html_named(e, "html"))?;
        self.children(html)
            .iter()
            .copied()
            .find(|&c| self.is_html_named(c, "body") || self.is_html_named(c, "frameset"))
    }

    /// The document's doctype child.
    fn doctype_node(&self) -> Option<NodeId> {
        let root = self.root();
        self.children(root)
            .iter()
            .copied()
            .find(|&c| self.node_type(c) == NodeType::DocTypeNode)
    }

    /// Whether `id` is an HTML element with local name `name`.
    fn is_html_named(&self, id: NodeId, name: &str) -> bool {
        self.is_html_element(id) && self.local_name(id) == Some(name)
    }
}

impl<C: HasDocument<Document = Self>> DomTree for DocumentImpl<C> {
    fn root(&self) -> NodeId {
        Document::root(self)
    }

    fn node_type(&self, id: NodeId) -> NodeType {
        Document::node_type(self, id)
    }

    fn parent(&self, id: NodeId) -> Option<NodeId> {
        Document::parent(self, id)
    }

    /// A template's contents are among its children, as the document keeps them, where the
    /// DOM puts them in the template's `content` fragment.
    fn children(&self, id: NodeId) -> &[NodeId] {
        Document::children(self, id)
    }

    fn local_name(&self, id: NodeId) -> Option<&str> {
        self.tag_name(id)
    }

    fn namespace(&self, id: NodeId) -> Option<&str> {
        Document::namespace(self, id)
    }

    fn text(&self, id: NodeId) -> Option<&str> {
        self.text_value(id)
    }

    fn comment(&self, id: NodeId) -> Option<&str> {
        self.comment_value(id)
    }

    fn doctype(&self, id: NodeId) -> Option<(&str, &str, &str)> {
        Some((
            self.doctype_name(id)?,
            self.doctype_public_id(id).unwrap_or_default(),
            self.doctype_system_id(id).unwrap_or_default(),
        ))
    }

    fn element_by_id(&self, id: &str) -> Option<NodeId> {
        self.node_by_named_id(id)
    }

    fn next_sibling(&self, id: NodeId) -> Option<NodeId> {
        Document::next_sibling(self, id)
    }

    fn is_connected(&self, id: NodeId) -> bool {
        let mut root = self.tree_root(id);
        // a shadow root is not its host's child: go on from the host
        while let Some(host) = self.shadow_host(root) {
            root = self.tree_root(host);
        }
        root == Document::root(self)
    }
}
