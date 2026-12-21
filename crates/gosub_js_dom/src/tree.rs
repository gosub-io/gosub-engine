//! The document as the bindings see it.
//!
//! [`DomTree`] is what every member reads and writes through. It is object-safe, so a realm
//! holds one document of any configuration (`Rc<RefCell<dyn DomTree>>`): a class's data is
//! one concrete type, and `#[interface]` takes no type parameter that could name the
//! document's. The required methods are one `Document` call each; the provided ones are the
//! DOM's definitions written over them (DOM section 4), for the reads `Document` has no
//! method for.

use std::sync::Arc;

use gosub_html5::document::attributes;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::document::markup;
use gosub_html5::document::mutation::{self, MutationError};
use gosub_html5::document::query::{self, Collection};
use gosub_html5::document::token_list;
use gosub_html5::node::HTML_NAMESPACE;
use gosub_interface::config::HasDocument;
use gosub_interface::document::Document;
use gosub_interface::interaction::InteractionState;
use gosub_interface::node::{NodeType, QuirksMode, ShadowRootInit};
use gosub_shared::byte_stream::Location;
use gosub_shared::dom_string::DomString;
use gosub_shared::node::NodeId;

/// A document, read and changed through node ids.
pub trait DomTree {
    /// The document node of the page. The store can hold other documents, such as a copy
    /// a script made.
    fn root(&self) -> NodeId;
    /// The node document of `id` (DOM 4.4); a document is its own.
    fn owner_document(&self, id: NodeId) -> NodeId;
    /// A template's contents (HTML 4.12.3): the fragment its children go in.
    fn template_contents(&self, id: NodeId) -> Option<NodeId>;
    fn node_type(&self, id: NodeId) -> NodeType;
    fn parent(&self, id: NodeId) -> Option<NodeId>;
    /// In tree order. A shadow root is not among its host's children.
    fn children(&self, id: NodeId) -> &[NodeId];
    /// An element's local name; `None` for any other node.
    fn local_name(&self, id: NodeId) -> Option<&str>;
    /// An element's namespace; `None` for any other node, or an element in none.
    fn namespace(&self, id: NodeId) -> Option<&str>;
    /// A text node's data.
    fn text(&self, id: NodeId) -> Option<&DomString>;
    /// A comment's data.
    fn comment(&self, id: NodeId) -> Option<&DomString>;
    /// A doctype's name, public id and system id.
    fn doctype(&self, id: NodeId) -> Option<(&str, &str, &str)>;
    /// The first element in tree order in `document` whose id is `id`, lone surrogates
    /// included.
    fn element_by_id(&self, document: NodeId, id: &DomString) -> Option<NodeId>;
    fn next_sibling(&self, id: NodeId) -> Option<NodeId>;
    fn previous_sibling(&self, id: NodeId) -> Option<NodeId>;
    /// Whether `id`'s shadow-including root is a document (DOM 4.2.2, "connected"), the page's
    /// or another: a node in the shadow tree of a connected host is connected.
    fn is_connected(&self, id: NodeId) -> bool;
    /// Whether `id` is a node of the document, in the tree or not.
    fn has_node(&self, id: NodeId) -> bool;
    /// The id the next node made gets. Ids only grow, so the nodes made since an earlier
    /// answer are the ones from it up to this one.
    fn next_node_id(&self) -> NodeId;
    /// The host of shadow root `id`.
    fn shadow_host(&self, id: NodeId) -> Option<NodeId>;
    /// The shadow root of host `id`.
    fn shadow_root(&self, id: NodeId) -> Option<NodeId>;
    /// The host of DocumentFragment `id`: a shadow root's host, or the template whose contents
    /// `id` is.
    fn fragment_host(&self, id: NodeId) -> Option<NodeId>;
    /// The flags shadow root `id` was attached with.
    fn shadow_root_init(&self, id: NodeId) -> Option<ShadowRootInit>;
    /// Whether shadow root `id` came from markup and no script took it over yet.
    fn is_declarative_shadow_root(&self, id: NodeId) -> bool;
    fn set_declarative_shadow_root(&mut self, id: NodeId, declarative: bool);
    /// A new shadow root for `host`; `None` when `host` cannot have one: not an HTML element,
    /// not a valid shadow host name, or a host already.
    fn attach_shadow_root(&mut self, host: NodeId, init: ShadowRootInit) -> Option<NodeId>;
    /// Deletes `root` and every node below it from the document, shadow trees and template
    /// contents included, unless the host holds one of them ([`DocumentImpl::pin`]): then it
    /// deletes nothing and returns false. `root` is the root of a detached tree no script reaches any more.
    fn free_tree(&mut self, root: NodeId) -> bool;
    /// Takes the document for the realm that holds `token`: false when another realm has it.
    fn claim_scripting(&mut self, token: &Arc<()>) -> bool;
    /// How many nodes stopped being pinned ([`DocumentImpl::pins_released`]).
    fn pins_released(&self) -> u64;

    /// "Pre-insert" `node` into `parent` before `child` (DOM 4.2.3), moving it from where it
    /// was. Returns `node`.
    fn pre_insert(&mut self, node: NodeId, parent: NodeId, child: Option<NodeId>) -> Result<NodeId, MutationError>;
    /// "Replace" `child` with `node` within `parent` (DOM 4.2.3). Returns `child`.
    fn replace_child(&mut self, child: NodeId, node: NodeId, parent: NodeId) -> Result<NodeId, MutationError>;
    /// "Pre-remove" `child` from `parent` (DOM 4.2.3). The child stays in the document, with
    /// its subtree. Returns `child`.
    fn pre_remove(&mut self, child: NodeId, parent: NodeId) -> Result<NodeId, MutationError>;
    /// "String replace all" (DOM 4.2.3): `parent`'s children make way for one text node with
    /// `data`, or none when `data` is empty.
    fn replace_all_with_text(&mut self, parent: NodeId, data: DomString);
    /// "Replace all" (DOM 4.2.3) with `nodes`: new nodes from [`DomTree::parse_fragment`].
    fn replace_all(&mut self, parent: NodeId, nodes: &[NodeId]);
    /// `replaceChildren` (DOM 4.2.6): `node`, or a fragment's children, in place of
    /// `parent`'s children, once "ensure pre-insert validity" passed.
    fn replace_children(&mut self, parent: NodeId, node: NodeId) -> Result<(), MutationError>;
    /// The HTML fragment parsing algorithm (HTML 13.4) on `markup` with `context` as the
    /// context element, or a `body` element when `None`: the top-level nodes, not in the tree.
    fn parse_fragment(&mut self, context: Option<NodeId>, markup: &str) -> Vec<NodeId>;
    /// The HTML serialization of `id` and its subtree, as `outerHTML` gives it.
    fn serialize(&self, id: NodeId) -> String;
    /// "createElement" (DOM 4.5): an HTML element of `document` named `local_name` in ASCII
    /// lower case, not in the tree; refused for a name that is not a valid element local name.
    fn create_html_element(&mut self, document: NodeId, local_name: &str) -> Result<NodeId, MutationError>;
    /// A text node of `document`, not in the tree.
    fn create_text(&mut self, document: NodeId, data: DomString) -> NodeId;
    /// A comment of `document`, not in the tree.
    fn create_comment(&mut self, document: NodeId, data: DomString) -> NodeId;
    /// An empty DocumentFragment of `document` (DOM 4.7).
    fn create_document_fragment(&mut self, document: NodeId) -> NodeId;
    /// "createElementNS" (DOM 4.5): an element of `document` in `namespace` named
    /// `qualified_name`, not in the tree.
    fn create_element_ns(
        &mut self,
        document: NodeId,
        namespace: Option<&str>,
        qualified_name: &str,
    ) -> Result<NodeId, MutationError>;
    /// `url` parsed against the document's URL and serialized; `None` when it does not parse,
    /// or the document has no URL.
    fn resolve_url(&self, url: &str) -> Option<String>;
    /// The document's URL, serialized; `None` when it has none.
    fn url(&self) -> Option<String> {
        None
    }
    /// Whether the document is in quirks mode.
    fn quirks(&self) -> bool {
        false
    }
    /// Told each time the realm takes the document to write to it.
    fn note_write(&mut self) {}
    /// A copy of `id`, not in the tree: with its descendants when `subtree`.
    fn clone_node(&mut self, id: NodeId, subtree: bool) -> NodeId;
    /// Makes `document` the node document of `id`, which has no parent, and of its
    /// descendants (DOM 4.5, "adopt"). Does nothing for a document, a shadow root or a
    /// template's contents.
    fn adopt(&mut self, id: NodeId, document: NodeId);
    /// Replaces a text node's or a comment's data.
    fn set_character_data(&mut self, id: NodeId, data: DomString);
    /// Marks element `id` as a custom element whose constructor ran, for `:defined`.
    fn set_custom_element_defined(&mut self, id: NodeId);

    /// The value of element `id`'s attribute `name` (DOM 4.9 "getAttribute": the name is
    /// lower-cased for an HTML element). Names compare by code units.
    fn get_attribute(&self, id: NodeId, name: &DomString) -> Option<&DomString>;
    /// Element `id`'s attribute names, in order.
    fn attribute_names(&self, id: NodeId) -> Vec<DomString>;
    fn has_attributes(&self, id: NodeId) -> bool;
    /// "setAttribute"; refused for a name that is not a valid attribute local name.
    fn set_attribute(&mut self, id: NodeId, name: &DomString, value: DomString) -> Result<(), MutationError>;
    /// "removeAttribute".
    fn remove_attribute(&mut self, id: NodeId, name: &DomString);
    /// "toggleAttribute": whether the attribute is there afterwards.
    fn toggle_attribute(&mut self, id: NodeId, name: &DomString, force: Option<bool>) -> Result<bool, MutationError>;
    /// The elements below `root` that match `selectors`, in tree order (DOM 4.2.6); a
    /// `SyntaxError` for a string that is not a selector list. `:hover`, `:focus` and the
    /// user's `:checked` are read from `state`.
    fn query_selector_all(
        &self,
        state: &InteractionState,
        root: NodeId,
        selectors: &str,
    ) -> Result<Vec<NodeId>, MutationError>;
    /// The first of those, without looking for the rest.
    fn query_selector(
        &self,
        state: &InteractionState,
        root: NodeId,
        selectors: &str,
    ) -> Result<Option<NodeId>, MutationError>;
    /// Whether element `id` matches `selectors`, with itself as `:scope` (DOM 4.9).
    fn matches(&self, state: &InteractionState, id: NodeId, selectors: &str) -> Result<bool, MutationError>;
    /// The first of element `id` and its ancestor elements that matches `selectors` (DOM 4.9).
    fn closest(&self, state: &InteractionState, id: NodeId, selectors: &str) -> Result<Option<NodeId>, MutationError>;
    /// The elements `collection` holds under `root`, in tree order.
    fn collection(&self, root: NodeId, collection: &Collection) -> Vec<NodeId>;
    /// The first of `elements` with id, or HTML name, `key`.
    fn named_item(&self, elements: &[NodeId], key: &str) -> Option<NodeId>;
    /// The ids and HTML names of `elements`, each once, in order, with the first element each
    /// names (DOM 4.2.10.2).
    fn supported_names(&self, elements: &[NodeId]) -> Vec<(String, NodeId)>;
    /// The ordered token set of element `id`'s attribute `attribute` (DOM 7.1).
    fn tokens(&self, id: NodeId, attribute: &str) -> Vec<DomString>;
    /// The option of `select` the markup and the scripts selected, as the document keeps its
    /// selectedness (HTML 4.10.7); what the user picked is in the interaction state instead.
    fn selected_option(&self, select: NodeId) -> Option<NodeId>;
    /// The document's change count: while it stays the same, so does every token list.
    fn changes(&self) -> u64;
    /// The counts of the changes `collection` can see: while they stay the same, so does what
    /// it holds under any root.
    fn collection_changes(&self, collection: &Collection) -> (u64, u64);
    /// The count of `id` and `name` attribute writes: with the collection's changes, while it
    /// stays the same, so do its supported names.
    fn name_changes(&self) -> u64;
    /// False when no element in the document, in a tree or not, has `key` as its id or HTML
    /// name: then no collection supports it.
    fn may_name(&self, key: &str) -> bool;
    fn add_tokens(&mut self, id: NodeId, attribute: &str, tokens: &[DomString]) -> Result<(), MutationError>;
    fn remove_tokens(&mut self, id: NodeId, attribute: &str, tokens: &[DomString]) -> Result<(), MutationError>;
    /// Whether the token is there afterwards.
    fn toggle_token(
        &mut self,
        id: NodeId,
        attribute: &str,
        token: &DomString,
        force: Option<bool>,
    ) -> Result<bool, MutationError>;
    /// False, and nothing changed, when `old` is not there.
    fn replace_token(
        &mut self,
        id: NodeId,
        attribute: &str,
        old: &DomString,
        new: &DomString,
    ) -> Result<bool, MutationError>;

    fn is_element(&self, id: NodeId) -> bool {
        self.node_type(id) == NodeType::ElementNode
    }

    /// Whether `id` is an element in the HTML namespace.
    fn is_html_element(&self, id: NodeId) -> bool {
        self.namespace(id) == Some(HTML_NAMESPACE)
    }

    /// A text node's or a comment's data: the `CharacterData` of DOM 4.10.
    fn character_data(&self, id: NodeId) -> Option<&DomString> {
        self.text(id).or_else(|| self.comment(id))
    }

    fn previous_element_sibling(&self, id: NodeId) -> Option<NodeId> {
        std::iter::successors(self.previous_sibling(id), |&s| self.previous_sibling(s)).find(|&s| self.is_element(s))
    }

    fn next_element_sibling(&self, id: NodeId) -> Option<NodeId> {
        std::iter::successors(self.next_sibling(id), |&s| self.next_sibling(s)).find(|&s| self.is_element(s))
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
    fn text_content(&self, id: NodeId) -> Option<DomString> {
        match self.node_type(id) {
            NodeType::TextNode | NodeType::CommentNode => self.character_data(id).cloned(),
            NodeType::ElementNode | NodeType::ShadowRootNode | NodeType::DocumentFragmentNode => {
                let mut texts = Vec::new();
                // a stack, not recursion: a parsed tree can be deeper than the call stack
                let mut stack: Vec<NodeId> = self.children(id).iter().rev().copied().collect();
                while let Some(node) = stack.pop() {
                    texts.extend(self.text(node));
                    stack.extend(self.children(node).iter().rev());
                }
                Some(DomString::concat(texts))
            }
            NodeType::DocumentNode | NodeType::DocTypeNode => None,
        }
    }

    /// The HTML serialization of `id`'s children (HTML 13.3, "fragment serializing
    /// algorithm"), as `innerHTML` gives it: a template's are its contents'.
    fn serialize_children(&self, id: NodeId) -> String {
        let id = self.template_contents(id).unwrap_or(id);
        self.children(id).iter().map(|&child| self.serialize(child)).collect()
    }

    /// The document element: `document`'s element child.
    fn document_element(&self, document: NodeId) -> Option<NodeId> {
        self.first_element_child(document)
    }

    /// The first `head` child of the `html` document element (HTML 3.1.4, "the head
    /// element").
    fn head(&self, document: NodeId) -> Option<NodeId> {
        let html = self
            .document_element(document)
            .filter(|&e| self.is_html_named(e, "html"))?;
        self.children(html)
            .iter()
            .copied()
            .find(|&c| self.is_html_named(c, "head"))
    }

    /// The first `body` or `frameset` child of the `html` document element (HTML 3.1.4,
    /// "the body element").
    fn body(&self, document: NodeId) -> Option<NodeId> {
        let html = self
            .document_element(document)
            .filter(|&e| self.is_html_named(e, "html"))?;
        self.children(html)
            .iter()
            .copied()
            .find(|&c| self.is_html_named(c, "body") || self.is_html_named(c, "frameset"))
    }

    /// `document`'s doctype child.
    fn doctype_node(&self, document: NodeId) -> Option<NodeId> {
        self.children(document)
            .iter()
            .copied()
            .find(|&c| self.node_type(c) == NodeType::DocTypeNode)
    }

    /// Whether `id` is an HTML element with local name `name`.
    fn is_html_named(&self, id: NodeId, name: &str) -> bool {
        self.is_html_element(id) && self.local_name(id) == Some(name)
    }
}

/// After a change that touched a `<style>` element: the sheets of the `<style>` elements
/// follow it (HTML 4.2.6, "update a style block").
fn styles_changed<C: HasDocument<Document = DocumentImpl<C>>>(doc: &mut DocumentImpl<C>, styled: bool) {
    if styled {
        doc.update_style_sheets();
    }
}

/// Makes `node`, which the store created in the page's document, a node of `document`. Skipped
/// for the page's own: adopt counts as a change, and creating a node does not.
fn give_to<C: HasDocument<Document = DocumentImpl<C>>>(
    doc: &mut DocumentImpl<C>,
    node: NodeId,
    document: NodeId,
) -> NodeId {
    if Document::owner_document(doc, node) != document {
        Document::adopt(doc, node, document);
    }
    node
}

impl<C: HasDocument<Document = Self>> DomTree for DocumentImpl<C> {
    fn root(&self) -> NodeId {
        Document::root(self)
    }

    fn owner_document(&self, id: NodeId) -> NodeId {
        Document::owner_document(self, id)
    }

    /// The fragment alone: a declarative shadow root's template is never in a tree a script
    /// can reach.
    fn template_contents(&self, id: NodeId) -> Option<NodeId> {
        Document::template_contents(self, id)
            .filter(|&contents| Document::node_type(self, contents) == NodeType::DocumentFragmentNode)
    }

    fn node_type(&self, id: NodeId) -> NodeType {
        Document::node_type(self, id)
    }

    fn parent(&self, id: NodeId) -> Option<NodeId> {
        Document::parent(self, id)
    }

    fn children(&self, id: NodeId) -> &[NodeId] {
        Document::children(self, id)
    }

    fn local_name(&self, id: NodeId) -> Option<&str> {
        self.tag_name(id)
    }

    fn namespace(&self, id: NodeId) -> Option<&str> {
        Document::namespace(self, id)
    }

    fn text(&self, id: NodeId) -> Option<&DomString> {
        self.text_data(id)
    }

    fn comment(&self, id: NodeId) -> Option<&DomString> {
        self.comment_data(id)
    }

    fn doctype(&self, id: NodeId) -> Option<(&str, &str, &str)> {
        Some((
            self.doctype_name(id)?,
            self.doctype_public_id(id).unwrap_or_default(),
            self.doctype_system_id(id).unwrap_or_default(),
        ))
    }

    fn element_by_id(&self, document: NodeId, id: &DomString) -> Option<NodeId> {
        self.node_by_dom_id_in(document, id)
    }

    fn next_sibling(&self, id: NodeId) -> Option<NodeId> {
        Document::next_sibling(self, id)
    }

    fn previous_sibling(&self, id: NodeId) -> Option<NodeId> {
        self.get_previous_sibling(id)
    }

    fn is_connected(&self, id: NodeId) -> bool {
        let mut root = self.tree_root(id);
        // a shadow root is not its host's child: go on from the host
        while let Some(host) = Document::shadow_host(self, root) {
            root = self.tree_root(host);
        }
        // `node_type` answers DocumentNode for an id the store no longer holds
        Document::contains(self, root) && Document::node_type(self, root) == NodeType::DocumentNode
    }

    fn has_node(&self, id: NodeId) -> bool {
        Document::contains(self, id)
    }

    fn next_node_id(&self) -> NodeId {
        Document::peek_next_id(self)
    }

    fn shadow_host(&self, id: NodeId) -> Option<NodeId> {
        Document::shadow_host(self, id)
    }

    fn shadow_root(&self, id: NodeId) -> Option<NodeId> {
        Document::shadow_root(self, id)
    }

    fn fragment_host(&self, id: NodeId) -> Option<NodeId> {
        Document::fragment_host(self, id)
    }

    fn shadow_root_init(&self, id: NodeId) -> Option<ShadowRootInit> {
        Document::shadow_root_init(self, id)
    }

    fn is_declarative_shadow_root(&self, id: NodeId) -> bool {
        Document::is_declarative_shadow_root(self, id)
    }

    fn set_declarative_shadow_root(&mut self, id: NodeId, declarative: bool) {
        Document::set_declarative_shadow_root(self, id, declarative);
    }

    fn attach_shadow_root(&mut self, host: NodeId, init: ShadowRootInit) -> Option<NodeId> {
        Document::attach_shadow_root(self, host, init, Location::default())
    }

    fn free_tree(&mut self, root: NodeId) -> bool {
        DocumentImpl::free_tree(self, root)
    }

    fn claim_scripting(&mut self, token: &Arc<()>) -> bool {
        DocumentImpl::claim_scripting(self, token)
    }

    fn pins_released(&self) -> u64 {
        DocumentImpl::pins_released(self)
    }

    fn pre_insert(&mut self, node: NodeId, parent: NodeId, child: Option<NodeId>) -> Result<NodeId, MutationError> {
        let styled = self.holds_style(node) || self.is_style(parent);
        let inserted = mutation::pre_insert::<C>(self, node, parent, child);
        styles_changed(self, styled);
        inserted
    }

    fn replace_child(&mut self, child: NodeId, node: NodeId, parent: NodeId) -> Result<NodeId, MutationError> {
        let styled = self.holds_style(child) || self.holds_style(node) || self.is_style(parent);
        let replaced = mutation::replace::<C>(self, child, node, parent);
        styles_changed(self, styled);
        replaced
    }

    fn pre_remove(&mut self, child: NodeId, parent: NodeId) -> Result<NodeId, MutationError> {
        let styled = self.holds_style(child) || self.is_style(parent);
        let removed = mutation::pre_remove::<C>(self, child, parent);
        styles_changed(self, styled);
        removed
    }

    fn replace_all_with_text(&mut self, parent: NodeId, data: DomString) {
        let styled = self.is_style(parent) || self.holds_style(parent);
        mutation::replace_all_with_text::<C>(self, parent, data);
        styles_changed(self, styled);
    }

    fn replace_all(&mut self, parent: NodeId, nodes: &[NodeId]) {
        let styled =
            self.is_style(parent) || self.holds_style(parent) || nodes.iter().any(|&node| self.holds_style(node));
        mutation::replace_all::<C>(self, parent, nodes);
        styles_changed(self, styled);
    }

    fn replace_children(&mut self, parent: NodeId, node: NodeId) -> Result<(), MutationError> {
        let styled = self.is_style(parent) || self.holds_style(parent) || self.holds_style(node);
        let replaced = mutation::replace_children::<C>(self, parent, node);
        styles_changed(self, styled);
        replaced
    }

    fn parse_fragment(&mut self, context: Option<NodeId>, markup: &str) -> Vec<NodeId> {
        markup::parse_fragment::<C>(self, context, markup)
    }

    fn serialize(&self, id: NodeId) -> String {
        Document::write_from_node(self, id)
    }

    fn create_html_element(&mut self, document: NodeId, local_name: &str) -> Result<NodeId, MutationError> {
        let element = mutation::create_html_element::<C>(self, local_name)?;
        Ok(give_to(self, element, document))
    }

    fn create_text(&mut self, document: NodeId, data: DomString) -> NodeId {
        let text = Document::create_text(self, data, Location::default());
        give_to(self, text, document)
    }

    fn create_comment(&mut self, document: NodeId, data: DomString) -> NodeId {
        let comment = Document::create_comment(self, data, Location::default());
        give_to(self, comment, document)
    }

    fn create_document_fragment(&mut self, document: NodeId) -> NodeId {
        let fragment = Document::create_document_fragment(self, Location::default());
        give_to(self, fragment, document)
    }

    fn create_element_ns(
        &mut self,
        document: NodeId,
        namespace: Option<&str>,
        qualified_name: &str,
    ) -> Result<NodeId, MutationError> {
        let element = mutation::create_element_ns::<C>(self, namespace, qualified_name)?;
        Ok(give_to(self, element, document))
    }

    fn resolve_url(&self, url: &str) -> Option<String> {
        Document::url(self)?.join(url).ok().map(String::from)
    }

    fn url(&self) -> Option<String> {
        Document::url(self).map(String::from)
    }

    fn quirks(&self) -> bool {
        Document::quirks_mode(self) == QuirksMode::Quirks
    }

    fn note_write(&mut self) {
        DocumentImpl::note_write(self);
    }

    fn clone_node(&mut self, id: NodeId, subtree: bool) -> NodeId {
        if subtree {
            Document::clone_node(self, id)
        } else {
            self.duplicate_node(id)
        }
    }

    fn adopt(&mut self, id: NodeId, document: NodeId) {
        Document::adopt(self, id, document);
    }

    fn set_character_data(&mut self, id: NodeId, data: DomString) {
        match Document::node_type(self, id) {
            NodeType::TextNode => self.set_text_value(id, data),
            NodeType::CommentNode => self.set_comment_value(id, data),
            _ => {}
        }
        let styled = Document::parent(self, id).is_some_and(|parent| self.is_style(parent));
        styles_changed(self, styled);
    }

    fn set_custom_element_defined(&mut self, id: NodeId) {
        Document::set_custom_element_defined(self, id);
    }

    fn get_attribute(&self, id: NodeId, name: &DomString) -> Option<&DomString> {
        attributes::get_attribute::<C>(self, id, name)
    }

    fn attribute_names(&self, id: NodeId) -> Vec<DomString> {
        attributes::attribute_names::<C>(self, id)
    }

    fn has_attributes(&self, id: NodeId) -> bool {
        Document::attributes(self, id).is_some_and(|attributes| !attributes.is_empty())
    }

    fn set_attribute(&mut self, id: NodeId, name: &DomString, value: DomString) -> Result<(), MutationError> {
        let set = attributes::set_attribute::<C>(self, id, name, value);
        styles_changed(self, self.is_style(id));
        set
    }

    fn remove_attribute(&mut self, id: NodeId, name: &DomString) {
        attributes::remove_attribute::<C>(self, id, name);
        styles_changed(self, self.is_style(id));
    }

    fn toggle_attribute(&mut self, id: NodeId, name: &DomString, force: Option<bool>) -> Result<bool, MutationError> {
        let toggled = attributes::toggle_attribute::<C>(self, id, name, force);
        styles_changed(self, self.is_style(id));
        toggled
    }

    fn tokens(&self, id: NodeId, attribute: &str) -> Vec<DomString> {
        token_list::tokens::<C>(self, id, attribute)
    }

    fn selected_option(&self, select: NodeId) -> Option<NodeId> {
        self.first_selected_option(select)
    }

    fn changes(&self) -> u64 {
        DocumentImpl::changes(self)
    }

    fn collection_changes(&self, collection: &Collection) -> (u64, u64) {
        let attributes = if collection.reads_attributes() {
            // every attribute change, `href` and `name` among them
            DocumentImpl::changes(self)
        } else if collection.reads_classes() {
            self.class_changes()
        } else {
            0
        };
        (self.tree_changes(), attributes)
    }

    fn name_changes(&self) -> u64 {
        DocumentImpl::name_changes(self)
    }

    fn may_name(&self, key: &str) -> bool {
        DocumentImpl::may_name(self, key)
    }

    fn add_tokens(&mut self, id: NodeId, attribute: &str, tokens: &[DomString]) -> Result<(), MutationError> {
        token_list::add::<C>(self, id, attribute, tokens)
    }

    fn remove_tokens(&mut self, id: NodeId, attribute: &str, tokens: &[DomString]) -> Result<(), MutationError> {
        token_list::remove::<C>(self, id, attribute, tokens)
    }

    fn toggle_token(
        &mut self,
        id: NodeId,
        attribute: &str,
        token: &DomString,
        force: Option<bool>,
    ) -> Result<bool, MutationError> {
        token_list::toggle::<C>(self, id, attribute, token, force)
    }

    fn replace_token(
        &mut self,
        id: NodeId,
        attribute: &str,
        old: &DomString,
        new: &DomString,
    ) -> Result<bool, MutationError> {
        token_list::replace::<C>(self, id, attribute, old, new)
    }

    fn query_selector_all(
        &self,
        state: &InteractionState,
        root: NodeId,
        selectors: &str,
    ) -> Result<Vec<NodeId>, MutationError> {
        query::query_selector_all::<C>(self, state, root, selectors)
    }

    fn query_selector(
        &self,
        state: &InteractionState,
        root: NodeId,
        selectors: &str,
    ) -> Result<Option<NodeId>, MutationError> {
        query::query_selector::<C>(self, state, root, selectors)
    }

    fn matches(&self, state: &InteractionState, id: NodeId, selectors: &str) -> Result<bool, MutationError> {
        query::matches::<C>(self, state, id, selectors)
    }

    fn closest(&self, state: &InteractionState, id: NodeId, selectors: &str) -> Result<Option<NodeId>, MutationError> {
        query::closest::<C>(self, state, id, selectors)
    }

    fn collection(&self, root: NodeId, collection: &Collection) -> Vec<NodeId> {
        collection.elements::<C>(self, root).collect()
    }

    fn named_item(&self, elements: &[NodeId], key: &str) -> Option<NodeId> {
        query::named_item::<C>(self, elements, key)
    }

    fn supported_names(&self, elements: &[NodeId]) -> Vec<(String, NodeId)> {
        query::supported_names::<C>(self, elements)
    }
}
