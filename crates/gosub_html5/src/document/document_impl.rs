use core::fmt::Debug;
use gosub_interface::css3::CssSystem;
use gosub_interface::document::{AttachError, Document, DocumentType, PendingStylesheet};
use gosub_shared::attributes::{AttributeName, Attributes};
use indexmap::map::Entry;
use indexmap::IndexMap;
use std::collections::HashMap;
use std::fmt;
use std::fmt::{Display, Formatter};
use std::sync::{Arc, Weak};
use url::Url;

use crate::document::node_id_hash::{NodeIdMap, NodeIdSet};
use crate::document::presentation_hints;
use crate::document::selectedness::{self, Selectedness};
use crate::document::style_elements::StyleSource;
use crate::node::arena::NodeArena;
use crate::node::data::comment::CommentData;
use crate::node::data::doctype::DocTypeData;
use crate::node::data::element::ElementData;
use crate::node::node_impl::{NodeDataTypeInternal, NodeImpl};
use crate::node::HTML_NAMESPACE;
use gosub_interface::config::HasDocument;
use gosub_interface::node::{
    is_valid_custom_element_name, is_valid_shadow_host_name, NodeType, QuirksMode, ShadowRootInit,
};
use gosub_shared::byte_stream::Location;
use gosub_shared::dom_string::DomString;
use gosub_shared::node::NodeId;
use gosub_shared::types::ParseError;

/// Up to this many elements sharing an id, the first is found by comparing their positions.
const PAIRWISE_HOLDER_LIMIT: usize = 8;

/// Defines a document
#[derive(Debug)]
pub struct DocumentImpl<C: HasDocument> {
    pub url: Option<Url>,
    pub(crate) arena: NodeArena,
    /// Elements by `id`, per tree: keyed by the tree's root, the document or a shadow root.
    /// Every holder of a duplicate id is included; lookups find the first by walking the tree.
    /// An `IndexMap` keeps each id's hash, so growing the map does not hash every id again.
    /// Keyed on the id's code units, so an id with a lone surrogate is found by itself only.
    named_id_elements: NodeIdMap<IndexMap<Arc<DomString>, NodeIdSet>>,
    /// Reverse index of `named_id_elements`: the tree and id each node is registered under.
    /// Kept in sync so unregistering a node does not require scanning the whole map. Shares
    /// the id with the key in `named_id_elements`.
    named_ids_by_node: NodeIdMap<(NodeId, Arc<DomString>)>,
    /// Which `<option>`s are selected, kept up to date by every tree and attribute change.
    selectedness: Selectedness,
    pub doctype: DocumentType,
    pub quirks_mode: QuirksMode,
    /// The parser's scripting flag determines whether `noscript` text is serialized literally.
    scripting_enabled: bool,
    pub stylesheets: Vec<<C::CssSystem as CssSystem>::Stylesheet>,
    /// The `<style>` element each of `stylesheets` is of, index for index, with what it was
    /// made from; `None` (or past the end) for another sheet. See [`super::style_elements`].
    pub(crate) style_sources: Vec<Option<StyleSource>>,
    /// Links whose bytes have not arrived. Filled in after the parse; see
    /// [`Document::add_pending_stylesheet`].
    pending_stylesheets: Vec<PendingStylesheet>,
    /// The errors the HTML parser reported building this document, for whoever wants to show
    /// them; see [`DocumentImpl::set_parse_errors`].
    parse_errors: Vec<ParseError>,
    /// Bumped by every change to the tree, an attribute or the quirks mode, so a reader that
    /// keeps a result (a token list) can tell whether it still holds. See
    /// [`DocumentImpl::changes`].
    changes: u64,
    /// The part of `changes` that moves nodes; see [`DocumentImpl::tree_changes`].
    tree_changes: u64,
    /// Bumped by every change to text or comment data, which `changes` leaves out; see
    /// [`DocumentImpl::data_changes`].
    data_changes: u64,
    /// Bumped each time a script takes the document to write to it; see
    /// [`DocumentImpl::writes`].
    writes: u64,
    /// The part that can change which elements have a class; see
    /// [`DocumentImpl::class_changes`].
    class_changes: u64,
    /// Nodes the host holds by id, with a count each: see [`DocumentImpl::pin`].
    pins: NodeIdMap<u32>,
    /// How many pins were let go of for good: see [`DocumentImpl::pins_released`].
    pins_released: u64,
    /// What the realm that runs scripts on this document holds, while it lives: see
    /// [`DocumentImpl::claim_scripting`].
    scripting: Option<Weak<()>>,
    /// The node document of each node that does not belong to the main document. Nearly every
    /// node does, so a map keeps the arena slots the size they are.
    owners: NodeIdMap<NodeId>,
    /// Each document's inert template contents owner document; an inert document maps to
    /// itself.
    inert_documents: NodeIdMap<NodeId>,
    /// Whether a document node besides the main one was ever made (an inert document, a copy
    /// of a document). Until then every node is the main document's.
    several_documents: bool,
    /// The part that writes an `id` or `name` attribute; see [`DocumentImpl::name_changes`].
    name_changes: u64,
    /// How many elements have each non-empty `id`, and each non-empty `name` of an HTML
    /// element: every element the document made, in a tree or not. See
    /// [`DocumentImpl::may_name`].
    element_names: HashMap<String, usize>,
    /// Set by `node_by_id_mut`, whose caller may change attributes behind `element_names`.
    element_names_unknown: bool,
}

/// A copy with the same node ids, for an owner that shares the document and lends a copy to
/// be changed. The copy keeps the realm's claim and the pins.
impl<C: HasDocument> Clone for DocumentImpl<C> {
    fn clone(&self) -> Self {
        Self {
            url: self.url.clone(),
            arena: self.arena.clone(),
            named_id_elements: self.named_id_elements.clone(),
            named_ids_by_node: self.named_ids_by_node.clone(),
            selectedness: self.selectedness.clone(),
            doctype: self.doctype,
            quirks_mode: self.quirks_mode,
            scripting_enabled: self.scripting_enabled,
            stylesheets: self.stylesheets.clone(),
            style_sources: self.style_sources.clone(),
            pending_stylesheets: self.pending_stylesheets.clone(),
            parse_errors: self.parse_errors.clone(),
            changes: self.changes,
            tree_changes: self.tree_changes,
            data_changes: self.data_changes,
            writes: self.writes,
            class_changes: self.class_changes,
            pins: self.pins.clone(),
            pins_released: self.pins_released,
            scripting: self.scripting.clone(),
            owners: self.owners.clone(),
            inert_documents: self.inert_documents.clone(),
            several_documents: self.several_documents,
            name_changes: self.name_changes,
            element_names: self.element_names.clone(),
            element_names_unknown: self.element_names_unknown,
        }
    }
}

impl<C: HasDocument> PartialEq for DocumentImpl<C> {
    /// Compare document content and serialization metadata, including the scripting state.
    /// The id index, the node documents and the inert documents are left out: they are
    /// bookkeeping kept alongside the arena, not content a parse or a write produces.
    fn eq(&self, other: &Self) -> bool {
        self.url == other.url
            && self.arena == other.arena
            && self.doctype == other.doctype
            && self.quirks_mode == other.quirks_mode
            && self.scripting_enabled == other.scripting_enabled
            && self.stylesheets == other.stylesheets
    }
}

// new Document<C> trait impl

impl<C: HasDocument<Document = Self>> Document<C> for DocumentImpl<C> {
    /// Create an empty document with its root registered and scripting enabled by default.
    fn new(document_type: DocumentType, url: Option<Url>) -> Self {
        let mut doc = Self {
            url,
            arena: NodeArena::new(),
            named_id_elements: NodeIdMap::default(),
            named_ids_by_node: NodeIdMap::default(),
            selectedness: Selectedness::default(),
            doctype: document_type,
            quirks_mode: QuirksMode::NoQuirks,
            scripting_enabled: true,
            stylesheets: Vec::new(),
            style_sources: Vec::new(),
            pending_stylesheets: Vec::new(),
            parse_errors: Vec::new(),
            changes: 0,
            tree_changes: 0,
            data_changes: 0,
            writes: 0,
            class_changes: 0,
            pins: NodeIdMap::default(),
            pins_released: 0,
            scripting: None,
            owners: NodeIdMap::default(),
            inert_documents: NodeIdMap::default(),
            several_documents: false,
            name_changes: 0,
            element_names: HashMap::new(),
            element_names_unknown: false,
        };
        let root = NodeImpl::new_document(Location::default());
        doc.arena.register_node(root);
        doc
    }

    // node creation

    fn create_element(
        &mut self,
        name: &str,
        namespace: Option<&str>,
        attributes: Attributes,
        location: Location,
    ) -> NodeId {
        let node = NodeImpl::new(
            location,
            NodeDataTypeInternal::Element(Box::new(ElementData::new(name, namespace, attributes))),
        );
        let id = self.register_node(node);
        if name == "template" && namespace.unwrap_or(HTML_NAMESPACE) == HTML_NAMESPACE {
            let document = self.owner_document(id);
            self.make_template_contents(id, document);
        }
        id
    }

    fn create_document_fragment(&mut self, location: Location) -> NodeId {
        self.register_node(NodeImpl::new_document_fragment(location))
    }

    fn create_text(&mut self, value: impl Into<DomString>, location: Location) -> NodeId {
        self.register_node(NodeImpl::new_text(location, value))
    }

    fn create_comment(&mut self, value: impl Into<DomString>, location: Location) -> NodeId {
        self.register_node(NodeImpl::new_comment(location, value))
    }

    fn create_doctype(
        &mut self,
        name: &str,
        public_id: Option<&str>,
        system_id: Option<&str>,
        location: Location,
    ) -> NodeId {
        self.register_node(NodeImpl::new_doctype(
            location,
            name,
            public_id.unwrap_or(""),
            system_id.unwrap_or(""),
        ))
    }

    fn clone_node(&mut self, id: NodeId) -> NodeId {
        if self.refuses_copy(id) {
            return id;
        }
        let owner = self.owner_document(id);
        let Some(root) = self.copy_node(id, owner) else {
            return id;
        };
        // The copy of a document owns the copies below it (DOM 4.4, "clone").
        let copied_document = self.is_document(root).then_some(root);
        // A stack rather than recursion: the parser builds trees deep enough to blow the call
        // stack, and a clone has to cope with whatever it built. Each entry carries the document
        // the copies below it belong to.
        let mut stack = vec![(id, root, copied_document.unwrap_or(owner))];
        // Each copied contents fragment is a tree of its own, for the options refresh below.
        let mut copied_contents = Vec::new();
        while let Some((original, copy, document)) = stack.pop() {
            for child in self.children(original).to_vec() {
                let Some(child_copy) = self.copy_node(child, document) else {
                    continue;
                };
                // Linked by hand, not with `attach_node`: the copy is a fresh leaf in a detached
                // tree, so there is no cycle to check and no registry for its id. Asking for one
                // walks every copied ancestor per node, which is quadratic down a deep chain.
                if let Some(parent) = self.arena.node_ref_mut(copy) {
                    parent.push(child_copy);
                    let last = parent.children.len() - 1;
                    self.link_siblings_at(copy, last);
                }
                if let Some(node) = self.arena.node_ref_mut(child_copy) {
                    node.parent = Some(copy);
                }
                stack.push((child, child_copy, document));
            }
            // A template's cloning steps (HTML 4.12.3): its contents' children are copied into
            // the copy's contents, which belong to the copy's inert document.
            if let (Some(contents), Some(copy_contents)) =
                (self.fragment_contents(original), self.fragment_contents(copy))
            {
                let inert = self.owner_document(copy_contents);
                stack.push((contents, copy_contents, inert));
                copied_contents.push(copy_contents);
            }
        }
        // Linked by hand above, so the options of a copied select join it here, and the ids
        // of a copied document's tree its registry.
        self.refresh_options(root);
        for contents in copied_contents {
            self.refresh_options(contents);
        }
        if let Some(document) = copied_document {
            self.refresh_named_ids(document, Some(document));
        }
        self.tree_changed();
        root
    }

    fn duplicate_node(&mut self, id: NodeId) -> NodeId {
        if self.refuses_copy(id) {
            return id;
        }
        let owner = self.owner_document(id);
        self.copy_node(id, owner).unwrap_or(id)
    }

    // documents

    fn owner_document(&self, id: NodeId) -> NodeId {
        if self.is_document(id) {
            return id;
        }
        self.owners.get(&id).copied().unwrap_or_else(NodeId::root)
    }

    fn template_contents_owner(&mut self, document: NodeId) -> NodeId {
        let document = self.owner_document(document);
        if let Some(&inert) = self.inert_documents.get(&document) {
            return inert;
        }
        let inert = self.register_node(NodeImpl::new_document(Location::default()));
        self.inert_documents.insert(document, inert);
        self.inert_documents.insert(inert, inert);
        inert
    }

    fn adopt(&mut self, node: NodeId, document: NodeId) {
        // Template contents go with their template: adopt does nothing for a DocumentFragment
        // with a non-null host (DOM 4.5).
        if self.fragment_host(node).is_some() && self.shadow_host(node).is_none() {
            return;
        }
        // A document and a shadow root are never adopted: a document owns itself, and a shadow
        // root goes wherever its host goes.
        let movable = self
            .arena
            .node_ref(node)
            .is_some_and(|n| !matches!(n.type_of(), NodeType::DocumentNode | NodeType::ShadowRootNode));
        if !movable || !self.is_document(document) {
            log::warn!("adopt: refusing to adopt {node} into {document}");
            return;
        }
        self.detach_node(node);
        self.set_owner_below(node, document);
    }

    // tree navigation

    fn root(&self) -> NodeId {
        NodeId::root()
    }

    fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.arena.node_ref(id)?.parent
    }

    fn children(&self, id: NodeId) -> &[NodeId] {
        self.arena.node_ref(id).map_or(&[], |n| n.children.as_slice())
    }

    fn next_sibling(&self, id: NodeId) -> Option<NodeId> {
        self.get_next_sibling(id)
    }

    fn contains(&self, id: NodeId) -> bool {
        self.arena.node_ref(id).is_some()
    }

    fn attach(&mut self, node: NodeId, parent: NodeId, position: Option<usize>) -> Result<(), AttachError> {
        self.attach_node(node, parent, position)
    }

    fn detach(&mut self, node: NodeId) {
        self.detach_node(node);
    }

    fn remove(&mut self, node: NodeId) {
        self.delete_node_by_id(node);
    }

    fn relocate_node(&mut self, node: NodeId, parent: NodeId) {
        self.relocate_node(node, parent);
    }

    // node type

    fn node_type(&self, id: NodeId) -> NodeType {
        self.arena.node_ref(id).map_or(NodeType::DocumentNode, |n| n.type_of())
    }

    // element data

    fn tag_name(&self, id: NodeId) -> Option<&str> {
        match self.arena.node_ref(id)?.data {
            NodeDataTypeInternal::Element(ref e) => Some(e.name.as_str()),
            _ => None,
        }
    }

    fn namespace(&self, id: NodeId) -> Option<&str> {
        match self.arena.node_ref(id)?.data {
            NodeDataTypeInternal::Element(ref e) => e.namespace.as_deref(),
            _ => None,
        }
    }

    fn attribute(&self, id: NodeId, name: &str) -> Option<&str> {
        match self.arena.node_ref(id)?.data {
            NodeDataTypeInternal::Element(ref e) => e.attribute(name),
            _ => None,
        }
    }

    fn attributes(&self, id: NodeId) -> Option<&Attributes> {
        match self.arena.node_ref(id)?.data {
            NodeDataTypeInternal::Element(ref e) => Some(e.attributes()),
            _ => None,
        }
    }

    fn set_attribute<N: AttributeName + ?Sized>(&mut self, id: NodeId, name: &N, value: impl Into<DomString>) {
        self.count_attribute_change(name);
        let had = self.attributes(id).is_some_and(|a| a.contains_key(name));
        let names = matches!(name.as_text(), Some("id" | "name"));
        if names {
            self.count_element_names(id, false);
        }
        if let Some(node) = self.arena.node_ref_mut(id) {
            if let NodeDataTypeInternal::Element(ref mut e) = node.data {
                e.add_attribute(name.to_dom_string(), value);
            }
        }
        if names {
            self.count_element_names(id, true);
        }
        self.attribute_changed(id, name, had, true);
    }

    fn remove_attribute<N: AttributeName + ?Sized>(&mut self, id: NodeId, name: &N) {
        self.count_attribute_change(name);
        let had = self.attributes(id).is_some_and(|a| a.contains_key(name));
        let names = matches!(name.as_text(), Some("id" | "name"));
        if names {
            self.count_element_names(id, false);
        }
        if let Some(node) = self.arena.node_ref_mut(id) {
            if let NodeDataTypeInternal::Element(ref mut e) = node.data {
                e.remove_attribute(name);
            }
        }
        if names {
            self.count_element_names(id, true);
        }
        self.attribute_changed(id, name, had, false);
    }

    fn is_option_selected(&self, id: NodeId) -> bool {
        self.selectedness.is_selected(id)
    }

    fn option_select(&self, option: NodeId) -> Option<NodeId> {
        self.selectedness.select_of(option)
    }

    fn first_selected_option(&self, select: NodeId) -> Option<NodeId> {
        let selected = self.selectedness.selected_in(select);
        if selected.len() <= 1 {
            return selected.first().copied();
        }
        selectedness::list_of_options::<C>(self, select)
            .into_iter()
            .find(|&option| self.selectedness.is_selected(option))
    }

    fn add_class(&mut self, id: NodeId, class: &str) {
        self.class_changed();
        let Some(node) = self.arena.node_ref_mut(id) else {
            return;
        };
        if let NodeDataTypeInternal::Element(ref mut e) = node.data {
            e.add_class(class);
        }
    }

    fn has_class(&self, id: NodeId, name: &str) -> bool {
        let Some(node) = self.arena.node_ref(id) else {
            return false;
        };
        match &node.data {
            NodeDataTypeInternal::Element(e) => e.classlist().contains(name),
            _ => false,
        }
    }

    fn is_defined(&self, id: NodeId) -> bool {
        let Some(node) = self.arena.node_ref(id) else {
            return false;
        };
        match &node.data {
            NodeDataTypeInternal::Element(e) => {
                e.custom || e.namespace.as_deref() != Some(HTML_NAMESPACE) || !is_valid_custom_element_name(&e.name)
            }
            _ => false,
        }
    }

    fn set_custom_element_defined(&mut self, id: NodeId) {
        let Some(node) = self.arena.node_ref_mut(id) else {
            return;
        };
        if let NodeDataTypeInternal::Element(ref mut e) = node.data {
            if !e.custom {
                e.custom = true;
                // restyles: `:defined` matches it now
                self.changed();
            }
        }
    }

    fn presentational_hints(&self, id: NodeId) -> Option<String> {
        let tag = self.tag_name(id)?;
        // Only the cells need the tree walked, and only up to the table they sit in - so the
        // walk is skipped for every other element, which is nearly all of them.
        let cell = tag.eq_ignore_ascii_case("td") || tag.eq_ignore_ascii_case("th");
        let table = cell.then(|| self.enclosing_table(id)).flatten();
        let svg = self.namespace(id) == Some(crate::node::SVG_NAMESPACE);
        presentation_hints::hints_for(
            tag,
            svg,
            |name| self.attribute(id, name),
            |name| table.and_then(|table| self.attribute(table, name)),
            table.is_some(),
        )
    }

    fn template_contents(&self, id: NodeId) -> Option<NodeId> {
        match self.arena.node_ref(id)?.data {
            NodeDataTypeInternal::Element(ref e) => e.template_contents,
            _ => None,
        }
    }

    fn set_template_contents(&mut self, id: NodeId, fragment: NodeId) {
        // A fragment that holds the template would make the template its own contents' ancestor,
        // and one that is another template's contents would be shared.
        let fragment_kind = self.node_type(fragment) == NodeType::DocumentFragmentNode;
        if fragment_kind
            && (self.would_cycle(fragment, id) || self.fragment_host(fragment).is_some_and(|host| host != id))
        {
            log::warn!("set_template_contents: refusing {fragment} as the contents of {id}");
            return;
        }
        self.tree_changed();
        let previous = self.fragment_contents(id).filter(|&previous| previous != fragment);
        let Some(node) = self.arena.node_ref_mut(id) else {
            return;
        };
        let NodeDataTypeInternal::Element(ref mut e) = node.data else {
            return;
        };
        e.set_template_contents(fragment);
        // A fragment knows the template it is the contents of; the old one is no longer that.
        // Its nodes belong to the template's inert document, as contents made here do.
        self.set_fragment_host(fragment, Some(id));
        if fragment_kind {
            let document = self.owner_document(id);
            let inert = self.template_contents_owner(document);
            if self.owner_document(fragment) != inert {
                self.set_owner_below(fragment, inert);
            }
        }
        if let Some(previous) = previous {
            self.set_fragment_host(previous, None);
        }
        // The contents the template was made with, which nothing else can reach now: a
        // declarative shadow root takes their place before anything goes in.
        if let Some(previous) = previous.filter(|&previous| self.children(previous).is_empty()) {
            self.delete_node_by_id(previous);
        }
    }

    // shadow trees

    fn attach_shadow_root(&mut self, host: NodeId, init: ShadowRootInit, location: Location) -> Option<NodeId> {
        self.tree_changed();
        // The eligibility half of the spec's "attach a shadow root"; failing it is the
        // NotSupportedError the caller is expected to recover from.
        let host_node = self.arena.node_ref(host)?;
        let NodeDataTypeInternal::Element(ref e) = host_node.data else {
            return None;
        };
        if e.shadow_root.is_some() || !e.is_namespace(HTML_NAMESPACE) || !is_valid_shadow_host_name(e.name()) {
            return None;
        }

        let root = self.register_node(NodeImpl::new_shadow_root(location, host, init));
        // The shadow root's node document is the host's (DOM 4.9, "attach a shadow root").
        if let Some(&document) = self.owners.get(&host) {
            self.owners.insert(root, document);
        }
        if let Some(node) = self.arena.node_ref_mut(host) {
            if let NodeDataTypeInternal::Element(ref mut e) = node.data {
                e.set_shadow_root(root);
            }
        }
        Some(root)
    }

    fn shadow_root(&self, id: NodeId) -> Option<NodeId> {
        match self.arena.node_ref(id)?.data {
            NodeDataTypeInternal::Element(ref e) => e.shadow_root,
            _ => None,
        }
    }

    fn shadow_host(&self, id: NodeId) -> Option<NodeId> {
        Some(self.arena.node_ref(id)?.get_shadow_root_data()?.host)
    }

    fn fragment_host(&self, id: NodeId) -> Option<NodeId> {
        match self.arena.node_ref(id)?.data {
            NodeDataTypeInternal::ShadowRoot(ref data) => Some(data.host),
            NodeDataTypeInternal::DocumentFragment { host } => host,
            _ => None,
        }
    }

    fn shadow_root_init(&self, id: NodeId) -> Option<ShadowRootInit> {
        Some(self.arena.node_ref(id)?.get_shadow_root_data()?.init)
    }

    fn is_declarative_shadow_root(&self, id: NodeId) -> bool {
        self.arena
            .node_ref(id)
            .and_then(NodeImpl::get_shadow_root_data)
            .is_some_and(|data| data.declarative)
    }

    fn set_declarative_shadow_root(&mut self, id: NodeId, declarative: bool) {
        if let Some(data) = self.arena.node_ref_mut(id).and_then(NodeImpl::get_shadow_root_data_mut) {
            data.declarative = declarative;
        }
    }

    // text / comment / doctype

    fn text_value(&self, id: NodeId) -> Option<&str> {
        match self.arena.node_ref(id)?.data {
            NodeDataTypeInternal::Text(ref t) => Some(t.value()),
            _ => None,
        }
    }

    fn text_data(&self, id: NodeId) -> Option<&DomString> {
        match self.arena.node_ref(id)?.data {
            NodeDataTypeInternal::Text(ref t) => Some(&t.value),
            _ => None,
        }
    }

    fn set_text_value(&mut self, id: NodeId, value: impl Into<DomString>) {
        let Some(node) = self.arena.node_ref_mut(id) else {
            return;
        };
        if let NodeDataTypeInternal::Text(ref mut t) = node.data {
            t.value = value.into();
            self.data_changes = self.data_changes.wrapping_add(1);
        }
    }

    fn append_text_value(&mut self, id: NodeId, value: &str) -> bool {
        let Some(node) = self.arena.node_ref_mut(id) else {
            return false;
        };
        if let NodeDataTypeInternal::Text(ref mut t) = node.data {
            // In-place append: the backing String grows geometrically, so merging N adjacent
            // text runs into this node stays amortized O(total length) instead of O(N^2).
            t.value.push_str(value);
            self.data_changes = self.data_changes.wrapping_add(1);
            true
        } else {
            false
        }
    }

    fn comment_value(&self, id: NodeId) -> Option<&str> {
        match self.arena.node_ref(id)?.data {
            NodeDataTypeInternal::Comment(ref c) => Some(c.value()),
            _ => None,
        }
    }

    fn comment_data(&self, id: NodeId) -> Option<&DomString> {
        match self.arena.node_ref(id)?.data {
            NodeDataTypeInternal::Comment(ref c) => Some(&c.value),
            _ => None,
        }
    }

    fn set_comment_value(&mut self, id: NodeId, value: impl Into<DomString>) {
        let Some(node) = self.arena.node_ref_mut(id) else {
            return;
        };
        if let NodeDataTypeInternal::Comment(ref mut c) = node.data {
            c.value = value.into();
            self.data_changes = self.data_changes.wrapping_add(1);
        }
    }

    fn doctype_name(&self, id: NodeId) -> Option<&str> {
        match self.arena.node_ref(id)?.data {
            NodeDataTypeInternal::DocType(ref d) => Some(d.name.as_str()),
            _ => None,
        }
    }

    fn doctype_public_id(&self, id: NodeId) -> Option<&str> {
        match self.arena.node_ref(id)?.data {
            NodeDataTypeInternal::DocType(ref d) => Some(d.pub_identifier.as_str()),
            _ => None,
        }
    }

    fn doctype_system_id(&self, id: NodeId) -> Option<&str> {
        match self.arena.node_ref(id)?.data {
            NodeDataTypeInternal::DocType(ref d) => Some(d.sys_identifier.as_str()),
            _ => None,
        }
    }

    // document metadata

    fn url(&self) -> Option<Url> {
        self.url.clone()
    }

    fn quirks_mode(&self) -> QuirksMode {
        self.quirks_mode
    }

    fn set_quirks_mode(&mut self, mode: QuirksMode) {
        self.class_changed();
        self.quirks_mode = mode;
    }

    /// Report the parser's retained scripting setting used for `noscript` serialization.
    fn scripting_enabled(&self) -> bool {
        self.scripting_enabled
    }

    /// Store the scripting setting so later serialization of `noscript` uses the same mode.
    fn set_scripting_enabled(&mut self, enabled: bool) {
        self.scripting_enabled = enabled;
    }

    fn doctype(&self) -> DocumentType {
        self.doctype
    }

    fn set_doctype(&mut self, doctype: DocumentType) {
        self.doctype = doctype;
    }

    fn node_by_named_id(&self, name_id: &str) -> Option<NodeId> {
        self.first_named_id_holder(NodeId::root(), &DomString::from(name_id))
    }

    fn tree_root(&self, id: NodeId) -> NodeId {
        self.tree_root_of(id)
    }

    fn node_by_named_id_in(&self, root: NodeId, name_id: &str) -> Option<NodeId> {
        self.first_named_id_holder(root, &DomString::from(name_id))
    }

    fn node_by_dom_id_in(&self, root: NodeId, id: &DomString) -> Option<NodeId> {
        self.first_named_id_holder(root, id)
    }

    fn node_count(&self) -> usize {
        self.arena.node_count()
    }

    fn peek_next_id(&self) -> NodeId {
        self.arena.peek_next_id()
    }

    fn shrink_to_fit(&mut self) {
        self.arena.shrink_to_fit();
    }

    fn pin(&mut self, id: NodeId) {
        DocumentImpl::pin(self, id);
    }

    fn unpin(&mut self, id: NodeId) {
        DocumentImpl::unpin(self, id);
    }

    // stylesheets

    fn stylesheets(&self) -> &[<C::CssSystem as CssSystem>::Stylesheet] {
        &self.stylesheets
    }

    fn add_stylesheet(&mut self, sheet: <C::CssSystem as CssSystem>::Stylesheet) {
        self.stylesheets.push(sheet);
    }

    fn add_style_element_stylesheet(&mut self, element: NodeId, sheet: <C::CssSystem as CssSystem>::Stylesheet) {
        self.add_style_element_sheet(element, sheet);
    }

    fn add_pending_stylesheet(&mut self, url: &str, media: Option<&str>) {
        // Where it would have gone had the bytes been here. Inline `<style>` blocks keep
        // landing in `stylesheets` while this one is in flight, so the position is recorded
        // now and the sheet slotted in later rather than appended.
        self.pending_stylesheets.push(PendingStylesheet {
            position: self.stylesheets.len(),
            url: url.to_string(),
            media: media.map(str::to_string),
        });
    }

    fn take_pending_stylesheets(&mut self) -> Vec<PendingStylesheet> {
        std::mem::take(&mut self.pending_stylesheets)
    }

    fn insert_stylesheet(&mut self, position: usize, sheet: <C::CssSystem as CssSystem>::Stylesheet) {
        let position = position.min(self.stylesheets.len());
        self.stylesheets.insert(position, sheet);
        if position < self.style_sources.len() {
            self.style_sources.insert(position, None);
        }
    }

    // serialisation

    fn write(&self) -> String {
        self.write_from_node(NodeId::root())
    }

    fn write_from_node(&self, node_id: NodeId) -> String {
        crate::writer::DocumentWriter::write_from_node::<C>(node_id, self)
    }

    /// Serialize a subtree iteratively with XML escaping and balanced tags for inline SVG decoding.
    fn write_xml_from_node(&self, node_id: NodeId) -> String {
        crate::writer::DocumentWriter::write_xml_from_node::<C>(node_id, self)
    }

    fn write_svg_from_node(&self, node_id: NodeId, attrs: &dyn Fn(NodeId) -> Vec<(&'static str, String)>) -> String {
        crate::writer::DocumentWriter::write_svg_from_node::<C>(node_id, self, attrs)
    }
}

// Internal helpers (not part of Document trait)

impl<C: HasDocument<Document = Self>> DocumentImpl<C> {
    /// Keep the errors [`Html5Parser::parse_document`](crate::parser::Html5Parser::parse_document)
    /// returned for this document. The parser hands them back rather than storing them, so a
    /// caller that discards them has none to show.
    pub fn set_parse_errors(&mut self, errors: Vec<ParseError>) {
        self.parse_errors = errors;
    }

    /// The errors kept by [`Self::set_parse_errors`], in the order the parser met them.
    #[must_use]
    pub fn parse_errors(&self) -> &[ParseError] {
        &self.parse_errors
    }

    /// The `<table>` a cell sits in, if it sits in one at all.
    ///
    /// A `<td>` written outside a table is an ordinary element as far as the tree is concerned,
    /// and gets none of the padding a table gives its cells.
    fn enclosing_table(&self, id: NodeId) -> Option<NodeId> {
        let mut current = self.parent(id);
        while let Some(node) = current {
            if self.tag_name(node).is_some_and(|tag| tag.eq_ignore_ascii_case("table")) {
                return Some(node);
            }
            current = self.parent(node);
        }
        None
    }

    /// The root of the tree `node_id` is in: follow parents until there are none. A shadow root
    /// has no parent, so for a node inside a shadow tree that is the shadow root.
    fn tree_root_of(&self, node_id: NodeId) -> NodeId {
        let mut current = node_id;
        while let Some(parent) = self.arena.node_ref(current).and_then(NodeImpl::parent_id) {
            current = parent;
        }
        current
    }

    /// Whether the tree rooted at `root` keeps its ids in the registry: document trees and
    /// shadow trees do, detached subtrees do not.
    fn has_id_registry(&self, root: NodeId) -> bool {
        self.arena
            .node_ref(root)
            .is_some_and(|n| matches!(n.type_of(), NodeType::DocumentNode | NodeType::ShadowRootNode))
    }

    /// Hand what document `document` owns back to the main document, before it is deleted, so
    /// no node names a document that is gone. Its inert document becomes the main document's
    /// when that has none yet; otherwise it stays, its own document as before, and the contents
    /// of the templates that go to the main document go to the main document's inert one.
    fn forget_document(&mut self, document: NodeId) {
        let contents: Vec<NodeId> = self
            .owners
            .iter()
            .filter(|&(_, &owner)| owner == document)
            .filter_map(|(&id, _)| self.fragment_contents(id))
            .collect();
        self.owners.retain(|_, owner| *owner != document);
        if let Some(inert) = self.inert_documents.remove(&document) {
            self.inert_documents.entry(NodeId::root()).or_insert(inert);
        }
        if !contents.is_empty() {
            let inert = self.template_contents_owner(NodeId::root());
            for contents in contents {
                if self.owner_document(contents) != inert {
                    self.set_owner_below(contents, inert);
                }
            }
        }
    }

    /// Make `document` the node document of `id` alone.
    fn set_owner(&mut self, id: NodeId, document: NodeId) {
        if document == NodeId::root() {
            self.owners.remove(&id);
        } else {
            self.owners.insert(id, document);
        }
    }

    /// Point DocumentFragment `fragment` at `host`. Nothing for any other node.
    fn set_fragment_host(&mut self, fragment: NodeId, host: Option<NodeId>) {
        if let Some(NodeDataTypeInternal::DocumentFragment { host: ref mut current }) =
            self.arena.node_ref_mut(fragment).map(|n| &mut n.data)
        {
            *current = host;
        }
    }

    /// The contents of template `id`, when they are a fragment of its own (not a declarative
    /// shadow root).
    fn fragment_contents(&self, id: NodeId) -> Option<NodeId> {
        let contents = self.arena.node_ref(id)?.get_element_data()?.template_contents?;
        (self.arena.node_ref(contents)?.type_of() == NodeType::DocumentFragmentNode).then_some(contents)
    }

    /// "When a template element is created" (HTML 4.12.3): give template `id` an empty
    /// fragment as its contents, owned by `document`'s inert document.
    fn make_template_contents(&mut self, id: NodeId, document: NodeId) {
        let inert = self.template_contents_owner(document);
        let location = self.arena.node_ref(id).map(|n| n.location).unwrap_or_default();
        let mut fragment = NodeImpl::new_document_fragment(location);
        fragment.data = NodeDataTypeInternal::DocumentFragment { host: Some(id) };
        let contents = self.register_node(fragment);
        self.set_owner(contents, inert);
        if let Some(e) = self.arena.node_ref_mut(id).and_then(NodeImpl::get_element_data_mut) {
            e.set_template_contents(contents);
        }
    }

    fn is_document(&self, id: NodeId) -> bool {
        self.arena
            .node_ref(id)
            .is_some_and(|n| n.type_of() == NodeType::DocumentNode)
    }

    /// Make `document` the node document of `node_id` and its shadow-including descendants. A
    /// template's contents go to `document`'s inert document instead (HTML 4.12.3, "adopting
    /// steps").
    fn set_owner_below(&mut self, node_id: NodeId, document: NodeId) {
        let mut stack = vec![(node_id, document)];
        while let Some((id, document)) = stack.pop() {
            let Some(node) = self.arena.node_ref(id) else {
                continue;
            };
            stack.extend(node.children.iter().map(|&child| (child, document)));
            if let Some(root) = node.get_element_data().and_then(|data| data.shadow_root) {
                stack.push((root, document));
            }
            if let Some(contents) = self.fragment_contents(id) {
                let inert = self.template_contents_owner(document);
                stack.push((contents, inert));
            }
            self.set_owner(id, document);
        }
    }

    /// The registry `node_id`'s id belongs in: the root of its tree, if that tree has one.
    fn registry_of(&self, node_id: NodeId) -> Option<NodeId> {
        let mut current = node_id;
        while let Some(parent) = self.arena.node_ref(current).and_then(NodeImpl::parent_id) {
            current = parent;
        }
        self.has_id_registry(current).then_some(current)
    }

    /// Register `node_id` and everything below it in `registry`, or drop them when it is `None`.
    /// Template contents are dropped either way. Shadow trees below it are not walked: they keep
    /// their own registry.
    fn refresh_named_ids(&mut self, node_id: NodeId, registry: Option<NodeId>) {
        let mut stack = vec![(node_id, registry)];
        while let Some((id, registry)) = stack.pop() {
            if let Some(node) = self.arena.node_ref(id) {
                stack.extend(node.children.iter().map(|&child| (child, registry)));
            }
            self.register_named_id(id, registry);
        }
    }

    /// Bring the options at and below `node_id` in line after its ancestors changed. An option
    /// that is now in another select's list of options, or in none, runs the selectedness
    /// setting algorithm on both selects: the option insertion and removing steps.
    fn refresh_options(&mut self, node_id: NodeId) {
        let mut stack = vec![node_id];
        while let Some(id) = stack.pop() {
            // Tree order, as the spec runs the steps for an inserted subtree.
            if let Some(node) = self.arena.node_ref(id) {
                stack.extend(node.children.iter().rev());
            }
            if self.selectedness.is_option(id) {
                self.update_nearest_select(id);
            }
        }
    }

    /// Point `option` at its nearest ancestor select; when that changed, run the setting
    /// algorithm on the select it left and the one it joined
    /// (<https://html.spec.whatwg.org/#update-an-option%27s-nearest-ancestor-select>).
    fn update_nearest_select(&mut self, option: NodeId) {
        let new = selectedness::nearest_ancestor_select::<C>(self, option);
        let old = self.selectedness.set_select(option, new);
        if old == new {
            // Moved within its select, maybe out of a disabled optgroup.
            if let Some(select) = new {
                self.selectedness.set_has_no_enabled(select, false);
            }
            return;
        }
        // A selected option that joins a list deselects the one that was.
        if self.selectedness.is_selected(option) {
            self.deselect_others(option);
        }
        if let Some(old) = old {
            self.run_selectedness_setting(old, None);
        }
        if let Some(new) = new {
            self.run_selectedness_setting(new, Some(option));
        }
    }

    /// Set `option`'s selectedness. In a select without `multiple` an option that becomes
    /// selected deselects the others.
    fn set_option_selected(&mut self, option: NodeId, selected: bool) {
        self.selectedness.set_selected(option, selected);
        if selected {
            self.deselect_others(option);
        }
    }

    fn deselect_others(&mut self, option: NodeId) {
        let Some(select) = self.selectedness.select_of(option) else {
            return;
        };
        if self.attribute(select, "multiple").is_some() {
            return;
        }
        for other in self.selectedness.selected_in(select) {
            if other != option {
                self.selectedness.set_selected(other, false);
            }
        }
    }

    /// The selectedness setting algorithm: of the selected options keep the last, and with none
    /// select the first one that is not disabled, in a select that shows one row
    /// (<https://html.spec.whatwg.org/#selectedness-setting-algorithm>). `joined` is the option
    /// that just joined the list, when that is what this runs for.
    fn run_selectedness_setting(&mut self, select: NodeId, joined: Option<NodeId>) {
        // A deleted select's options are leaving it; there is nothing left to choose for.
        if !self.contains(select) || self.attribute(select, "multiple").is_some() {
            return;
        }
        let selected = self.selectedness.selected_in(select);
        match selected.len() {
            // Nearly every change ends here, without a walk over the options.
            1 => {}
            0 => {
                if selectedness::display_size::<C>(self, select) != 1 {
                    return;
                }
                let first_enabled = match joined {
                    // Every other option is disabled, so only the new one can be first.
                    Some(option) if self.selectedness.has_no_enabled(select) => {
                        Some(option).filter(|&o| !selectedness::is_disabled::<C>(self, o))
                    }
                    _ => selectedness::list_of_options::<C>(self, select)
                        .into_iter()
                        .find(|&option| !selectedness::is_disabled::<C>(self, option)),
                };
                self.selectedness.set_has_no_enabled(select, first_enabled.is_none());
                if let Some(option) = first_enabled {
                    self.selectedness.set_selected(option, true);
                }
            }
            _ => {
                let options = selectedness::list_of_options::<C>(self, select);
                let last = options
                    .iter()
                    .rev()
                    .find(|&&option| self.selectedness.is_selected(option))
                    .copied();
                for option in selected {
                    if Some(option) != last {
                        self.selectedness.set_selected(option, false);
                    }
                }
            }
        }
    }

    /// What follows a write of attribute `name` on `id`: the id index and selectedness. `old`
    /// and `new` say whether `name` was there before and is now.
    fn attribute_changed<N: AttributeName + ?Sized>(&mut self, id: NodeId, name: &N, old: bool, new: bool) {
        // the names these steps follow are text, so a name with a lone surrogate is none of them
        let Some(name) = name.as_text() else {
            return;
        };
        if name == "id" {
            self.refresh_named_id(id);
        }
        self.selectedness_attribute_changed(id, name, old, new);
    }

    /// The option, optgroup and select attribute change steps
    /// (<https://html.spec.whatwg.org/#the-option-element:html-element-attribute-change-steps>).
    /// `old` and `new` say whether `name` was there before and is now.
    fn selectedness_attribute_changed(&mut self, id: NodeId, name: &str, old: bool, new: bool) {
        if self.selectedness.is_option(id) {
            if !matches!(name, "selected" | "disabled") || old == new {
                return;
            }
            if name == "selected" {
                self.set_option_selected(id, new);
            }
            if let Some(select) = self.selectedness.select_of(id) {
                self.run_selectedness_setting(select, None);
            }
        } else if selectedness::is_html::<C>(self, id, "optgroup") {
            if name != "disabled" || old == new {
                return;
            }
            if let Some(select) = selectedness::nearest_ancestor_select::<C>(self, id) {
                self.run_selectedness_setting(select, None);
            }
        } else if selectedness::is_html::<C>(self, id, "select") {
            let multiple_changed = name == "multiple" && old != new;
            if multiple_changed && !new {
                // Back to one choice: the first selected option keeps it.
                let selected = self.selectedness.selected_in(id);
                let first = selectedness::list_of_options::<C>(self, id)
                    .into_iter()
                    .find(|&option| self.selectedness.is_selected(option));
                for option in selected {
                    if Some(option) != first {
                        self.selectedness.set_selected(option, false);
                    }
                }
            }
            if name == "size" || multiple_changed {
                self.run_selectedness_setting(id, None);
            }
        }
    }

    /// Whether `node_id` has an `id` attribute or is registered under one. When neither holds,
    /// refreshing it changes nothing and the ancestor walk can be skipped.
    fn has_named_id_state(&self, node_id: NodeId) -> bool {
        self.named_ids_by_node.contains_key(&node_id)
            || self
                .arena
                .node_ref(node_id)
                .and_then(NodeImpl::get_element_data)
                .is_some_and(|data| data.attributes().contains_key("id"))
    }

    /// Bring `node_id`'s registration in line with its `id` attribute, after that changed.
    fn refresh_named_id(&mut self, node_id: NodeId) {
        if !self.has_named_id_state(node_id) {
            return;
        }
        let registry = self.registry_of(node_id);
        self.register_named_id(node_id, registry);
    }

    /// Register `node_id` under its `id` attribute in `registry`, dropping whatever it was
    /// registered under before. No registry, or an absent or empty value, just unregisters. Any
    /// other value is the element's ID as written, whitespace included
    /// (<https://dom.spec.whatwg.org/#concept-id>).
    fn register_named_id(&mut self, node_id: NodeId, registry: Option<NodeId>) {
        let id_value = registry.and_then(|_| {
            self.arena
                .node_ref(node_id)
                .and_then(NodeImpl::get_element_data)
                .and_then(|data| data.attributes().get_dom("id"))
                .filter(|v| !v.is_empty())
        });
        let (Some(registry), Some(id_value)) = (registry, id_value) else {
            self.unregister_named_id(node_id);
            return;
        };
        // Registered like this already, as for a subtree moved within its tree.
        if self
            .named_ids_by_node
            .get(&node_id)
            .is_some_and(|(r, v)| *r == registry && **v == *id_value)
        {
            return;
        }
        let id_value = Arc::new(id_value.clone());
        self.unregister_named_id(node_id);
        self.named_id_elements
            .entry(registry)
            .or_default()
            .entry(Arc::clone(&id_value))
            .or_default()
            .insert(node_id);
        self.named_ids_by_node.insert(node_id, (registry, id_value));
    }

    fn unregister_named_id(&mut self, node_id: NodeId) {
        let Some((registry, id_value)) = self.named_ids_by_node.remove(&node_id) else {
            return;
        };
        let Some(ids) = self.named_id_elements.get_mut(&registry) else {
            return;
        };
        if let Entry::Occupied(mut e) = ids.entry(id_value) {
            e.get_mut().remove(&node_id);
            if e.get().is_empty() {
                e.swap_remove();
            }
        }
        if ids.is_empty() {
            self.named_id_elements.remove(&registry);
        }
    }

    /// The first element in tree order with `id` `name_id`, in the tree below `root`.
    fn first_named_id_holder(&self, root: NodeId, name_id: &DomString) -> Option<NodeId> {
        if self.has_id_registry(root) {
            let holders = self.named_id_elements.get(&root)?.get(name_id)?;
            if holders.len() <= PAIRWISE_HOLDER_LIMIT {
                return holders
                    .iter()
                    .copied()
                    .reduce(|first, other| if self.precedes(other, first) { other } else { first });
            }
        } else if name_id.is_empty() {
            return None;
        }
        // Many holders, where comparing pairs would rescan the same siblings, or a tree without a
        // registry: walk it in order and stop at the first holder.
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            let Some(node) = self.arena.node_ref(id) else {
                continue;
            };
            let holds = node
                .get_element_data()
                .and_then(|data| data.attributes().get_dom("id"))
                .is_some_and(|v| v == name_id);
            if holds {
                return Some(id);
            }
            stack.extend(node.children.iter().rev());
        }
        None
    }

    /// Whether `a` comes before `b` in tree order. Both must be in the document tree.
    fn precedes(&self, a: NodeId, b: NodeId) -> bool {
        let path_a = self.path_from_root(a);
        let path_b = self.path_from_root(b);
        let common = path_a.iter().zip(&path_b).take_while(|(x, y)| x == y).count();
        let parent = common.checked_sub(1).map(|i| path_a[i]);
        match (path_a.get(common), path_b.get(common)) {
            // Siblings below the last shared ancestor: the earlier child comes first.
            (Some(&child_a), Some(&child_b)) => {
                parent
                    .and_then(|p| self.arena.node_ref(p))
                    .and_then(|n| n.children.iter().find(|&&c| c == child_a || c == child_b))
                    == Some(&child_a)
            }
            // `a` is an ancestor of `b`.
            (None, Some(_)) => true,
            // The same node, or `b` is an ancestor of `a`.
            _ => false,
        }
    }

    /// `node_id` and its ancestors, the root first.
    fn path_from_root(&self, node_id: NodeId) -> Vec<NodeId> {
        let mut path = vec![node_id];
        let mut current = node_id;
        while let Some(parent) = self.arena.node_ref(current).and_then(NodeImpl::parent_id) {
            path.push(parent);
            current = parent;
        }
        path.reverse();
        path
    }

    /// How many changes the document has had: equal counts mean no tree, attribute or quirks
    /// mode change in between. Text and comment data do not count.
    #[must_use]
    pub fn changes(&self) -> u64 {
        self.changes
    }

    /// How many changes to text or comment data the document has had: with [`Self::changes`],
    /// whether anything it shows may have changed.
    #[must_use]
    pub fn data_changes(&self) -> u64 {
        self.data_changes
    }

    /// How many times a script took the document to write to it, whether or not it changed
    /// anything: a node it made and did not attach, a pin, its claim. A copy lent to a
    /// script is kept when this moved.
    #[must_use]
    pub fn writes(&self) -> u64 {
        self.writes
    }

    /// Counts a script taking the document to write to it; see [`Self::writes`].
    pub fn note_write(&mut self) {
        self.writes = self.writes.wrapping_add(1);
    }

    /// How many tree changes the document has had: nodes attached, detached, deleted or
    /// copied, template contents and shadow roots. A live collection that reads only the tree
    /// holds while this stays the same.
    #[must_use]
    pub fn tree_changes(&self) -> u64 {
        self.tree_changes
    }

    /// How many changes the document has had that can change which elements have a class: a
    /// `class` attribute set or removed, a class added, the quirks mode (classes then compare
    /// without case).
    #[must_use]
    pub fn class_changes(&self) -> u64 {
        self.class_changes
    }

    /// How many changes the document has had that set or removed an `id` or `name` attribute:
    /// with the tree changes, what a collection's supported names (DOM 4.2.10.2) can see.
    #[must_use]
    pub fn name_changes(&self) -> u64 {
        self.name_changes
    }

    /// Whether some element may have `key` as its `id`, or, an HTML element, as its `name`.
    /// False means none has: then no collection supports `key` as a name (DOM 4.2.10.2),
    /// which a collection can tell without looking at its elements.
    #[must_use]
    pub fn may_name(&self, key: &str) -> bool {
        self.element_names_unknown || self.element_names.contains_key(key)
    }

    /// Adds element `id`'s `id` and HTML `name` values to `element_names`, or takes them out.
    fn count_element_names(&mut self, id: NodeId, add: bool) {
        let html = self.namespace(id) == Some(HTML_NAMESPACE);
        let values = [Some("id"), html.then_some("name")];
        for attribute in values.into_iter().flatten() {
            let Some(value) = self.attribute(id, attribute).filter(|v| !v.is_empty()) else {
                continue;
            };
            let value = value.to_owned();
            if add {
                *self.element_names.entry(value).or_default() += 1;
            } else if let Some(count) = self.element_names.get_mut(&value) {
                *count -= 1;
                if *count == 0 {
                    self.element_names.remove(&value);
                }
            }
        }
    }

    fn changed(&mut self) {
        self.changes = self.changes.wrapping_add(1);
    }

    fn tree_changed(&mut self) {
        self.changed();
        self.tree_changes = self.tree_changes.wrapping_add(1);
    }

    fn class_changed(&mut self) {
        self.changed();
        self.class_changes = self.class_changes.wrapping_add(1);
    }

    /// A change to attribute `name`: `class` counts towards [`DocumentImpl::class_changes`],
    /// `id` and `name` towards [`DocumentImpl::name_changes`].
    fn count_attribute_change<N: AttributeName + ?Sized>(&mut self, name: &N) {
        match name.as_text() {
            Some("class") => self.class_changed(),
            Some("id" | "name") => {
                self.changed();
                self.name_changes = self.name_changes.wrapping_add(1);
            }
            _ => self.changed(),
        }
    }

    /// Marks `id` as held by the host (a hovered or focused node, an element the parser still
    /// has open), so that freeing a detached tree leaves a tree with `id` in it alone. Pins
    /// count: each `pin` is undone by one [`DocumentImpl::unpin`].
    pub fn pin(&mut self, id: NodeId) {
        *self.pins.entry(id).or_insert(0) += 1;
    }

    /// Undoes one [`DocumentImpl::pin`] of `id`. A tree that was kept for the pin is freed the
    /// next time the realm that scripts the document frees what it no longer reaches.
    pub fn unpin(&mut self, id: NodeId) {
        if let Some(count) = self.pins.get_mut(&id) {
            *count -= 1;
            if *count == 0 {
                self.pins.remove(&id);
                self.pins_released = self.pins_released.wrapping_add(1);
            }
        }
    }

    /// Whether the host holds `id`: see [`DocumentImpl::pin`].
    #[must_use]
    pub fn is_pinned(&self, id: NodeId) -> bool {
        self.pins.contains_key(&id)
    }

    /// Deletes the detached tree under `root`, shadow trees and template contents included,
    /// unless the host pinned a node in it ([`DocumentImpl::pin`]): then it deletes nothing.
    /// Returns whether it deleted the tree; false too when `root` is no detached root, or is a
    /// document (an inert one stays: its document and the template contents it owns name it).
    ///
    /// One pass over the tree: the whole tree goes, so no node is taken out of a child list or
    /// a select's list of options one at a time, as [`DocumentImpl::delete_node_by_id`] does.
    pub fn free_tree(&mut self, root: NodeId) -> bool {
        let detached = self.arena.node_ref(root).is_some_and(|node| node.parent_id().is_none())
            && self.fragment_host(root).is_none()
            && !self.is_document(root);
        if !detached {
            return false;
        }
        let mut nodes = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            nodes.push(node);
            if let Some(node) = self.arena.node_ref(node) {
                stack.extend(node.children.iter().copied());
            }
            stack.extend(self.shadow_root(node));
            stack.extend(self.fragment_contents(node));
        }
        if nodes.iter().any(|&node| self.is_pinned(node)) {
            return false;
        }
        self.changed();
        for &node in &nodes {
            // a shadow root's registry goes with its last id
            self.unregister_named_id(node);
            self.count_element_names(node, false);
            self.selectedness.remove(node);
            self.selectedness.forget_select(node);
            self.owners.remove(&node);
        }
        for node in nodes {
            self.arena.delete_node(node);
        }
        true
    }

    /// How many nodes stopped being pinned: equal counts mean no tree kept for a pin can have
    /// become free in between.
    #[must_use]
    pub fn pins_released(&self) -> u64 {
        self.pins_released
    }

    /// Lets the realm that holds `token` run scripts on this document, unless another realm
    /// does: one realm per document, so the realm that frees a tree nothing reaches knows of
    /// every wrapper there is. A realm's claim ends when it drops its token. Returns whether
    /// the claim was taken.
    pub fn claim_scripting(&mut self, token: &Arc<()>) -> bool {
        if self.scripting.as_ref().is_some_and(|held| held.strong_count() > 0) {
            return false;
        }
        self.scripting = Some(Arc::downgrade(token));
        true
    }

    /// Fetch a node reference by id (internal - not in the Document trait)
    pub fn node_by_id(&self, node_id: NodeId) -> Option<&NodeImpl> {
        self.arena.node_ref(node_id)
    }

    /// Counts as a change: the caller may change anything about the node.
    pub fn node_by_id_mut(&mut self, node_id: NodeId) -> Option<&mut NodeImpl> {
        self.changed();
        self.tree_changes = self.tree_changes.wrapping_add(1);
        self.class_changes = self.class_changes.wrapping_add(1);
        self.name_changes = self.name_changes.wrapping_add(1);
        self.element_names_unknown = true;
        self.arena.node_ref_mut(node_id)
    }

    /// Returns the root node reference, which every document built through
    /// `Document::new()` has.
    ///
    /// `Option` rather than an `expect`: the `Display` impl prints nothing for a document
    /// without one.
    pub fn get_root(&self) -> Option<&NodeImpl> {
        self.arena.node_ref(NodeId::root())
    }

    /// Register a node (assigns id, marks registered). Does NOT attach to tree.
    pub fn register_node(&mut self, mut node: NodeImpl) -> NodeId {
        let node_id = self.arena.get_next_id();
        node.set_id(node_id);
        if node.type_of() == NodeType::DocumentNode {
            self.several_documents = true;
        }
        // Not in the document tree yet, so its `id` is registered by `attach_node`.
        self.arena.register_node_with_node_id(node, node_id);
        self.count_element_names(node_id, true);
        if selectedness::is_html::<C>(self, node_id, "option") {
            let selected = self.attribute(node_id, "selected").is_some();
            self.selectedness.add(node_id, selected);
        }
        node_id
    }

    /// Register a node and attach it to a parent
    pub fn register_node_at(&mut self, node: NodeImpl, parent_id: NodeId, position: Option<usize>) -> NodeId {
        let node_id = self.register_node(node);
        // A new node cannot make a cycle; `attach_node` logs the other refusals.
        let _ = self.attach_node(node_id, parent_id, position);
        node_id
    }

    /// Insert `node_id` under `parent_id`, at `position` or last, moving it from where it was.
    /// On an error the tree is left as it was.
    pub fn attach_node(
        &mut self,
        node_id: NodeId,
        parent_id: NodeId,
        position: Option<usize>,
    ) -> Result<(), AttachError> {
        self.tree_changed();
        // Checked before anything moves: a missing node would otherwise be pushed into the
        // parent's children first and only then be found missing.
        if self.arena.node_ref(node_id).is_none() || self.arena.node_ref(parent_id).is_none() {
            log::warn!("attach_node: node {node_id} or parent {parent_id} not found in arena");
            return Err(AttachError::MissingNode);
        }
        if self.would_cycle(node_id, parent_id) {
            return Err(AttachError::Cycle);
        }
        // Checked here and not in the trait methods: this inherent method is public, so a caller
        // with a concrete `DocumentImpl` reaches it directly.
        if self.refuses_tree_mutation("attach_node", node_id) {
            return Err(AttachError::ShadowRoot);
        }
        if self.is_document(node_id) {
            log::warn!("attach_node: refusing to put document {node_id} under {parent_id}");
            return Err(AttachError::Document);
        }
        if self.node_type(node_id) == NodeType::DocumentFragmentNode {
            log::warn!("attach_node: refusing to put fragment {node_id} under {parent_id}");
            return Err(AttachError::Fragment);
        }
        // Insertion removes the node from where it was, or it ends up in two child lists and
        // the parent walk in `would_cycle` no longer sees every ancestor.
        self.detach_node(node_id);
        // Insert adopts a node of another document first (DOM 4.2.3). Until a second document
        // is made there is only the main one, and nothing to compare.
        if self.several_documents {
            let document = self.owner_document(parent_id);
            if self.owner_document(node_id) != document {
                // The parser's case, a new leaf, takes one map write instead of the walk.
                let leaf = self.arena.node_ref(node_id).is_some_and(|n| {
                    n.children.is_empty()
                        && n.get_element_data()
                            .is_none_or(|e| e.shadow_root.is_none() && e.template_contents.is_none())
                });
                if leaf {
                    self.set_owner(node_id, document);
                } else {
                    self.set_owner_below(node_id, document);
                }
            }
        }
        if let Some(parent_node) = self.arena.node_ref_mut(parent_id) {
            let index = match position {
                Some(position) if position <= parent_node.children().len() => {
                    parent_node.insert(node_id, position);
                    position
                }
                _ => {
                    parent_node.push(node_id);
                    parent_node.children.len() - 1
                }
            };
            self.link_siblings_at(parent_id, index);
        }
        let Some(node) = self.arena.node_ref_mut(node_id) else {
            return Err(AttachError::MissingNode);
        };
        node.parent = Some(parent_id);
        let is_leaf = node.children.is_empty();
        self.refresh_options(node_id);
        if is_leaf {
            // Most attaches are the parser adding a leaf: skip the ancestor walk when it has no id.
            self.refresh_named_id(node_id);
            return Ok(());
        }
        let registry = self.registry_of(node_id);
        self.refresh_named_ids(node_id, registry);
        Ok(())
    }

    /// Whether `node_id` is a host-including inclusive ancestor of `parent_id` (DOM "pre-insert
    /// validity"), so putting it under `parent_id` would make a cycle. Crosses from a shadow
    /// root to its host: a host moved into its own shadow tree is a cycle as well.
    ///
    /// Also true when `parent_id` is gone, so callers refuse the move before they detach.
    fn would_cycle(&self, node_id: NodeId, parent_id: NodeId) -> bool {
        if node_id == parent_id || self.arena.node_ref(parent_id).is_none() {
            return true;
        }
        // A leaf without a shadow tree, and without template contents that are the parent or hold
        // anything, is nobody's ancestor. The parser attaches mostly those, each new template with
        // its contents still empty.
        let is_leaf = self.arena.node_ref(node_id).is_some_and(|n| {
            n.children.is_empty()
                && n.get_element_data().is_none_or(|e| {
                    e.shadow_root.is_none()
                        && e.template_contents
                            .is_none_or(|contents| contents != parent_id && self.children(contents).is_empty())
                })
        });
        if is_leaf {
            return false;
        }
        // Host-including (DOM 4.2.2): from a shadow root or template contents on to the host.
        let mut current = parent_id;
        loop {
            if current == node_id {
                return true;
            }
            match self.arena.node_ref(current).and_then(NodeImpl::parent_id) {
                Some(parent) => current = parent,
                None => match self.fragment_host(current) {
                    Some(host) => current = host,
                    None => return false,
                },
            }
        }
    }

    /// Whether `node_id` must not be copied, because it is a shadow root.
    ///
    /// A shadow root's data holds the id of its host, so a copy would be a second root for the
    /// same host. `ShadowRoot.cloneNode()` throws in the spec; here the caller gets the original
    /// id back, as on the not-found path.
    fn refuses_copy(&self, node_id: NodeId) -> bool {
        let is_shadow_root = self
            .arena
            .node_ref(node_id)
            .is_some_and(|n| n.type_of() == NodeType::ShadowRootNode);
        if is_shadow_root {
            log::warn!("refusing to copy shadow root {node_id}");
        }
        is_shadow_root
    }

    /// One node of a `clone_node`: registered, unattached, no children yet, with `document` as
    /// its node document. An HTML template copy gets contents of its own, empty, as a new
    /// template does; a declarative shadow root the original's contents point at belongs to the
    /// original alone.
    fn copy_node(&mut self, node_id: NodeId, document: NodeId) -> Option<NodeId> {
        let original = self.arena.node_ref(node_id)?;
        let template = original
            .get_element_data()
            .is_some_and(|data| data.name == "template" && data.is_namespace(HTML_NAMESPACE));
        let mut copy = NodeImpl::new_from_node(original);
        // A copied fragment is the contents of no template.
        if let NodeDataTypeInternal::DocumentFragment { ref mut host } = copy.data {
            *host = None;
        }
        let copy_id = self.register_node(copy);
        if !self.is_document(copy_id) {
            self.set_owner(copy_id, document);
        }
        if let Some(data) = self
            .arena
            .node_ref_mut(copy_id)
            .and_then(NodeImpl::get_element_data_mut)
        {
            data.template_contents = None;
        }
        if template {
            self.make_template_contents(copy_id, document);
        }
        Some(copy_id)
    }

    /// Whether a generic tree mutation must leave `node_id` alone because it is a shadow root.
    ///
    /// A shadow root hangs off its host by a side pointer and never appears in a `children`
    /// list. Attaching it would give it a parent and put it into normal traversal as a child of
    /// the element it shadows.
    fn refuses_tree_mutation(&self, what: &str, node_id: NodeId) -> bool {
        let is_shadow_root = self
            .arena
            .node_ref(node_id)
            .is_some_and(|n| n.type_of() == NodeType::ShadowRootNode);
        if is_shadow_root {
            log::warn!("{what}: refusing to move shadow root {node_id} into the ordinary tree");
        }
        is_shadow_root
    }

    pub fn detach_node(&mut self, node_id: NodeId) {
        self.tree_changed();
        let Some(parent) = self.node_by_id(node_id).map(NodeImpl::parent_id) else {
            return;
        };
        if let Some(parent_id) = parent {
            let removed_at = self
                .arena
                .node_ref_mut(parent_id)
                .and_then(|parent_node| parent_node.remove(node_id));
            if let Some(index) = removed_at {
                self.link_siblings_at(parent_id, index);
            }

            if let Some(node) = self.arena.node_ref_mut(node_id) {
                node.set_parent(None);
                node.previous_sibling = None;
                node.next_sibling = None;
                self.refresh_named_ids(node_id, None);
            }
            self.refresh_options(node_id);
        }
    }

    /// Move `node_id` to the end of `parent_id`'s children, as DOM `appendChild` does - also
    /// when it is already one of them. A move `attach_node` refuses leaves the tree as it was.
    pub fn relocate_node(&mut self, node_id: NodeId, parent_id: NodeId) {
        // `attach_node` detaches the node itself, once its checks have passed.
        let _ = self.attach_node(node_id, parent_id, None);
    }

    /// Delete `node_id` from the arena, and its shadow root if it is a host. Their children stay,
    /// each the root of its own detached tree, and the ids below `node_id` leave the document's
    /// registry.
    pub fn delete_node_by_id(&mut self, node_id: NodeId) {
        // An inert document stays: its document and the template contents it owns name it.
        if self.inert_documents.get(&node_id) == Some(&node_id) {
            log::warn!("delete_node_by_id: refusing to delete inert document {node_id}");
            return;
        }
        if node_id != NodeId::root() && self.is_document(node_id) {
            self.forget_document(node_id);
        }
        self.tree_changed();
        // The host and its shadow root each name the other, so deleting either clears the link
        // the other way round. Done here and not in `Document::remove` because this inherent
        // method is public.
        //
        // Deleting the root drops the host's side pointer.
        if let Some(host) = self.shadow_host(node_id) {
            if let Some(host_node) = self.arena.node_ref_mut(host) {
                if let NodeDataTypeInternal::Element(ref mut e) = host_node.data {
                    e.shadow_root = None;
                }
            }
        }
        // Deleting the host takes the root with it. Nothing else can reach a shadow root - it
        // has no parent and appears in no `children` list - so leaving it behind would strand a
        // node whose only remaining reference points at a deleted host.
        if let Some(root) = self.shadow_root(node_id) {
            self.refresh_named_ids(root, None);
            self.orphan_children(root);
            self.arena.delete_node(root);
            self.owners.remove(&root);
        }
        // Deleting template contents drops the template's pointer to them, as for a shadow root.
        if let Some(template) = self
            .fragment_host(node_id)
            .filter(|_| self.shadow_host(node_id).is_none())
        {
            if let Some(e) = self
                .arena
                .node_ref_mut(template)
                .and_then(NodeImpl::get_element_data_mut)
            {
                if e.template_contents == Some(node_id) {
                    e.template_contents = None;
                }
            }
        }
        // A template's contents likewise: only the template points at them.
        if let Some(contents) = self.fragment_contents(node_id) {
            self.orphan_children(contents);
            self.arena.delete_node(contents);
            self.owners.remove(&contents);
        }
        let Some(parent) = self.arena.node_ref(node_id).map(NodeImpl::parent_id) else {
            return;
        };
        if let Some(parent_id) = parent {
            let removed_at = self
                .arena
                .node_ref_mut(parent_id)
                .and_then(|parent_node| parent_node.remove(node_id));
            if let Some(index) = removed_at {
                self.link_siblings_at(parent_id, index);
            }
        }
        // The node and everything below it leave the document tree, so `getElementById` must
        // stop finding them. The arena only drops this one slot.
        self.refresh_named_ids(node_id, None);
        self.count_element_names(node_id, false);
        let children = self.children(node_id).to_vec();
        self.orphan_children(node_id);
        self.arena.delete_node(node_id);
        self.owners.remove(&node_id);
        if let Some(select) = self.selectedness.remove(node_id) {
            self.run_selectedness_setting(select, None);
        }
        self.selectedness.set_has_no_enabled(node_id, false);
        for child in children {
            self.refresh_options(child);
        }
    }

    /// Clear the parent and sibling links of `node_id`'s children before its slot goes. The
    /// arena keeps them, and a parent link to a deleted slot would make that slot their tree root.
    fn orphan_children(&mut self, node_id: NodeId) {
        let children = self
            .arena
            .node_ref(node_id)
            .map(|n| n.children.clone())
            .unwrap_or_default();
        for child in children {
            if let Some(node) = self.arena.node_ref_mut(child) {
                node.set_parent(None);
                node.previous_sibling = None;
                node.next_sibling = None;
            }
        }
    }

    /// Set the sibling links around `index` of `parent_id`'s children, after a child was put
    /// there or taken from there: between the child before `index`, the child at it and the
    /// child after it.
    fn link_siblings_at(&mut self, parent_id: NodeId, index: usize) {
        let Some(children) = self.arena.node_ref(parent_id).map(|n| &n.children) else {
            return;
        };
        let before = index.checked_sub(1).and_then(|i| children.get(i).copied());
        let at = children.get(index).copied();
        let after = children.get(index + 1).copied();
        if let Some(node) = before.and_then(|id| self.arena.node_ref_mut(id)) {
            node.next_sibling = at;
        }
        if let Some(node) = at.and_then(|id| self.arena.node_ref_mut(id)) {
            node.previous_sibling = before;
            node.next_sibling = after;
        }
        if let Some(node) = after.and_then(|id| self.arena.node_ref_mut(id)) {
            node.previous_sibling = at;
        }
    }

    pub fn get_next_sibling(&self, reference_node: NodeId) -> Option<NodeId> {
        self.node_by_id(reference_node)?.next_sibling
    }

    pub fn get_previous_sibling(&self, reference_node: NodeId) -> Option<NodeId> {
        self.node_by_id(reference_node)?.previous_sibling
    }

    /// Iterate over all registered nodes with their ids.
    pub fn nodes(&self) -> impl Iterator<Item = (NodeId, &NodeImpl)> {
        self.arena.nodes()
    }

    // display helper

    pub fn print_tree(&self, node: &NodeImpl, prefix: String, last: bool, f: &mut Formatter) {
        let mut buffer = prefix.clone();
        if last {
            buffer.push_str("└─ ");
        } else {
            buffer.push_str("├─ ");
        }

        match &node.data {
            NodeDataTypeInternal::Document(_) => {
                let _ = writeln!(f, "{buffer}Document");
            }
            NodeDataTypeInternal::DocType(doctype) => {
                let DocTypeData {
                    name,
                    pub_identifier,
                    sys_identifier,
                } = &**doctype;
                let _ = writeln!(f, r#"{buffer}<!DOCTYPE {name} "{pub_identifier}" "{sys_identifier}">"#);
            }
            NodeDataTypeInternal::Text(data) => {
                let _ = writeln!(f, r#"{buffer}"{}""#, data.value());
            }
            NodeDataTypeInternal::Comment(CommentData { value, .. }) => {
                let _ = writeln!(f, "{buffer}<!-- {} -->", value.lossy());
            }
            NodeDataTypeInternal::Element(element) => {
                let _ = write!(f, "{}<{}", buffer, element.name);
                for (key, value) in element.attributes() {
                    let _ = write!(f, " {key}={value}");
                }
                let _ = writeln!(f, ">");
            }
            NodeDataTypeInternal::ShadowRoot(data) => {
                let _ = writeln!(f, "{buffer}#shadow-root ({})", data.init.mode.as_attribute());
            }
            NodeDataTypeInternal::DocumentFragment { .. } => {
                let _ = writeln!(f, "{buffer}#document-fragment");
            }
        }

        if prefix.len() > 40 {
            let _ = writeln!(f, "...");
            return;
        }

        let mut buffer = prefix;
        if last {
            buffer.push_str("   ");
        } else {
            buffer.push_str("│  ");
        }

        // A shadow root and a template's contents are not among the node's children, so splice
        // them in front of them.
        let shadow_root = match &node.data {
            NodeDataTypeInternal::Element(e) => e.shadow_root,
            _ => None,
        };
        let subtrees: Vec<NodeId> = shadow_root
            .into_iter()
            .chain(self.fragment_contents(node.id))
            .chain(node.children.iter().copied())
            .collect();

        let len = subtrees.len();
        for (i, child_id) in subtrees.iter().enumerate() {
            let Some(child_node) = self.node_by_id(*child_id) else {
                continue;
            };
            self.print_tree(child_node, buffer.clone(), i == len - 1, f);
        }
    }
}

impl<C: HasDocument<Document = Self>> Display for DocumentImpl<C> {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        if let Some(root) = self.get_root() {
            self.print_tree(root, String::new(), true, f);
        }
        Ok(())
    }
}

// Tree iterator

pub struct TreeIterator<'a, C: HasDocument> {
    current_node_id: Option<NodeId>,
    node_stack: Vec<NodeId>,
    document: &'a C::Document,
}

impl<'a, C: HasDocument> TreeIterator<'a, C> {
    #[must_use]
    pub fn new(doc: &'a C::Document) -> Self {
        let node_stack = vec![doc.root()];
        Self {
            current_node_id: None,
            document: doc,
            node_stack,
        }
    }
}

impl<C: HasDocument> Iterator for TreeIterator<'_, C> {
    type Item = NodeId;

    fn next(&mut self) -> Option<NodeId> {
        if let Some(node_id) = self.node_stack.pop() {
            // Push children in reverse order so first child is processed first
            for child_id in self.document.children(node_id).iter().rev() {
                self.node_stack.push(*child_id);
            }

            self.current_node_id = Some(node_id);
            return self.current_node_id;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::builder::DocumentBuilderImpl;
    use crate::node::HTML_NAMESPACE;
    use crate::parser::Html5Parser;
    use gosub_css3::system::Css3System;
    use gosub_interface::config::ModuleConfiguration;
    use gosub_interface::document::OpenSelect;
    use gosub_interface::interaction::{InteractionSnapshot, InteractionState};
    use gosub_interface::node::ShadowRootMode;

    #[derive(Clone, Debug, PartialEq)]
    struct Config;

    impl ModuleConfiguration for Config {
        type CssSystem = Css3System;
        type Document = DocumentImpl<Self>;
        type HtmlParser = Html5Parser<'static, Self>;
    }

    fn element(doc: &mut DocumentImpl<Config>, name: &str, parent: NodeId) -> NodeId {
        element_with_id(doc, name, parent, None)
    }

    fn element_with_id(doc: &mut DocumentImpl<Config>, name: &str, parent: NodeId, id: Option<&str>) -> NodeId {
        let node = detached_element(doc, name, id);
        doc.attach_node(node, parent, None).unwrap();
        node
    }

    fn detached_element(doc: &mut DocumentImpl<Config>, name: &str, id: Option<&str>) -> NodeId {
        let mut attributes = Attributes::new();
        if let Some(id) = id {
            attributes.insert("id".to_string(), id.to_string());
        }
        doc.create_element(name, Some(HTML_NAMESPACE), attributes, Location::default())
    }

    /// `state` read against `doc` as a style pass reads it.
    fn snapshot(doc: &DocumentImpl<Config>, state: &InteractionState) -> InteractionSnapshot {
        InteractionSnapshot::new::<Config>(state, doc)
    }

    /// A copy has the same nodes under the same ids, and changes apart from the original.
    #[test]
    fn a_copy_keeps_the_node_ids_and_changes_on_its_own() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let p = element_with_id(&mut doc, "p", root, Some("a"));
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());

        let mut copy = doc.clone();
        assert_eq!(copy.node_by_dom_id_in(root, &"a".into()), Some(p));
        assert_eq!(copy.changes(), doc.changes());
        assert_eq!(copy.stylesheets.len(), 1);

        let em = element(&mut copy, "em", p);
        assert_ne!(copy.changes(), doc.changes());
        assert!(copy.contains(em));
        assert!(!doc.contains(em));
        assert!(doc.children(p).is_empty());
    }

    #[test]
    fn deleting_a_node_drops_its_interaction_state() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let select = element(&mut doc, "select", root);
        let option = element(&mut doc, "option", select);
        let input = element(&mut doc, "input", root);

        let mut state = InteractionState {
            focus: Some(input),
            focus_visible: true,
            open_select: Some(OpenSelect {
                select,
                hover: None,
                active: None,
                first_row: 0,
                viewport: (0.0, 100.0),
            }),
            ..Default::default()
        };
        state.set_checked(input, Some(true));
        state.set_size(input, Some((10.0, 20.0)));
        state.set_selected(select, Some(option));

        doc.delete_node_by_id(input);
        let ix = snapshot(&doc, &state);
        assert_eq!(ix.focused_node(), None, "focus does not survive its node");
        assert!(!ix.is_checked::<Config>(&doc, input));
        assert_eq!(ix.control_size(input), None);

        // Deleting the *option* clears the select's choice, which points at it.
        doc.delete_node_by_id(option);
        assert_eq!(snapshot(&doc, &state).selected_option::<Config>(&doc, select), None);

        doc.delete_node_by_id(select);
        assert!(
            snapshot(&doc, &state).open_select().is_none(),
            "the open dropdown closes with its select"
        );
    }

    #[test]
    fn deleting_the_picked_option_falls_back_to_the_default() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let (select, a, b, state) = picked_option(&mut doc);

        doc.delete_node_by_id(b);

        let ix = snapshot(&doc, &state);
        assert_eq!(ix.selected_option::<Config>(&doc, select), Some(a));
        assert!(ix.is_checked::<Config>(&doc, a));
    }

    /// Detach and delete take the node out of its parent's child list and leave the order of
    /// the other children alone, for the first, a middle and the last child.
    #[test]
    fn detach_and_delete_keep_the_sibling_order() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let parent = element(&mut doc, "div", root);
        let kids: Vec<NodeId> = (0..5).map(|_| element(&mut doc, "p", parent)).collect();

        doc.detach_node(kids[4]);
        assert_eq!(doc.children(parent), &kids[..4]);
        assert_eq!(doc.parent(kids[4]), None);
        doc.detach_node(kids[0]);
        assert_eq!(doc.children(parent), &kids[1..4]);
        doc.delete_node_by_id(kids[2]);
        assert_eq!(doc.children(parent), &[kids[1], kids[3]]);

        // Detaching a detached node changes nothing; reattaching puts it back once.
        doc.detach_node(kids[4]);
        doc.attach_node(kids[4], parent, Some(1)).unwrap();
        assert_eq!(doc.children(parent), &[kids[1], kids[4], kids[3]]);

        // A move within the same parent leaves a single entry.
        doc.attach_node(kids[1], parent, None).unwrap();
        assert_eq!(doc.children(parent), &[kids[4], kids[3], kids[1]]);
        doc.attach_node(kids[1], parent, Some(0)).unwrap();
        assert_eq!(doc.children(parent), &[kids[1], kids[4], kids[3]]);
    }

    /// html > (old > input, new): the input focused.
    fn focused_input(doc: &mut DocumentImpl<Config>) -> (NodeId, NodeId, NodeId, InteractionState) {
        let root = doc.root();
        let old = element(doc, "div", root);
        let new = element(doc, "section", root);
        let input = element(doc, "input", old);
        let state = InteractionState {
            focus: Some(input),
            focus_visible: true,
            ..Default::default()
        };
        (old, new, input, state)
    }

    #[test]
    fn moving_the_focused_element_moves_focus_within() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let (old, new, input, state) = focused_input(&mut doc);
        assert!(snapshot(&doc, &state).is_focus_within(old));

        doc.attach_node(input, new, None).unwrap();

        let ix = snapshot(&doc, &state);
        assert!(!ix.is_focus_within(old), "the old parent no longer holds the focus");
        assert!(ix.is_focus_within(new));
        assert!(ix.is_focus_within(input));
        assert!(ix.is_focus_within(doc.root()));
        assert_eq!(ix.focused_node(), Some(input), "the focus stays on the element");
    }

    #[test]
    fn moving_an_ancestor_of_the_focused_element_moves_focus_within() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let (old, new, input, state) = focused_input(&mut doc);
        let wrapper = element(&mut doc, "div", old);
        doc.attach_node(input, wrapper, None).unwrap();

        doc.attach_node(wrapper, new, Some(0)).unwrap();

        let ix = snapshot(&doc, &state);
        assert!(!ix.is_focus_within(old));
        assert!(ix.is_focus_within(new));
        assert!(ix.is_focus_within(wrapper));
    }

    #[test]
    fn relocating_the_focused_element_moves_focus_within() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let (old, new, input, state) = focused_input(&mut doc);

        Document::relocate_node(&mut doc, input, new);

        let ix = snapshot(&doc, &state);
        assert!(!ix.is_focus_within(old));
        assert!(ix.is_focus_within(new));
    }

    /// Nothing is focused, and no element is `:focus-within`.
    fn assert_nothing_focused(ix: &InteractionSnapshot, nodes: &[NodeId]) {
        assert_eq!(ix.focused_node(), None);
        for &node in nodes {
            assert!(!ix.is_focused(node) && !ix.is_focus_visible(node), "{node:?} focused");
            assert!(!ix.is_focus_within(node), "{node:?} :focus-within");
        }
    }

    #[test]
    fn detaching_the_focused_element_leaves_nothing_focused() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let (old, _, input, state) = focused_input(&mut doc);

        doc.detach_node(input);

        assert_nothing_focused(&snapshot(&doc, &state), &[doc.root(), old, input]);
    }

    /// html > old > wrapper > input: focus deep in the subtree that goes.
    fn deeply_focused_input(doc: &mut DocumentImpl<Config>) -> (NodeId, NodeId, NodeId, InteractionState) {
        let (old, _, input, state) = focused_input(doc);
        let wrapper = element(doc, "div", old);
        doc.attach_node(input, wrapper, None).unwrap();
        (old, wrapper, input, state)
    }

    #[test]
    fn detaching_an_ancestor_of_the_focused_element_leaves_nothing_focused() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let (old, wrapper, input, state) = deeply_focused_input(&mut doc);

        doc.detach_node(old);

        assert_nothing_focused(&snapshot(&doc, &state), &[doc.root(), old, wrapper, input]);
    }

    #[test]
    fn deleting_an_ancestor_of_the_focused_element_leaves_nothing_focused() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let (old, wrapper, input, state) = deeply_focused_input(&mut doc);

        // The input outlives its ancestor: it is the root of a detached tree now.
        doc.delete_node_by_id(old);
        assert!(doc.contains(input));

        assert_nothing_focused(&snapshot(&doc, &state), &[doc.root(), wrapper, input]);
    }

    #[test]
    fn focus_that_left_the_document_does_not_come_back_with_it() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let (old, _, input, mut state) = focused_input(&mut doc);
        state.set_size(input, Some((10.0, 20.0)));

        doc.detach_node(input);
        state.prune::<Config>(&doc);
        doc.attach_node(input, old, None).unwrap();

        assert_eq!(state.focus, None);
        assert!(!state.focus_visible);
        assert_nothing_focused(&snapshot(&doc, &state), &[doc.root(), old, input]);
        assert_eq!(
            snapshot(&doc, &state).control_size(input),
            Some((10.0, 20.0)),
            "what the user did to the control itself stays with it"
        );
    }

    #[test]
    fn focus_in_a_shadow_tree_is_in_the_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let host = element(&mut doc, "div", root);
        let shadow = shadow_root_of(&mut doc, host);
        let input = element(&mut doc, "input", shadow);
        let mut state = InteractionState {
            focus: Some(input),
            ..Default::default()
        };

        state.prune::<Config>(&doc);

        assert_eq!(state.focus, Some(input));
        assert_eq!(snapshot(&doc, &state).focused_node(), Some(input));

        doc.detach_node(host);
        assert_eq!(snapshot(&doc, &state).focused_node(), None, "the host took it out");
    }

    #[test]
    fn focus_in_a_templates_contents_is_not_in_the_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let (old, _, input, state) = focused_input(&mut doc);
        let template = element(&mut doc, "template", old);
        let contents = doc.template_contents(template).unwrap();

        doc.attach_node(input, contents, None).unwrap();

        assert_nothing_focused(&snapshot(&doc, &state), &[doc.root(), old, template, input]);
    }

    #[test]
    fn detaching_an_ancestor_of_the_open_select_closes_it() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let form = element(&mut doc, "form", root);
        let select = element(&mut doc, "select", form);
        let mut state = InteractionState {
            open_select: Some(OpenSelect {
                select,
                hover: None,
                active: None,
                first_row: 0,
                viewport: (0.0, 100.0),
            }),
            ..Default::default()
        };

        doc.detach_node(form);

        assert!(snapshot(&doc, &state).open_select().is_none());
        state.prune::<Config>(&doc);
        doc.attach_node(form, root, None).unwrap();
        assert!(snapshot(&doc, &state).open_select().is_none(), "and it stays closed");
    }

    #[test]
    fn moving_an_unrelated_node_leaves_focus_within_alone() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let (old, new, input, state) = focused_input(&mut doc);
        let other = element(&mut doc, "p", new);

        doc.attach_node(other, old, None).unwrap();

        let ix = snapshot(&doc, &state);
        assert!(ix.is_focus_within(old));
        assert!(ix.is_focus_within(input));
        assert!(!ix.is_focus_within(new));
        assert!(!ix.is_focus_within(other));
    }

    #[test]
    fn moving_an_ancestor_of_the_hovered_node_moves_hover() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let old = element(&mut doc, "div", root);
        let new = element(&mut doc, "section", root);
        let wrapper = element(&mut doc, "div", old);
        let leaf = element(&mut doc, "span", wrapper);
        let state = InteractionState {
            hover_leaf: Some(leaf),
            ..Default::default()
        };
        assert!(snapshot(&doc, &state).is_hovered(old));

        doc.attach_node(wrapper, new, None).unwrap();

        let ix = snapshot(&doc, &state);
        assert!(!ix.is_hovered(old), "the old parent is no longer under the pointer");
        assert!(ix.is_hovered(new));
        assert!(ix.is_hovered(wrapper));
        assert!(ix.is_hovered(leaf));
        assert!(ix.is_hovered(root));
    }

    #[test]
    fn a_hovered_node_out_of_the_document_is_not_hovered() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let div = element(&mut doc, "div", root);
        let wrapper = element(&mut doc, "div", div);
        let leaf = element(&mut doc, "span", wrapper);
        let state = InteractionState {
            hover_leaf: Some(leaf),
            ..Default::default()
        };

        doc.detach_node(wrapper);
        let ix = snapshot(&doc, &state);
        for id in [leaf, wrapper, div, root] {
            assert!(!ix.is_hovered(id), "{id:?}");
        }

        // the state keeps the leaf, so it is hovered again once it is back
        doc.attach_node(wrapper, div, None).unwrap();
        let ix = snapshot(&doc, &state);
        assert!(ix.is_hovered(leaf) && ix.is_hovered(div));
    }

    /// html > select > (a, b, c), with `b` picked.
    fn picked_option(doc: &mut DocumentImpl<Config>) -> (NodeId, NodeId, NodeId, InteractionState) {
        let root = doc.root();
        let select = element(doc, "select", root);
        let a = element(doc, "option", select);
        let b = element(doc, "option", select);
        element(doc, "option", select);
        let mut state = InteractionState::default();
        state.set_selected(select, Some(b));
        (select, a, b, state)
    }

    #[test]
    fn a_picked_option_detached_from_its_select_is_no_longer_its_choice() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let (select, a, b, state) = picked_option(&mut doc);

        doc.detach_node(b);

        let ix = snapshot(&doc, &state);
        assert_eq!(
            ix.selected_option::<Config>(&doc, select),
            Some(a),
            "back to the first option"
        );
        assert!(ix.is_checked::<Config>(&doc, a));
        assert!(!ix.is_checked::<Config>(&doc, b));
    }

    #[test]
    fn a_picked_option_moved_to_another_select_is_no_longer_the_first_ones_choice() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let (select, a, b, state) = picked_option(&mut doc);
        let root = doc.root();
        let other = element(&mut doc, "select", root);
        let first = element(&mut doc, "option", other);

        doc.attach_node(b, other, None).unwrap();

        let ix = snapshot(&doc, &state);
        assert_eq!(ix.selected_option::<Config>(&doc, select), Some(a));
        assert_eq!(ix.selected_option::<Config>(&doc, other), Some(first));
        assert!(!ix.is_checked::<Config>(&doc, b));
    }

    #[test]
    fn a_picked_option_moved_within_its_select_stays_picked() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let (select, _, b, state) = picked_option(&mut doc);
        let group = element(&mut doc, "optgroup", select);

        doc.attach_node(b, select, None).unwrap();
        let ix = snapshot(&doc, &state);
        assert_eq!(ix.selected_option::<Config>(&doc, select), Some(b), "moved to the end");

        doc.attach_node(b, group, None).unwrap();
        let ix = snapshot(&doc, &state);
        assert_eq!(
            ix.selected_option::<Config>(&doc, select),
            Some(b),
            "moved into an optgroup"
        );
        assert!(ix.is_checked::<Config>(&doc, b));
    }

    #[test]
    fn a_picked_option_moved_into_a_wrapper_in_its_select_stays_picked() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let (select, _, b, state) = picked_option(&mut doc);
        let wrapper = element(&mut doc, "div", select);

        doc.attach_node(b, wrapper, None).unwrap();

        assert_eq!(snapshot(&doc, &state).selected_option::<Config>(&doc, select), Some(b));
    }

    #[test]
    fn a_picked_option_moved_where_it_stops_being_an_option_of_its_select_is_dropped() {
        // A datalist, hr or option in between, or a second optgroup, ends the select's options.
        let tags: [&[&str]; 4] = [&["datalist"], &["hr"], &["option"], &["optgroup", "optgroup"]];
        for path in tags {
            let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
            let (select, a, b, state) = picked_option(&mut doc);
            let mut parent = select;
            for tag in path {
                parent = element(&mut doc, tag, parent);
            }

            doc.attach_node(b, parent, None).unwrap();

            assert_eq!(
                snapshot(&doc, &state).selected_option::<Config>(&doc, select),
                Some(a),
                "{path:?}"
            );
        }
    }

    #[test]
    fn a_picked_option_moved_out_and_back_is_picked_again() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let (select, a, b, state) = picked_option(&mut doc);
        let root = doc.root();
        let elsewhere = element(&mut doc, "div", root);

        doc.attach_node(b, elsewhere, None).unwrap();
        assert_eq!(snapshot(&doc, &state).selected_option::<Config>(&doc, select), Some(a));

        doc.attach_node(b, select, None).unwrap();
        assert_eq!(snapshot(&doc, &state).selected_option::<Config>(&doc, select), Some(b));
    }

    /// The id of `select`'s default option in `body`, with nothing picked.
    fn default_option(body: &str) -> Option<String> {
        let doc = crate::html_compile::<Config>(&format!("<!DOCTYPE html><body><select id=\"s\">{body}</select>"));
        let select = doc.node_by_named_id("s").unwrap();
        let ix = snapshot(&doc, &InteractionState::default());
        ix.selected_option::<Config>(&doc, select)
            .map(|o| doc.attribute(o, "id").unwrap_or_default().to_string())
    }

    #[test]
    fn the_last_selected_option_is_the_default() {
        let cases = [
            ("<option id=a selected><option id=b selected>", "b"),
            (
                "<option id=a selected><option id=b selected><option id=c selected>",
                "c",
            ),
            (
                "<option id=a selected><option id=b><option id=c selected><option id=d>",
                "c",
            ),
            (
                "<option id=a selected><optgroup><option id=b selected></optgroup><option id=c>",
                "b",
            ),
            ("<optgroup><option id=a selected></optgroup><option id=b selected>", "b"),
            // Selectedness does not care about disabled.
            ("<option id=a><option id=b disabled selected>", "b"),
            ("<option id=a><optgroup disabled><option id=b selected></optgroup>", "b"),
        ];
        for (body, want) in cases {
            assert_eq!(default_option(body).as_deref(), Some(want), "{body}");
        }
    }

    #[test]
    fn without_a_selected_option_the_first_enabled_one_is_the_default() {
        let cases = [
            ("<option id=a><option id=b>", Some("a")),
            ("<option id=a disabled><option id=b>", Some("b")),
            ("<optgroup disabled><option id=a></optgroup><option id=b>", Some("b")),
            (
                "<optgroup disabled><option id=a></optgroup><optgroup><option id=b></optgroup>",
                Some("b"),
            ),
            ("<optgroup><option id=a disabled><option id=b></optgroup>", Some("b")),
            (
                "<option id=a disabled><optgroup disabled><option id=b></optgroup>",
                None,
            ),
            ("", None),
        ];
        for (body, want) in cases {
            assert_eq!(default_option(body).as_deref(), want, "{body}");
        }
    }

    #[test]
    fn an_svg_or_mathml_option_is_not_an_option() {
        for namespace in [crate::node::SVG_NAMESPACE, crate::node::MATHML_NAMESPACE] {
            let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
            let root = doc.root();
            let select = element(&mut doc, "select", root);
            let mut selected = Attributes::new();
            selected.insert("selected".to_string(), String::new());
            let foreign = doc.create_element("option", Some(namespace), selected, Location::default());
            doc.attach_node(foreign, select, None).unwrap();
            let option = element(&mut doc, "option", select);

            let ix = snapshot(&doc, &InteractionState::default());
            assert_eq!(ix.selected_option::<Config>(&doc, select), Some(option), "{namespace}");
            assert!(!ix.is_checked::<Config>(&doc, foreign), "{namespace}");
        }
    }

    /// The id index and selectedness follow `id` and `selected`, given as text or as a
    /// `DomString`; a name with a lone surrogate after them is another attribute.
    #[test]
    fn a_name_with_a_lone_surrogate_is_not_id_or_selected() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let select = element(&mut doc, "select", root);
        let a = element(&mut doc, "option", select);
        let b = element(&mut doc, "option", select);
        let id_lone = DomString::from_utf16(&[0x69, 0x64, 0xD800]);
        let selected_lone = DomString::from_utf16(&[0x73, 0x65, 0x6C, 0x65, 0x63, 0x74, 0x65, 0x64, 0xD800]);

        doc.set_attribute(b, "id", "x");
        doc.set_attribute(b, &id_lone, "y");
        assert_eq!(doc.node_by_named_id("x"), Some(b));
        assert_eq!(doc.node_by_named_id("y"), None);
        doc.remove_attribute(b, &id_lone);
        assert_eq!(doc.node_by_named_id("x"), Some(b));
        doc.set_attribute(b, &DomString::from("id"), "z");
        assert_eq!(doc.node_by_named_id("x"), None);
        assert_eq!(doc.node_by_named_id("z"), Some(b));
        doc.remove_attribute(b, &DomString::from("id"));
        assert_eq!(doc.node_by_named_id("z"), None);

        let selected = |doc: &DocumentImpl<Config>| {
            snapshot(doc, &InteractionState::default()).selected_option::<Config>(doc, select)
        };
        assert_eq!(selected(&doc), Some(a));
        doc.set_attribute(b, &selected_lone, "");
        assert!(!doc.is_option_selected(b));
        assert_eq!(selected(&doc), Some(a));
        doc.set_attribute(b, &DomString::from("selected"), "");
        assert!(doc.is_option_selected(b));
        assert_eq!(selected(&doc), Some(b));
        doc.remove_attribute(b, &DomString::from("selected"));
        assert!(!doc.is_option_selected(b));
    }

    #[test]
    fn an_option_in_a_nested_optgroup_is_not_an_option() {
        // The parser never nests optgroups; the DOM can.
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let select = element(&mut doc, "select", root);
        let a = element(&mut doc, "option", select);
        let outer = element(&mut doc, "optgroup", select);
        let inner = element(&mut doc, "optgroup", outer);
        let b = element(&mut doc, "option", inner);
        doc.set_attribute(a, "selected", "");
        doc.set_attribute(b, "selected", "");

        let ix = snapshot(&doc, &InteractionState::default());
        assert_eq!(ix.selected_option::<Config>(&doc, select), Some(a));
        assert_eq!(doc.option_select(b), None);

        // `b` is not there to fall back to.
        doc.delete_node_by_id(a);
        let ix = snapshot(&doc, &InteractionState::default());
        assert_eq!(ix.selected_option::<Config>(&doc, select), None);
    }

    #[test]
    fn disabling_the_default_option_keeps_it_the_default() {
        let mut doc =
            crate::html_compile::<Config>("<!DOCTYPE html><body><select id=s><option id=a><option id=b></select>");
        let [select, a, b] = ["s", "a", "b"].map(|id| doc.node_by_named_id(id).unwrap());
        doc.set_attribute(a, "disabled", "");

        let ix = snapshot(&doc, &InteractionState::default());
        assert_eq!(ix.selected_option::<Config>(&doc, select), Some(a));
        assert!(ix.is_checked::<Config>(&doc, a));
        assert!(!ix.is_checked::<Config>(&doc, b));
    }

    #[test]
    fn a_pick_outlives_a_change_to_the_default() {
        let mut doc = crate::html_compile::<Config>(
            "<!DOCTYPE html><body><select id=s><option id=a><option id=b><option id=c></select>",
        );
        let [select, a, b, c] = ["s", "a", "b", "c"].map(|id| doc.node_by_named_id(id).unwrap());
        let mut state = InteractionState::default();
        state.set_selected(select, Some(b));
        doc.set_attribute(a, "disabled", "");
        assert_eq!(snapshot(&doc, &state).selected_option::<Config>(&doc, select), Some(b));

        // Without the pick the document's choice shows again: still `a`, disabled or not.
        doc.delete_node_by_id(b);
        let ix = snapshot(&doc, &state);
        assert_eq!(ix.selected_option::<Config>(&doc, select), Some(a));
        assert!(!ix.is_checked::<Config>(&doc, c));
    }

    #[test]
    fn an_option_outside_a_select_is_checked_when_selected() {
        let doc = crate::html_compile::<Config>(
            "<!DOCTYPE html><body><datalist><option id=a selected><option id=b></datalist>",
        );
        let ix = snapshot(&doc, &InteractionState::default());
        assert!(ix.is_checked::<Config>(&doc, doc.node_by_named_id("a").unwrap()));
        assert!(!ix.is_checked::<Config>(&doc, doc.node_by_named_id("b").unwrap()));
    }

    /// Finding the first selected option, or the one kept when `multiple` goes, takes one pass
    /// over the options, however many are selected.
    #[test]
    fn many_selected_options_take_one_pass() {
        let html = format!(
            "<!DOCTYPE html><body><select id=s multiple>{}{}</select>",
            "<option>x".repeat(40_000),
            "<option selected>x".repeat(40_000)
        );
        let mut doc = crate::html_compile::<Config>(&html);
        let select = doc.node_by_named_id("s").unwrap();

        let start = std::time::Instant::now();
        assert!(doc.first_selected_option(select).is_some());
        doc.remove_attribute(select, "multiple");
        let elapsed = start.elapsed();
        assert!(doc.first_selected_option(select).is_some());
        // Unoptimized, a quadratic lookup takes about 6 s here and one pass about 30 ms. The
        // deadline sits far from both, so a slow or busy machine does not trip it.
        assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
    }

    /// Checks the sibling links of every node against its parent's `children`.
    fn assert_siblings_match_children(doc: &DocumentImpl<Config>) {
        for (id, node) in doc.nodes() {
            let Some(parent) = node.parent_id() else {
                assert_eq!(doc.next_sibling(id), None, "{id} has no parent");
                assert_eq!(doc.get_previous_sibling(id), None, "{id} has no parent");
                continue;
            };
            let children = doc.children(parent);
            let index = children.iter().position(|&c| c == id).unwrap();
            assert_eq!(doc.next_sibling(id), children.get(index + 1).copied(), "{id}");
            let before = index.checked_sub(1).map(|i| children[i]);
            assert_eq!(doc.get_previous_sibling(id), before, "{id}");
        }
    }

    #[test]
    fn sibling_links_follow_the_children_of_a_parsed_tree() {
        // Text before the table is foster parented in front of it, the misnested `b` goes
        // through the adoption agency, and the templates hold contents and a shadow root.
        let doc = crate::html_compile::<Config>(
            "<!DOCTYPE html><html><head><title>t</title></head><body>\
             <p>a<b>b</b>c<!--x--></p>\
             <table><tr><td>1</td></tr>foster<tr><td>2</td></tr></table>\
             <p>1<b>2<p>3</b>4</p>\
             <template><i>t</i><u>u</u></template>\
             <div><template shadowrootmode=open><span>s</span><em>e</em></template>light<s>x</s></div>\
             </body></html>",
        );
        let foster = doc
            .nodes()
            .find(|&(id, _)| doc.text_value(id) == Some("foster"))
            .unwrap()
            .0;
        assert_eq!(doc.next_sibling(foster).and_then(|n| doc.tag_name(n)), Some("table"));
        let table = doc.next_sibling(foster).unwrap();
        assert_eq!(doc.get_previous_sibling(table), Some(foster));
        let shadow = doc
            .nodes()
            .find(|(_, n)| n.type_of() == NodeType::ShadowRootNode)
            .unwrap()
            .0;
        assert_eq!(doc.children(shadow).len(), 2);
        assert_siblings_match_children(&doc);
    }

    #[test]
    fn sibling_links_follow_the_children_through_every_mutation() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let parent = element(&mut doc, "div", root);
        let other = element(&mut doc, "div", root);
        let kids: Vec<NodeId> = (0..6).map(|_| element(&mut doc, "span", parent)).collect();
        assert_siblings_match_children(&doc);

        type Step<'a> = Box<dyn Fn(&mut DocumentImpl<Config>) + 'a>;
        let steps: Vec<Step> = vec![
            // inserted first, in the middle, last, and past the end
            Box::new(|d| {
                let text = d.create_text("a", Location::default());
                d.attach_node(text, parent, Some(0)).unwrap();
            }),
            Box::new(|d| {
                let text = d.create_text("b", Location::default());
                d.attach_node(text, parent, Some(3)).unwrap();
            }),
            Box::new(|d| {
                let comment = d.create_comment("c", Location::default());
                let len = d.children(parent).len();
                d.attach_node(comment, parent, Some(len)).unwrap();
            }),
            Box::new(|d| {
                let text = d.create_text("d", Location::default());
                d.attach_node(text, parent, Some(99)).unwrap();
            }),
            // moved within the parent, forward and back, and to the end
            Box::new(|d| d.attach_node(kids[0], parent, Some(5)).unwrap()),
            Box::new(|d| d.attach_node(kids[4], parent, Some(1)).unwrap()),
            Box::new(|d| d.relocate_node(kids[1], parent)),
            // moved to another parent
            Box::new(|d| d.attach_node(kids[2], other, None).unwrap()),
            Box::new(|d| d.attach_node(kids[3], other, Some(0)).unwrap()),
            // detached first, in the middle and last
            Box::new(|d| d.detach_node(d.children(parent)[0])),
            Box::new(|d| d.detach_node(d.children(parent)[2])),
            Box::new(|d| d.detach_node(*d.children(parent).last().unwrap())),
            // deleted from the middle; its id is gone from the arena
            Box::new(|d| {
                let child = d.children(parent)[1];
                Document::remove(d, child);
                assert_eq!(d.next_sibling(child), None);
                assert_eq!(d.get_previous_sibling(child), None);
            }),
            // a deep copy, linked without `attach_node`
            Box::new(|d| {
                let copy = d.clone_node(parent);
                d.attach_node(copy, root, Some(1)).unwrap();
            }),
            // a deleted parent leaves its children without one
            Box::new(|d| Document::remove(d, other)),
        ];
        for (i, step) in steps.iter().enumerate() {
            step(&mut doc);
            assert_siblings_match_children(&doc);
            assert!(doc.children(parent).len() > 1, "step {i} left too few children to test");
        }
    }

    /// A document with one parent holding `n` text children.
    fn many_children(n: usize) -> (DocumentImpl<Config>, NodeId) {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let parent = element(&mut doc, "div", root);
        for _ in 0..n {
            let text = doc.create_text("x", Location::default());
            doc.attach_node(text, parent, None).unwrap();
        }
        (doc, parent)
    }

    /// A `nextSibling` walk over a parent's children takes one step per child.
    #[test]
    fn a_next_sibling_walk_over_many_children_is_linear() {
        const N: usize = 100_000;
        let (doc, parent) = many_children(N);

        let start = std::time::Instant::now();
        let mut count = 0;
        let mut child = doc.children(parent).first().copied();
        while let Some(current) = child {
            count += 1;
            child = doc.next_sibling(current);
        }
        let elapsed = start.elapsed();
        assert_eq!(count, N);
        // Searching the parent's children on each step takes about 10 s here in a debug build
        // and 0.9 s in release; one step per child about 3 ms. The deadline sits far from both.
        assert!(elapsed < std::time::Duration::from_millis(250), "{elapsed:?}");
    }

    /// A `previousSibling` walk from the last child takes one step per child.
    #[test]
    fn a_previous_sibling_walk_over_many_children_is_linear() {
        const N: usize = 100_000;
        let (doc, parent) = many_children(N);

        let start = std::time::Instant::now();
        let mut count = 0;
        let mut child = doc.children(parent).last().copied();
        while let Some(current) = child {
            count += 1;
            child = doc.get_previous_sibling(current);
        }
        let elapsed = start.elapsed();
        assert_eq!(count, N);
        // Searching the parent's children on each step takes about 13 s here in a debug build
        // and 1 s in release; one step per child about 3 ms. The deadline sits far from both.
        assert!(elapsed < std::time::Duration::from_millis(250), "{elapsed:?}");
    }

    #[test]
    fn a_picked_option_wins_over_the_selected_attribute() {
        let mut doc = crate::html_compile::<Config>(
            "<!DOCTYPE html><body><select id=s><option id=a disabled><option id=b selected><option id=c selected></select>",
        );
        let (select, a) = (doc.node_by_named_id("s").unwrap(), doc.node_by_named_id("a").unwrap());
        let mut state = InteractionState::default();
        state.set_selected(select, Some(a));
        assert_eq!(snapshot(&doc, &state).selected_option::<Config>(&doc, select), Some(a));

        // Dropping the pick goes back to the last selected option.
        doc.delete_node_by_id(a);
        let c = doc.node_by_named_id("c").unwrap();
        assert_eq!(snapshot(&doc, &state).selected_option::<Config>(&doc, select), Some(c));
    }

    /// Change `node`'s `id` attribute the way a DOM `setAttribute` / `removeAttribute` does.
    fn set_id(doc: &mut DocumentImpl<Config>, node: NodeId, id: Option<&str>) {
        match id {
            Some(id) => doc.set_attribute(node, "id", id),
            None => doc.remove_attribute(node, "id"),
        }
    }

    #[test]
    fn renaming_an_id_releases_the_old_one() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let a = element_with_id(&mut doc, "div", root, Some("first"));
        assert_eq!(doc.node_by_named_id("first"), Some(a));

        set_id(&mut doc, a, Some("second"));
        assert_eq!(doc.node_by_named_id("second"), Some(a));
        assert_eq!(doc.node_by_named_id("first"), None, "the old id stops resolving");

        // ...and another node can now claim the name the first one gave up.
        let b = element_with_id(&mut doc, "div", root, Some("first"));
        assert_eq!(doc.node_by_named_id("first"), Some(b));
    }

    #[test]
    fn an_empty_or_removed_id_unregisters_the_node() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();

        let a = element_with_id(&mut doc, "div", root, Some("keep"));
        set_id(&mut doc, a, Some(""));
        assert_eq!(doc.node_by_named_id("keep"), None);
        assert_eq!(doc.node_by_named_id(""), None);

        let b = element_with_id(&mut doc, "div", root, Some("gone"));
        set_id(&mut doc, b, None);
        assert_eq!(doc.node_by_named_id("gone"), None);
    }

    #[test]
    fn an_id_with_whitespace_is_found_as_written() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();

        let a = element_with_id(&mut doc, "div", root, Some("has space"));
        assert_eq!(doc.node_by_named_id("has space"), Some(a));
        assert_eq!(doc.node_by_named_id("has"), None);

        let b = element_with_id(&mut doc, "div", root, Some(" padded "));
        assert_eq!(doc.node_by_named_id(" padded "), Some(b));
        assert_eq!(doc.node_by_named_id("padded"), None, "no trimming");
    }

    /// The contents fragment of a `<template>` made under `parent`.
    fn template(doc: &mut DocumentImpl<Config>, parent: NodeId) -> NodeId {
        let node = detached_element(doc, "template", None);
        doc.attach_node(node, parent, None).unwrap();
        doc.template_contents(node).expect("a template is made with contents")
    }

    #[test]
    fn a_templates_own_children_are_in_the_document_and_its_contents_are_not() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let tpl = element_with_id(&mut doc, "template", root, Some("tpl"));
        let contents = doc.template_contents(tpl).unwrap();
        let child = element_with_id(&mut doc, "div", tpl, Some("child"));
        let inside = element_with_id(&mut doc, "div", contents, Some("inside"));
        element_with_id(&mut doc, "span", inside, Some("deeper"));

        assert_eq!(doc.node_by_named_id("tpl"), Some(tpl));
        assert_eq!(
            doc.node_by_named_id("child"),
            Some(child),
            "a child appended to the template"
        );
        assert_eq!(doc.node_by_named_id("inside"), None);
        assert_eq!(doc.node_by_named_id("deeper"), None);
        assert_eq!(doc.parent(contents), None, "the contents hang off no tree");
        assert_eq!(doc.owner_document(contents), doc.template_contents_owner(root));
        assert_eq!(doc.owner_document(inside), doc.template_contents_owner(root));
    }

    #[test]
    fn moving_a_node_out_of_template_contents_makes_its_id_findable() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let contents = template(&mut doc, root);
        let span = element_with_id(&mut doc, "span", contents, Some("moved"));
        assert_eq!(doc.node_by_named_id("moved"), None);

        doc.relocate_node(span, root);
        assert_eq!(doc.node_by_named_id("moved"), Some(span));
        assert_eq!(doc.owner_document(span), root);

        doc.relocate_node(span, contents);
        assert_eq!(doc.node_by_named_id("moved"), None, "and back into the template");
        assert_eq!(doc.owner_document(span), doc.template_contents_owner(root));
    }

    #[test]
    fn attaching_a_subtree_leaves_its_template_contents_out() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let wrapper = detached_element(&mut doc, "div", Some("wrapper"));
        let tpl = template(&mut doc, wrapper);
        element_with_id(&mut doc, "span", tpl, Some("inside"));

        doc.attach_node(wrapper, root, None).unwrap();
        assert_eq!(doc.node_by_named_id("wrapper"), Some(wrapper));
        assert_eq!(doc.node_by_named_id("inside"), None);
    }

    #[test]
    fn nothing_below_a_deleted_root_gets_an_id() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let child = element(&mut doc, "div", root);

        doc.delete_node_by_id(root);
        set_id(&mut doc, child, Some("new"));
        assert_eq!(doc.node_by_named_id("new"), None);
    }

    #[test]
    fn setting_an_id_again_keeps_documents_equal() {
        let build = || {
            let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
            let root = doc.root();
            let a = element_with_id(&mut doc, "div", root, Some("shared"));
            element_with_id(&mut doc, "div", root, Some("shared"));
            (doc, a)
        };
        let (mut one, a) = build();
        let (other, _) = build();

        set_id(&mut one, a, Some("shared"));
        assert_eq!(one.node_by_named_id("shared"), Some(a));
        assert_eq!(one, other);
    }

    #[test]
    fn deleting_a_node_unregisters_its_named_id() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let div = element_with_id(&mut doc, "div", root, Some("gone"));
        assert_eq!(doc.node_by_named_id("gone"), Some(div));

        doc.delete_node_by_id(div);
        assert_eq!(
            doc.node_by_named_id("gone"),
            None,
            "a deleted node is not resolvable by id"
        );

        // The id is free again for a replacement node.
        let replacement = element_with_id(&mut doc, "div", root, Some("gone"));
        assert_eq!(doc.node_by_named_id("gone"), Some(replacement));
    }

    #[test]
    fn child_changes_leave_the_parent_id_alone() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let parent = element_with_id(&mut doc, "div", root, Some("parent"));

        let a = element_with_id(&mut doc, "span", parent, None);
        let b = element_with_id(&mut doc, "span", parent, Some("child"));
        doc.detach_node(a);
        doc.delete_node_by_id(b);

        assert_eq!(doc.node_by_named_id("parent"), Some(parent));
        assert_eq!(doc.node_by_named_id("child"), None);
    }

    #[test]
    fn an_id_with_a_lone_surrogate_is_found_by_its_code_units() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let lone = DomString::from_utf16(&[0x69, 0xD800]);
        let replaced = DomString::from("i\u{FFFD}");
        let div = element_with_id(&mut doc, "div", root, None);
        let p = element_with_id(&mut doc, "p", root, Some("i\u{FFFD}"));

        doc.set_attribute(div, "id", lone.clone());
        assert_eq!(doc.node_by_dom_id_in(root, &lone), Some(div));
        assert_eq!(doc.node_by_dom_id_in(root, &replaced), Some(p), "U+FFFD is its own id");
        assert_eq!(doc.node_by_named_id("i\u{FFFD}"), Some(p));

        doc.set_attribute(div, "id", "plain");
        assert_eq!(doc.node_by_dom_id_in(root, &lone), None, "a renamed id stops resolving");

        // past the pairwise limit the lookup walks the tree, comparing code units there too
        let holders: Vec<NodeId> = (0..=PAIRWISE_HOLDER_LIMIT)
            .map(|_| {
                let e = element_with_id(&mut doc, "span", root, None);
                doc.set_attribute(e, "id", lone.clone());
                e
            })
            .collect();
        assert_eq!(doc.node_by_dom_id_in(root, &lone), Some(holders[0]));
        assert_eq!(doc.node_by_dom_id_in(root, &replaced), Some(p));
    }

    #[test]
    fn set_and_remove_attribute_keep_the_named_ids_current() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let div = element_with_id(&mut doc, "div", root, Some("old"));

        doc.set_attribute(div, "id", "new");
        assert_eq!(doc.node_by_named_id("old"), None, "a renamed id stops resolving");
        assert_eq!(doc.node_by_named_id("new"), Some(div));

        doc.remove_attribute(div, "id");
        assert_eq!(doc.node_by_named_id("new"), None, "a removed id stops resolving");

        // A child change does not bring a stale id back, and the name is free again.
        element_with_id(&mut doc, "span", div, None);
        assert_eq!(doc.node_by_named_id("new"), None);
        let other = element_with_id(&mut doc, "div", root, Some("old"));
        assert_eq!(doc.node_by_named_id("old"), Some(other));
    }

    #[test]
    fn an_element_outside_the_document_is_not_found_by_id() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let div = detached_element(&mut doc, "div", Some("x"));
        assert_eq!(doc.node_by_named_id("x"), None);

        doc.set_attribute(div, "id", "y");
        assert_eq!(doc.node_by_named_id("y"), None);

        doc.attach_node(div, root, None).unwrap();
        assert_eq!(doc.node_by_named_id("y"), Some(div));
    }

    #[test]
    fn detaching_a_subtree_drops_the_ids_below_it() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let parent = element_with_id(&mut doc, "div", root, Some("parent"));
        let child = element_with_id(&mut doc, "span", parent, Some("child"));

        doc.detach_node(parent);
        assert_eq!(doc.node_by_named_id("parent"), None);
        assert_eq!(doc.node_by_named_id("child"), None);

        doc.attach_node(parent, root, None).unwrap();
        assert_eq!(doc.node_by_named_id("parent"), Some(parent));
        assert_eq!(doc.node_by_named_id("child"), Some(child));
    }

    #[test]
    fn deleting_a_node_drops_the_ids_below_it() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let parent = element_with_id(&mut doc, "div", root, None);
        element_with_id(&mut doc, "span", parent, Some("child"));

        doc.delete_node_by_id(parent);
        assert_eq!(doc.node_by_named_id("child"), None);
    }

    #[test]
    fn removing_a_node_drops_the_ids_of_its_whole_subtree() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let div = element_with_id(&mut doc, "div", root, Some("outer"));
        let p = element(&mut doc, "p", div);
        let span = element_with_id(&mut doc, "span", p, Some("inner"));

        Document::remove(&mut doc, div);
        assert_eq!(doc.node_by_named_id("outer"), None);
        assert_eq!(doc.node_by_named_id("inner"), None);
        assert!(doc.node_by_id(div).is_none());

        // The rest of the subtree is kept, as a detached tree rooted at `p`.
        assert_eq!(doc.parent(p), None);
        assert_eq!(doc.tree_root(span), p);
        assert_eq!(doc.node_by_named_id_in(p, "inner"), Some(span));
    }

    #[test]
    fn ids_inside_a_shadow_tree_are_not_found_from_the_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let host = element_with_id(&mut doc, "div", root, None);
        let shadow = doc
            .attach_shadow_root(host, ShadowRootInit::new(ShadowRootMode::Open), Location::default())
            .expect("div can host a shadow root");
        element_with_id(&mut doc, "span", shadow, Some("inside"));
        assert_eq!(doc.node_by_named_id("inside"), None);
    }

    #[test]
    fn a_duplicate_id_falls_back_to_the_next_holder() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let a = element_with_id(&mut doc, "div", root, Some("shared"));
        let b = element_with_id(&mut doc, "div", root, Some("shared"));
        assert_eq!(doc.node_by_named_id("shared"), Some(a));

        doc.remove_attribute(a, "id");
        assert_eq!(doc.node_by_named_id("shared"), Some(b), "after removing a's id");

        doc.set_attribute(a, "id", "shared");
        assert_eq!(doc.node_by_named_id("shared"), Some(a), "a comes first again");

        doc.set_attribute(a, "id", "other");
        assert_eq!(doc.node_by_named_id("shared"), Some(b), "after renaming a");

        doc.set_attribute(a, "id", "shared");
        doc.delete_node_by_id(a);
        assert_eq!(doc.node_by_named_id("shared"), Some(b), "after deleting a");
    }

    #[test]
    fn a_duplicate_id_resolves_in_tree_order() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();

        // Registered second, but inserted before the first holder.
        let later = element_with_id(&mut doc, "div", root, Some("dup"));
        let earlier = detached_element(&mut doc, "div", Some("dup"));
        doc.attach_node(earlier, root, Some(0)).unwrap();
        assert_eq!(doc.node_by_named_id("dup"), Some(earlier));
        assert_ne!(later, earlier);

        // An ancestor comes before its descendants.
        let outer = element_with_id(&mut doc, "div", root, None);
        element_with_id(&mut doc, "span", outer, Some("nest"));
        doc.set_attribute(outer, "id", "nest");
        assert_eq!(doc.node_by_named_id("nest"), Some(outer));
    }

    #[test]
    fn a_duplicate_id_resolves_by_position_at_any_depth() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let first_branch = element_with_id(&mut doc, "div", root, None);
        let second_branch = element_with_id(&mut doc, "div", root, None);
        let shallow = element_with_id(&mut doc, "p", second_branch, Some("dup"));
        let mid = element_with_id(&mut doc, "div", first_branch, None);
        let deep = element_with_id(&mut doc, "span", mid, Some("dup"));
        assert_eq!(
            doc.node_by_named_id("dup"),
            Some(deep),
            "an earlier branch wins over depth"
        );

        doc.detach_node(second_branch);
        doc.attach_node(second_branch, root, Some(0)).unwrap();
        assert_eq!(
            doc.node_by_named_id("dup"),
            Some(shallow),
            "after moving its branch first"
        );
    }

    #[test]
    fn many_holders_of_one_id_resolve_to_the_first() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let parent = element_with_id(&mut doc, "div", root, None);
        // Each new holder goes in front, so the last one created is first in tree order.
        let mut front = None;
        for _ in 0..50 {
            let e = detached_element(&mut doc, "p", Some("many"));
            doc.attach_node(e, parent, Some(0)).unwrap();
            front = Some(e);
        }
        assert_eq!(doc.node_by_named_id("many"), front);

        let front = front.expect("holder");
        doc.delete_node_by_id(front);
        let next = doc.node_by_id(parent).expect("parent").children[0];
        assert_eq!(doc.node_by_named_id("many"), Some(next), "after deleting the first");

        // An ancestor of every holder takes over.
        doc.set_attribute(parent, "id", "many");
        assert_eq!(doc.node_by_named_id("many"), Some(parent));
    }

    fn shadow_root_of(doc: &mut DocumentImpl<Config>, host: NodeId) -> NodeId {
        doc.attach_shadow_root(host, ShadowRootInit::new(ShadowRootMode::Open), Location::default())
            .expect("div can host a shadow root")
    }

    /// Moving a subtree with duplicate ids within the document, out of it, into a shadow tree
    /// and back keeps every holder registered once, under the tree it is in.
    #[test]
    fn moving_a_subtree_with_duplicate_ids_keeps_them_current() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let first = element_with_id(&mut doc, "div", root, Some("dup"));
        let box_ = element_with_id(&mut doc, "div", root, None);
        let inner = element_with_id(&mut doc, "p", box_, Some("dup"));
        let deeper = element_with_id(&mut doc, "span", inner, Some("other"));
        let registered = |doc: &DocumentImpl<Config>| {
            let mut v: Vec<_> = doc
                .named_ids_by_node
                .iter()
                .map(|(n, (r, id))| (n.as_usize(), r.as_usize(), id.lossy().to_owned()))
                .collect();
            v.sort();
            v
        };

        // Within the document: before the first holder, then back after it.
        doc.attach_node(box_, root, Some(0)).unwrap();
        assert_eq!(doc.node_by_named_id("dup"), Some(inner));
        assert_eq!(doc.node_by_named_id("other"), Some(deeper));
        doc.attach_node(box_, root, None).unwrap();
        assert_eq!(doc.node_by_named_id("dup"), Some(first));
        let in_document = registered(&doc);
        assert_eq!(in_document.len(), 3);

        // Out of the document: only the first holder is left.
        doc.detach_node(box_);
        assert_eq!(doc.node_by_named_id("dup"), Some(first));
        assert_eq!(doc.node_by_named_id("other"), None);
        assert_eq!(
            registered(&doc),
            [(first.as_usize(), root.as_usize(), "dup".to_string())]
        );

        // Into a shadow tree, then back into the document.
        let host = element_with_id(&mut doc, "div", root, None);
        let shadow = shadow_root_of(&mut doc, host);
        doc.attach_node(box_, shadow, None).unwrap();
        assert_eq!(doc.node_by_named_id_in(shadow, "dup"), Some(inner));
        assert_eq!(doc.node_by_named_id_in(shadow, "other"), Some(deeper));
        assert_eq!(doc.node_by_named_id("other"), None);
        doc.attach_node(box_, root, None).unwrap();
        assert_eq!(doc.node_by_named_id_in(shadow, "dup"), None);
        assert_eq!(doc.node_by_named_id("other"), Some(deeper));
        assert_eq!(registered(&doc), in_document);
        assert!(!doc.named_id_elements.contains_key(&shadow));
    }

    #[test]
    fn ids_resolve_in_their_own_tree() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let outer = element_with_id(&mut doc, "div", root, Some("x"));
        let host = element_with_id(&mut doc, "div", root, Some("host"));
        let shadow = shadow_root_of(&mut doc, host);
        let inner = element_with_id(&mut doc, "span", shadow, Some("x"));

        assert_eq!(doc.tree_root(outer), root);
        assert_eq!(doc.tree_root(inner), shadow);
        assert_eq!(doc.node_by_named_id_in(root, "x"), Some(outer));
        assert_eq!(doc.node_by_named_id_in(shadow, "x"), Some(inner));
        assert_eq!(
            doc.node_by_named_id_in(shadow, "host"),
            None,
            "the document's ids stay out"
        );

        doc.set_attribute(inner, "id", "y");
        assert_eq!(doc.node_by_named_id_in(shadow, "x"), None);
        assert_eq!(doc.node_by_named_id_in(shadow, "y"), Some(inner));
        assert_eq!(doc.node_by_named_id("y"), None);
    }

    #[test]
    fn a_nested_shadow_tree_has_its_own_ids() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let host = element_with_id(&mut doc, "div", root, None);
        let outer = shadow_root_of(&mut doc, host);
        let inner_host = element_with_id(&mut doc, "div", outer, Some("a"));
        let inner = shadow_root_of(&mut doc, inner_host);
        let b = element_with_id(&mut doc, "span", inner, Some("b"));

        assert_eq!(doc.node_by_named_id_in(outer, "a"), Some(inner_host));
        assert_eq!(doc.node_by_named_id_in(outer, "b"), None);
        assert_eq!(doc.node_by_named_id_in(inner, "b"), Some(b));
        assert_eq!(doc.node_by_named_id_in(inner, "a"), None);
    }

    #[test]
    fn moving_a_host_keeps_its_shadow_ids() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let host = element_with_id(&mut doc, "div", root, None);
        let shadow = shadow_root_of(&mut doc, host);
        let inner = element_with_id(&mut doc, "span", shadow, Some("x"));

        doc.detach_node(host);
        assert_eq!(doc.node_by_named_id_in(shadow, "x"), Some(inner));
        doc.attach_node(host, root, None).unwrap();
        assert_eq!(doc.node_by_named_id_in(shadow, "x"), Some(inner));
    }

    #[test]
    fn a_shadow_tree_moved_out_and_back_is_registered_again() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let host = element_with_id(&mut doc, "div", root, None);
        let shadow = shadow_root_of(&mut doc, host);
        let parent = element_with_id(&mut doc, "div", shadow, None);
        let child = element_with_id(&mut doc, "span", parent, Some("c"));

        doc.detach_node(parent);
        assert_eq!(doc.node_by_named_id_in(shadow, "c"), None);
        doc.attach_node(parent, root, None).unwrap();
        assert_eq!(doc.node_by_named_id("c"), Some(child), "now in the document tree");
        doc.detach_node(parent);
        doc.attach_node(parent, shadow, None).unwrap();
        assert_eq!(doc.node_by_named_id_in(shadow, "c"), Some(child));
        assert_eq!(doc.node_by_named_id("c"), None);
    }

    #[test]
    fn deleting_the_host_drops_its_shadow_ids() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let host = element_with_id(&mut doc, "div", root, None);
        let shadow = shadow_root_of(&mut doc, host);
        let inner = element_with_id(&mut doc, "span", shadow, Some("x"));

        doc.delete_node_by_id(host);
        assert!(!doc.named_id_elements.contains_key(&shadow));
        assert!(!doc.named_ids_by_node.contains_key(&inner));
    }

    #[test]
    fn a_detached_subtree_is_searched_in_place() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let top = detached_element(&mut doc, "div", Some("top"));
        let first = detached_element(&mut doc, "span", Some("dup"));
        let second = detached_element(&mut doc, "span", Some("dup"));
        doc.attach_node(first, top, None).unwrap();
        doc.attach_node(second, top, None).unwrap();

        assert_eq!(doc.tree_root(second), top);
        assert_eq!(doc.node_by_named_id_in(top, "top"), Some(top));
        assert_eq!(doc.node_by_named_id_in(top, "dup"), Some(first));
        assert_eq!(doc.node_by_named_id_in(top, ""), None);
        assert_eq!(doc.node_by_named_id("dup"), None);
    }

    #[test]
    fn re_adding_a_duplicate_id_keeps_documents_equal() {
        let build = || {
            let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
            let root = doc.root();
            let a = element_with_id(&mut doc, "div", root, Some("x"));
            element_with_id(&mut doc, "div", root, Some("x"));
            (doc, a)
        };
        let (plain, _) = build();
        let (mut touched, a) = build();
        touched.set_attribute(a, "id", "y");
        touched.set_attribute(a, "id", "x");
        assert!(plain == touched);
        assert_eq!(touched.node_by_named_id("x"), Some(a));
    }

    #[test]
    fn a_subtree_left_by_a_delete_is_its_own_tree() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let parent = element_with_id(&mut doc, "div", root, None);
        let kept = element_with_id(&mut doc, "div", parent, None);
        let input = element_with_id(&mut doc, "input", kept, Some("c"));

        let host = element_with_id(&mut doc, "div", root, None);
        let shadow = shadow_root_of(&mut doc, host);
        let inner = element_with_id(&mut doc, "div", shadow, None);
        let inner_input = element_with_id(&mut doc, "input", inner, Some("d"));

        doc.delete_node_by_id(parent);
        doc.delete_node_by_id(host);
        assert_eq!(doc.tree_root(input), kept);
        assert_eq!(doc.node_by_named_id_in(kept, "c"), Some(input));
        assert_eq!(doc.tree_root(inner_input), inner);
        assert_eq!(doc.node_by_named_id_in(inner, "d"), Some(inner_input));
        assert_eq!(doc.node_by_named_id("c"), None);
    }

    #[test]
    fn a_host_cannot_move_into_its_own_shadow_tree() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let host = element_with_id(&mut doc, "div", root, None);
        let shadow = shadow_root_of(&mut doc, host);
        let inner = element_with_id(&mut doc, "div", shadow, None);

        assert_eq!(doc.attach_node(host, shadow, None), Err(AttachError::Cycle));
        doc.relocate_node(host, inner);
        Document::relocate_node(&mut doc, host, inner);
        assert_eq!(doc.parent(host), Some(root), "the host stays where it was");
        assert!(doc.children(shadow) == [inner]);
        assert!(doc.children(inner).is_empty());
    }

    #[test]
    fn a_node_cannot_move_into_its_own_subtree() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let outer = element_with_id(&mut doc, "div", root, None);
        let inner = element_with_id(&mut doc, "div", outer, None);

        doc.relocate_node(outer, inner);
        assert_eq!(doc.parent(outer), Some(root), "not left detached");
        assert_eq!(doc.attach_node(outer, outer, None), Err(AttachError::Cycle));
        assert!(doc.children(outer) == [inner]);
    }

    #[test]
    fn relocating_a_node_to_its_own_parent_moves_it_to_the_end() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let a = element(&mut doc, "div", root);
        let b = element(&mut doc, "div", root);

        doc.relocate_node(a, root);
        assert!(doc.children(root) == [b, a], "inherent");

        Document::relocate_node(&mut doc, b, root);
        assert!(doc.children(root) == [a, b], "through the trait");
    }

    #[test]
    fn attaching_an_attached_node_moves_it() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let a = element_with_id(&mut doc, "div", root, None);
        let b = element_with_id(&mut doc, "div", root, None);
        let x = element_with_id(&mut doc, "div", a, None);

        doc.attach_node(x, b, None).unwrap();
        assert!(doc.children(a).is_empty(), "x left its old parent");
        assert!(doc.children(b) == [x]);
        assert_eq!(doc.parent(x), Some(b));

        // With x in both child lists this closed a cycle a -> x -> a.
        doc.attach_node(a, x, None).unwrap();
        assert_eq!(doc.parent(a), Some(x));
        assert!(doc.children(root) == [b]);
    }

    #[test]
    fn a_move_to_a_deleted_parent_leaves_the_tree_alone() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let a = element_with_id(&mut doc, "div", root, None);
        let x = element_with_id(&mut doc, "div", a, Some("x"));
        let gone = element_with_id(&mut doc, "div", root, None);
        doc.delete_node_by_id(gone);

        assert_eq!(doc.attach_node(x, gone, None), Err(AttachError::MissingNode));
        doc.relocate_node(x, gone);
        Document::relocate_node(&mut doc, x, gone);
        assert_eq!(doc.parent(x), Some(a));
        assert!(doc.children(a) == [x]);
        assert_eq!(doc.node_by_named_id("x"), Some(x));
    }

    #[test]
    fn a_deleted_node_is_not_attached() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let kept = element_with_id(&mut doc, "div", root, None);
        let gone = element_with_id(&mut doc, "div", root, None);
        doc.delete_node_by_id(gone);

        assert_eq!(doc.attach_node(gone, root, None), Err(AttachError::MissingNode));
        assert_eq!(
            Document::attach(&mut doc, gone, root, Some(0)),
            Err(AttachError::MissingNode)
        );
        assert!(doc.children(root) == [kept], "no child slot for a node that is gone");
    }

    #[test]
    fn a_refused_attach_says_why_and_changes_nothing() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let outer = element_with_id(&mut doc, "div", root, None);
        let inner = element_with_id(&mut doc, "div", outer, None);
        let host = element_with_id(&mut doc, "div", root, None);
        let shadow = shadow_root_of(&mut doc, host);

        assert_eq!(doc.attach_node(outer, inner, None), Err(AttachError::Cycle));
        assert_eq!(doc.attach_node(shadow, outer, None), Err(AttachError::ShadowRoot));
        assert_eq!(Document::attach(&mut doc, outer, outer, None), Err(AttachError::Cycle));
        assert!(doc.children(root) == [outer, host]);
        assert!(doc.children(outer) == [inner]);
        assert_eq!(doc.parent(shadow), None);

        assert_eq!(Document::attach(&mut doc, inner, host, Some(0)), Ok(()));
        assert_eq!(doc.parent(inner), Some(host));
    }

    #[test]
    fn a_shadow_tree_keeps_ids_as_written_and_leaves_template_contents_out() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let host = element_with_id(&mut doc, "div", root, None);
        let shadow = shadow_root_of(&mut doc, host);

        let spaced = element_with_id(&mut doc, "span", shadow, Some("has space"));
        assert_eq!(doc.node_by_named_id_in(shadow, "has space"), Some(spaced));

        let tpl = template(&mut doc, shadow);
        element_with_id(&mut doc, "span", tpl, Some("inside"));
        assert_eq!(doc.node_by_named_id_in(shadow, "inside"), None);

        let later = element_with_id(&mut doc, "p", shadow, Some("dup"));
        let earlier = detached_element(&mut doc, "p", Some("dup"));
        doc.attach_node(earlier, shadow, Some(0)).unwrap();
        assert_eq!(doc.node_by_named_id_in(shadow, "dup"), Some(earlier));
        assert_ne!(later, earlier);
    }

    /// Text nodes are about half of a document, and every arena slot is as large as the
    /// largest node payload, so element and doctype data must not sit in the slot itself.
    #[test]
    fn a_node_slot_is_not_sized_for_an_element() {
        assert!(
            size_of::<NodeDataTypeInternal>() <= size_of::<crate::node::data::text::TextData>() + size_of::<usize>(),
            "node payload is {} bytes, a text node needs {}",
            size_of::<NodeDataTypeInternal>(),
            size_of::<crate::node::data::text::TextData>()
        );
    }

    /// The slot vector doubles as the parser adds nodes; the finished document gives the rest
    /// back. 600 paragraphs is ~1,200 nodes, well past 1,024 and short of 2,048.
    #[test]
    fn a_parsed_document_keeps_no_spare_arena_slots() {
        let doc = crate::html_compile::<Config>(&"<p>x</p>".repeat(600));
        assert!(doc.arena.slot_count() > 1024);
        assert_eq!(doc.arena.slot_capacity(), doc.arena.slot_count());
    }

    /// The tokenizer collects attributes in one buffer and hands each element a list sized to
    /// fit, also after a tag with more attributes, a duplicate, or an end tag that had some. So
    /// does the foreign content step that renames SVG and MathML attributes.
    #[test]
    fn a_parsed_element_keeps_no_spare_attribute_room() {
        use gosub_shared::memory::{HeapSize, Walk};
        let many: String = (0..20).map(|i| format!(" m{i}=v")).collect();
        let html =
            format!("<p id=a1>x</p><p{many}>x</p><p id=a2 class=c>x</p></p x=y><p id=a3 id=dup title=t data-x>x</p><svg viewbox=v></svg>");
        let doc = crate::html_compile::<Config>(&html);
        let mut lists = Vec::new();
        for (_, node) in doc.arena.nodes() {
            let Some(data) = node.get_element_data() else { continue };
            let attrs = data.attributes();
            if attrs.is_empty() || attrs.len() > 3 {
                continue;
            }
            let mut strings = Walk::new();
            for (name, value) in attrs.iter_dom() {
                name.heap_size(&mut strings);
                value.heap_size(&mut strings);
            }
            let strings = strings.owned();
            let mut walk = Walk::new();
            attrs.heap_size(&mut walk);
            lists.push((attrs.len(), walk.owned() - strings));
        }
        let entry = size_of::<(DomString, DomString)>();
        assert_eq!(lists, [(1, entry), (2, 2 * entry), (3, 3 * entry), (1, entry)]);
    }

    #[test]
    fn setting_a_comment_value_changes_only_comments() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let comment = doc.create_comment("old", Location::default());
        doc.attach_node(comment, root, None).unwrap();
        let text = doc.create_text("text", Location::default());
        doc.attach_node(text, root, None).unwrap();

        doc.set_comment_value(comment, "new");
        assert_eq!(doc.comment_value(comment), Some("new"));

        doc.set_comment_value(text, "not a comment");
        assert_eq!(doc.text_value(text), Some("text"));
        assert_eq!(doc.comment_value(text), None);
    }

    #[test]
    fn character_data_and_attribute_values_keep_lone_surrogates() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let lone = DomString::from_utf16(&[0x61, 0xD800]);
        let text = doc.create_text(lone.clone(), Location::default());
        let comment = doc.create_comment(lone.clone(), Location::default());
        let p = doc.create_element("p", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
        for node in [text, comment, p] {
            doc.attach_node(node, root, None).unwrap();
        }
        doc.set_attribute(p, "class", lone.clone());

        assert_eq!(doc.text_data(text), Some(&lone));
        assert_eq!(doc.text_value(text), Some("a\u{fffd}"));
        assert_eq!(doc.comment_data(comment), Some(&lone));
        assert_eq!(doc.comment_value(comment), Some("a\u{fffd}"));
        assert_eq!(doc.attributes(p).and_then(|a| a.get_dom("class")), Some(&lone));
        assert_eq!(doc.attribute(p, "class"), Some("a\u{fffd}"));
        let classes: Vec<&str> = doc
            .arena
            .node_ref(p)
            .unwrap()
            .get_element_data()
            .unwrap()
            .classlist()
            .iter()
            .collect();
        assert_eq!(classes, ["a\u{fffd}"]);

        assert!(doc.append_text_value(text, "b"));
        assert_eq!(
            doc.text_data(text).map(DomString::to_utf16),
            Some(vec![0x61, 0xD800, 0x62])
        );
        let low = DomString::from_utf16(&[0xDC00]);
        doc.set_text_value(text, low.clone());
        doc.set_comment_value(comment, low.clone());
        assert_eq!(doc.text_data(text), Some(&low));
        assert_eq!(doc.comment_data(comment), Some(&low));
        assert_eq!(doc.text_data(comment), None);
        assert_eq!(doc.comment_data(text), None);
    }

    #[test]
    fn every_tree_attribute_and_quirks_change_counts() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let p = doc.create_element("p", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
        let text = doc.create_text("t", Location::default());
        let mut last = doc.changes();
        let mut changed = |doc: &DocumentImpl<Config>, what: &str| {
            assert_ne!(doc.changes(), last, "{what}");
            last = doc.changes();
        };
        doc.attach_node(p, root, None).unwrap();
        changed(&doc, "attach");
        doc.attach_node(text, p, None).unwrap();
        changed(&doc, "attach text");
        doc.set_attribute(p, "class", "a");
        changed(&doc, "set attribute");
        doc.add_class(p, "b");
        changed(&doc, "add class");
        doc.remove_attribute(p, "class");
        changed(&doc, "remove attribute");
        doc.set_quirks_mode(QuirksMode::Quirks);
        changed(&doc, "quirks mode");
        doc.detach_node(text);
        changed(&doc, "detach");
        doc.relocate_node(p, root);
        changed(&doc, "relocate");
        doc.delete_node_by_id(text);
        changed(&doc, "delete");
        doc.clone_node(p);
        changed(&doc, "clone");
        let template = doc.create_element("template", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
        let fragment = doc.create_document_fragment(Location::default());
        Document::set_template_contents(&mut doc, template, fragment);
        changed(&doc, "template contents");
        doc.attach_shadow_root(p, ShadowRootInit::new(ShadowRootMode::Open), Location::default())
            .expect("a p takes a shadow root");
        changed(&doc, "shadow root");
        doc.node_by_id_mut(p);
        changed(&doc, "node by id mut");

        let before = doc.changes();
        let text = doc.create_text("t", Location::default());
        doc.set_text_value(text, "u");
        assert_eq!(
            doc.changes(),
            before,
            "making a node or changing text is no tree change"
        );
    }

    #[test]
    fn a_change_counts_as_tree_or_class_only_when_it_is_one() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let p = doc.create_element("p", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
        let counts = |doc: &DocumentImpl<Config>| (doc.tree_changes(), doc.class_changes());
        let mut last = counts(&doc);
        let mut step = |doc: &DocumentImpl<Config>, tree: bool, class: bool, what: &str| {
            let now = counts(doc);
            assert_eq!(now.0 != last.0, tree, "{what}: tree");
            assert_eq!(now.1 != last.1, class, "{what}: class");
            last = now;
        };
        doc.attach_node(p, root, None).unwrap();
        step(&doc, true, false, "attach");
        doc.set_attribute(p, "data-x", "1");
        step(&doc, false, false, "other attribute");
        doc.remove_attribute(p, "data-x");
        step(&doc, false, false, "remove other attribute");
        doc.set_attribute(p, "id", "a");
        step(&doc, false, false, "id");
        doc.set_attribute(p, "class", "a");
        step(&doc, false, true, "class");
        doc.add_class(p, "b");
        step(&doc, false, true, "add class");
        doc.remove_attribute(p, "class");
        step(&doc, false, true, "remove class");
        doc.set_quirks_mode(QuirksMode::Quirks);
        step(&doc, false, true, "quirks mode");
        doc.clone_node(p);
        step(&doc, true, false, "clone");
        doc.detach_node(p);
        step(&doc, true, false, "detach");
        doc.relocate_node(p, root);
        step(&doc, true, false, "relocate");
        doc.node_by_id_mut(p);
        step(&doc, true, true, "node by id mut");
        let template = doc.create_element("template", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
        Document::set_template_contents(&mut doc, template, template);
        step(&doc, true, false, "template contents");
        doc.attach_shadow_root(p, ShadowRootInit::new(ShadowRootMode::Open), Location::default())
            .expect("a p takes a shadow root");
        step(&doc, true, false, "shadow root");
        let text = doc.create_text("t", Location::default());
        doc.set_text_value(text, "u");
        step(&doc, false, false, "new text");
        doc.delete_node_by_id(text);
        step(&doc, true, false, "delete");
    }

    #[test]
    fn pins_count() {
        let mut doc: DocumentImpl<Config> = Document::new(DocumentType::HTML, None);
        let text = doc.create_text("t", Location::default());
        assert!(!doc.is_pinned(text));
        doc.pin(text);
        doc.pin(text);
        doc.unpin(text);
        assert!(doc.is_pinned(text), "one unpin undid two pins");
        let released = doc.pins_released();
        doc.unpin(text);
        assert!(!doc.is_pinned(text));
        assert_eq!(doc.pins_released(), released + 1);
        // an unpin without a pin does nothing
        doc.unpin(text);
        assert_eq!(doc.pins_released(), released + 1);
        doc.pin(text);
        assert!(doc.is_pinned(text));
    }

    #[test]
    fn free_tree_deletes_a_detached_tree_and_what_indexes_it() {
        let mut doc: DocumentImpl<Config> = Document::new(DocumentType::HTML, None);
        let root = doc.root();
        let element = |doc: &mut DocumentImpl<Config>, name: &str, attribute: Option<(&str, &str)>| {
            let mut attributes = Attributes::new();
            if let Some((key, value)) = attribute {
                attributes.insert(key.to_owned(), value.to_owned());
            }
            doc.create_element(name, Some(HTML_NAMESPACE), attributes, Location::default())
        };
        let div = element(&mut doc, "div", None);
        // a select with one option, selected
        let select = element(&mut doc, "select", None);
        let option = element(&mut doc, "option", None);
        doc.attach_node(select, div, None).expect("a select goes in a div");
        doc.attach_node(option, select, None)
            .expect("an option goes in a select");
        // a select whose options are all disabled
        let empty = element(&mut doc, "select", None);
        let disabled = element(&mut doc, "option", Some(("disabled", "")));
        doc.attach_node(empty, div, None).expect("a select goes in a div");
        doc.attach_node(disabled, empty, None)
            .expect("an option goes in a select");
        // an id in a shadow tree, registered under its shadow root
        let shadow = doc
            .attach_shadow_root(div, ShadowRootInit::new(ShadowRootMode::Open), Location::default())
            .expect("a div takes a shadow root");
        let named = element(&mut doc, "p", Some(("id", "named")));
        doc.attach_node(named, shadow, None).expect("a p goes in a shadow root");
        doc.attach_node(div, root, None).expect("a div goes in the document");
        assert!(!doc.free_tree(div), "an attached tree was freed");
        assert!(!doc.free_tree(select), "a child was freed as a root");

        doc.detach_node(div);
        // one more disabled option runs the selectedness setting, which finds none enabled
        let later = element(&mut doc, "option", Some(("disabled", "")));
        doc.attach_node(later, empty, None).expect("an option goes in a select");
        assert!(doc.selectedness.is_selected(option));
        assert!(doc.selectedness.has_no_enabled(empty));
        assert!(doc.named_ids_by_node.contains_key(&named));
        assert!(doc.named_id_elements.contains_key(&shadow));
        let count = doc.node_count();
        doc.pin(option);
        assert!(!doc.free_tree(div), "a tree with a pinned node was freed");
        assert_eq!(doc.node_count(), count);
        doc.unpin(option);
        assert!(doc.may_name("named"));

        assert!(doc.free_tree(div));
        assert!(!doc.may_name("named"), "a freed element still counts as named");
        assert_eq!(doc.node_count(), count - 8);
        assert!([div, select, option, empty, disabled, later, shadow, named]
            .iter()
            .all(|&node| !doc.contains(node)));
        assert!(!doc.selectedness.is_option(option) && !doc.selectedness.is_option(disabled));
        assert!(doc.selectedness.selected_in(select).is_empty());
        assert!(!doc.selectedness.has_no_enabled(empty));
        assert!(!doc.named_ids_by_node.contains_key(&named));
        assert!(!doc.named_id_elements.contains_key(&shadow));
    }

    #[test]
    fn free_tree_takes_its_names_out_of_the_count() {
        let mut doc: DocumentImpl<Config> = Document::new(DocumentType::HTML, None);
        let root = doc.root();
        let named = |doc: &mut DocumentImpl<Config>| {
            let mut attributes = Attributes::new();
            attributes.insert("id".to_owned(), "i".to_owned());
            attributes.insert("name".to_owned(), "n".to_owned());
            doc.create_element("a", Some(HTML_NAMESPACE), attributes, Location::default())
        };
        let (kept, first, second) = (named(&mut doc), named(&mut doc), named(&mut doc));
        doc.attach_node(kept, root, None).expect("an a goes in the document");
        doc.attach_node(second, first, None).expect("an a goes in an a");

        assert!(doc.free_tree(first));
        assert!(doc.may_name("i") && doc.may_name("n"), "one element still has them");
        doc.detach_node(kept);
        assert!(doc.free_tree(kept));
        assert!(!doc.may_name("i") && !doc.may_name("n"));
    }

    #[test]
    fn free_tree_takes_template_contents_along_and_refuses_a_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let inert = doc.template_contents_owner(root);
        let section = detached_element(&mut doc, "section", None);
        let tpl = element_with_id(&mut doc, "template", section, None);
        let contents = doc.template_contents(tpl).unwrap();
        let inside = element_with_id(&mut doc, "b", contents, None);
        assert!(!doc.free_tree(root), "the document was freed");
        assert!(!doc.free_tree(inert), "an inert document was freed");
        assert!(
            !doc.free_tree(contents),
            "template contents were freed without their template"
        );
        assert!(doc.contains(inert) && doc.contains(contents));

        assert!(doc.free_tree(section));
        assert!([section, tpl, contents, inside].iter().all(|&node| !doc.contains(node)));
        assert!(doc.contains(inert));
        assert_eq!(doc.template_contents_owner(root), inert);
    }

    #[test]
    fn free_tree_forgets_the_documents_of_the_nodes_it_frees() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let inert = doc.template_contents_owner(root);
        let div = element_with_id(&mut doc, "div", inert, None);
        let tpl = element_with_id(&mut doc, "template", div, None);
        let contents = doc.template_contents(tpl).unwrap();
        doc.detach_node(div);
        assert_eq!(doc.owners.get(&div), Some(&inert));
        assert_eq!(doc.owners.get(&contents), Some(&inert));

        assert!(doc.free_tree(div));
        assert!([div, tpl, contents].iter().all(|node| !doc.owners.contains_key(node)));
    }

    #[test]
    fn a_scripting_claim_lasts_while_its_token_lives() {
        let mut doc: DocumentImpl<Config> = Document::new(DocumentType::HTML, None);
        let first = Arc::new(());
        assert!(doc.claim_scripting(&first));
        assert!(!doc.claim_scripting(&Arc::new(())), "a second claim was taken");
        drop(first);
        assert!(doc.claim_scripting(&Arc::new(())), "a claim outlived its token");
    }

    #[test]
    fn every_node_starts_in_the_main_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let attached = element_with_id(&mut doc, "div", root, None);
        let detached = detached_element(&mut doc, "p", None);
        assert_eq!(doc.owner_document(root), root, "a document is its own");
        assert_eq!(doc.owner_document(attached), root);
        assert_eq!(doc.owner_document(detached), root);
    }

    #[test]
    fn the_template_contents_owner_is_one_inert_document_per_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let before = doc.write();

        let inert = doc.template_contents_owner(root);
        assert_ne!(inert, root);
        assert_eq!(doc.node_type(inert), NodeType::DocumentNode);
        assert_eq!(doc.owner_document(inert), inert);
        assert_eq!(doc.template_contents_owner(root), inert, "made once");
        assert_eq!(
            doc.template_contents_owner(inert),
            inert,
            "an inert document is its own"
        );

        assert_eq!(doc.root(), root);
        assert_eq!(doc.parent(inert), None);
        assert!(!doc.children(root).contains(&inert));
        assert_eq!(doc.write(), before, "the main document does not change");
    }

    #[test]
    fn a_subtree_attached_to_another_document_is_adopted_and_back_again() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let inert = doc.template_contents_owner(root);
        let body = element_with_id(&mut doc, "body", root, None);

        let host = detached_element(&mut doc, "div", None);
        let child = element_with_id(&mut doc, "span", host, None);
        let text = doc.create_text("t", Location::default());
        doc.attach_node(text, child, None).unwrap();
        let shadow = doc
            .attach_shadow_root(host, ShadowRootInit::new(ShadowRootMode::Open), Location::default())
            .unwrap();
        let in_shadow = element_with_id(&mut doc, "b", shadow, None);

        doc.attach_node(host, inert, None).unwrap();
        for id in [host, child, text, shadow, in_shadow] {
            assert_eq!(doc.owner_document(id), inert, "{id}");
        }
        assert_eq!(doc.owner_document(body), root, "nodes of the main document stay");

        doc.attach_node(host, body, None).unwrap();
        for id in [host, child, text, shadow, in_shadow] {
            assert_eq!(doc.owner_document(id), root, "{id}");
        }
        assert!(doc.owners.is_empty(), "nothing left to remember");
    }

    #[test]
    fn adopt_takes_the_node_out_of_its_parent() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let inert = doc.template_contents_owner(root);
        let parent = element_with_id(&mut doc, "div", root, None);
        let node = element_with_id(&mut doc, "p", parent, None);
        let below = element_with_id(&mut doc, "i", node, None);

        doc.adopt(node, inert);
        assert_eq!(doc.parent(node), None);
        assert!(doc.children(parent).is_empty());
        assert_eq!(doc.owner_document(node), inert);
        assert_eq!(doc.owner_document(below), inert);
        assert_eq!(doc.parent(below), Some(node), "its subtree comes along");
    }

    #[test]
    fn ids_in_an_inert_documents_tree_stay_out_of_the_main_ones() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let inert = doc.template_contents_owner(root);
        let a = element_with_id(&mut doc, "div", inert, Some("x"));
        let b = element_with_id(&mut doc, "div", a, Some("y"));

        assert_eq!(doc.node_by_named_id("x"), None);
        assert_eq!(doc.node_by_named_id_in(inert, "x"), Some(a));
        assert_eq!(doc.node_by_named_id_in(inert, "y"), Some(b));
        assert!(
            doc.named_id_elements.contains_key(&inert),
            "a document keeps a registry"
        );

        let body = element_with_id(&mut doc, "body", root, None);
        doc.attach_node(a, body, None).unwrap();
        assert_eq!(doc.node_by_named_id("y"), Some(b));
        assert_eq!(doc.node_by_named_id_in(inert, "y"), None);
    }

    #[test]
    fn a_clone_belongs_to_the_originals_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let inert = doc.template_contents_owner(root);
        let node = element_with_id(&mut doc, "div", inert, None);
        element_with_id(&mut doc, "p", node, None);

        let clone = doc.clone_node(node);
        assert_eq!(doc.owner_document(clone), inert);
        assert_eq!(doc.owner_document(doc.children(clone)[0]), inert);
        let main = element_with_id(&mut doc, "div", root, None);
        let main_clone = doc.clone_node(main);
        assert_eq!(doc.owner_document(main_clone), root);
    }

    #[test]
    fn a_removed_node_is_forgotten() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let inert = doc.template_contents_owner(root);
        let host = element_with_id(&mut doc, "div", inert, None);
        let shadow = doc
            .attach_shadow_root(host, ShadowRootInit::new(ShadowRootMode::Open), Location::default())
            .unwrap();
        assert_eq!(doc.owners.get(&shadow), Some(&inert));

        doc.delete_node_by_id(host);
        assert!(!doc.owners.contains_key(&host));
        assert!(!doc.owners.contains_key(&shadow));
    }

    #[test]
    fn a_shallow_copy_belongs_to_the_originals_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let inert = doc.template_contents_owner(root);
        let node = element_with_id(&mut doc, "div", inert, None);

        let copy = doc.duplicate_node(node);
        assert_eq!(doc.owner_document(copy), inert);
    }

    #[test]
    fn adopt_refuses_documents_shadow_roots_and_a_target_that_is_no_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let inert = doc.template_contents_owner(root);
        let host = element_with_id(&mut doc, "div", root, None);
        let shadow = doc
            .attach_shadow_root(host, ShadowRootInit::new(ShadowRootMode::Open), Location::default())
            .unwrap();
        let other = element_with_id(&mut doc, "p", root, None);

        doc.adopt(root, inert);
        assert_eq!(doc.owner_document(host), root, "the main tree is not re-owned");
        doc.adopt(shadow, inert);
        assert_eq!(doc.owner_document(shadow), root, "a shadow root goes with its host");
        doc.adopt(other, host);
        assert_eq!(doc.owner_document(other), root, "an element owns no nodes");
        assert_eq!(
            doc.parent(other),
            Some(root),
            "a refused adopt leaves the node where it was"
        );
        assert!(doc.owners.is_empty());
    }

    #[test]
    fn a_document_cannot_be_attached() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let inert = doc.template_contents_owner(root);
        let body = element_with_id(&mut doc, "body", root, None);
        let before = doc.write();

        assert_eq!(doc.attach_node(inert, body, None), Err(AttachError::Document));
        assert_eq!(doc.parent(inert), None);
        assert_eq!(doc.write(), before);
    }

    #[test]
    fn an_inert_document_is_not_deleted() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let inert = doc.template_contents_owner(root);
        let node = element_with_id(&mut doc, "div", inert, None);

        doc.delete_node_by_id(inert);
        assert!(doc.contains(inert));
        assert_eq!(doc.template_contents_owner(root), inert);
        assert_eq!(doc.owner_document(node), inert);
    }

    #[test]
    fn an_id_follows_its_element_from_the_main_document_to_an_inert_one_and_back() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let inert = doc.template_contents_owner(root);
        let body = element_with_id(&mut doc, "body", root, None);
        let node = element_with_id(&mut doc, "div", body, Some("x"));
        assert_eq!(doc.node_by_named_id("x"), Some(node));

        doc.adopt(node, inert);
        assert_eq!(doc.node_by_named_id("x"), None, "adopted, so out of the main tree");
        doc.attach_node(node, inert, None).unwrap();
        assert_eq!(doc.node_by_named_id_in(inert, "x"), Some(node));

        doc.adopt(node, root);
        assert_eq!(doc.node_by_named_id_in(inert, "x"), None);
        assert_eq!(doc.owner_document(node), root);
        doc.attach_node(node, body, None).unwrap();
        assert_eq!(doc.node_by_named_id("x"), Some(node));
        assert!(doc.owners.is_empty());
    }

    #[test]
    fn a_copy_of_a_document_owns_the_copies_below_it() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let html = element_with_id(&mut doc, "html", root, None);
        element_with_id(&mut doc, "div", html, Some("x"));

        let copy = doc.clone_node(root);
        assert_eq!(doc.node_type(copy), NodeType::DocumentNode);
        assert_eq!(doc.owner_document(copy), copy);
        let html_copy = doc.children(copy)[0];
        let div_copy = doc.children(html_copy)[0];
        assert_eq!(doc.owner_document(html_copy), copy);
        assert_eq!(doc.owner_document(div_copy), copy);
        assert_eq!(
            doc.node_by_named_id_in(copy, "x"),
            Some(div_copy),
            "the copy's ids are its own"
        );
        assert_eq!(doc.node_by_named_id("x"), Some(doc.children(html)[0]));
    }

    #[test]
    fn attaching_under_a_copied_document_adopts_without_an_inert_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let copy = doc.clone_node(root);
        assert!(doc.inert_documents.is_empty());

        let node = detached_element(&mut doc, "div", None);
        doc.attach_node(node, copy, None).unwrap();
        assert_eq!(doc.owner_document(node), copy);

        let inert = doc.template_contents_owner(root);
        let other = detached_element(&mut doc, "p", None);
        doc.attach_node(other, copy, None).unwrap();
        assert_eq!(doc.owner_document(other), copy);
        doc.attach_node(other, inert, None).unwrap();
        assert_eq!(doc.owner_document(other), inert);
    }

    #[test]
    fn a_copied_document_can_be_deleted_and_an_inert_one_cannot() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let copy = doc.duplicate_node(root);
        let inert = doc.template_contents_owner(root);

        doc.delete_node_by_id(copy);
        assert!(!doc.contains(copy));
        doc.delete_node_by_id(inert);
        assert!(doc.contains(inert));
    }

    #[test]
    fn the_template_contents_owner_of_a_node_is_that_of_its_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let node = element_with_id(&mut doc, "div", root, None);
        let count = doc.node_count();

        let inert = doc.template_contents_owner(node);
        assert_eq!(inert, doc.template_contents_owner(root));
        assert_eq!(doc.node_count(), count + 1, "one inert document");
        let inside = element_with_id(&mut doc, "p", inert, None);
        assert_eq!(doc.template_contents_owner(inside), inert);
        assert_eq!(
            doc.template_contents_owner(NodeId::from(999_999usize)),
            inert,
            "a missing id is no document"
        );
        assert_eq!(doc.node_count(), count + 2, "only the p was added");
    }

    #[test]
    fn deleting_a_copied_document_hands_its_nodes_to_the_main_one() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let html = element_with_id(&mut doc, "html", root, None);
        element_with_id(&mut doc, "div", html, None);
        let copy = doc.clone_node(root);
        let child = doc.children(copy)[0];
        let grandchild = doc.children(child)[0];
        let inert = doc.template_contents_owner(copy);
        let in_inert = element_with_id(&mut doc, "p", inert, None);

        doc.delete_node_by_id(copy);
        assert!(!doc.contains(copy));
        for id in [child, grandchild] {
            assert!(doc.contains(doc.owner_document(id)), "{id}");
            assert_eq!(doc.owner_document(id), root, "{id}");
        }
        assert!(doc.owners.values().all(|&owner| doc.contains(owner)), "no dead owner");
        assert!(
            doc.inert_documents
                .iter()
                .all(|(&k, &v)| doc.contains(k) && doc.contains(v)),
            "no dead inert entry"
        );
        assert_eq!(doc.owner_document(in_inert), inert, "the inert document lives on");
        let count = doc.node_count();
        assert_eq!(
            doc.template_contents_owner(child),
            inert,
            "the main document takes it over"
        );
        assert_eq!(doc.node_count(), count);
    }

    #[test]
    fn a_deleted_copys_inert_document_stays_its_own_when_the_main_one_has_one() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let main_inert = doc.template_contents_owner(root);
        let copy = doc.duplicate_node(root);
        let copy_inert = doc.template_contents_owner(copy);
        let node = element_with_id(&mut doc, "p", copy_inert, None);

        doc.delete_node_by_id(copy);
        assert_eq!(doc.template_contents_owner(root), main_inert);
        assert_eq!(doc.owner_document(node), copy_inert);
        assert_eq!(doc.owner_document(copy_inert), copy_inert);
        assert!(!doc.inert_documents.contains_key(&copy));
    }

    #[test]
    fn a_template_is_made_with_empty_contents_owned_by_the_inert_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        for namespace in [Some(HTML_NAMESPACE), None] {
            let tpl = doc.create_element("template", namespace, Attributes::new(), Location::default());
            let contents = doc.template_contents(tpl).expect("contents");
            assert_eq!(doc.node_type(contents), NodeType::DocumentFragmentNode);
            assert!(doc.children(contents).is_empty());
            assert_eq!(doc.parent(contents), None);
            assert_eq!(doc.owner_document(contents), doc.template_contents_owner(root));
            assert_eq!(doc.owner_document(tpl), root);
        }
        let svg = doc.create_element(
            "template",
            Some(crate::node::SVG_NAMESPACE),
            Attributes::new(),
            Location::default(),
        );
        assert_eq!(doc.template_contents(svg), None, "only an HTML template");
    }

    #[test]
    fn a_child_attached_into_contents_belongs_to_the_inert_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let contents = template(&mut doc, root);
        let inert = doc.template_contents_owner(root);
        let div = element(&mut doc, "div", contents);
        let span = element(&mut doc, "span", div);
        let host = element(&mut doc, "div", div);
        let shadow = shadow_root_of(&mut doc, host);
        for node in [div, span, host, shadow] {
            assert_eq!(doc.owner_document(node), inert, "{node:?}");
        }
    }

    #[test]
    fn a_nested_templates_contents_belong_to_the_same_inert_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let outer = template(&mut doc, root);
        let inner = element(&mut doc, "template", outer);
        let inner_contents = doc.template_contents(inner).unwrap();
        let inert = doc.template_contents_owner(root);
        assert_eq!(doc.owner_document(inner), inert);
        assert_eq!(doc.owner_document(inner_contents), inert);
        assert_eq!(doc.template_contents_owner(inert), inert);
    }

    #[test]
    fn a_template_adopted_into_another_document_takes_its_contents_to_that_ones_inert_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let copy = doc.clone_node(root);
        let tpl = element(&mut doc, "template", root);
        let contents = doc.template_contents(tpl).unwrap();
        let inner = element(&mut doc, "template", contents);
        let inner_contents = doc.template_contents(inner).unwrap();
        let p = element(&mut doc, "p", inner_contents);

        doc.attach_node(tpl, copy, None).unwrap();
        let copy_inert = doc.template_contents_owner(copy);
        assert_ne!(copy_inert, doc.template_contents_owner(root));
        assert_eq!(doc.owner_document(tpl), copy);
        for node in [contents, inner, inner_contents, p] {
            assert_eq!(doc.owner_document(node), copy_inert, "{node:?}");
        }

        doc.adopt(tpl, root);
        let inert = doc.template_contents_owner(root);
        assert_eq!(doc.owner_document(tpl), root);
        for node in [contents, inner, inner_contents, p] {
            assert_eq!(doc.owner_document(node), inert, "{node:?}");
        }
    }

    #[test]
    fn a_copied_documents_templates_get_contents_in_the_copys_inert_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let contents = template(&mut doc, root);
        element_with_id(&mut doc, "p", contents, Some("inside"));

        let copy = doc.clone_node(root);
        let tpl_copy = doc.children(copy)[0];
        let contents_copy = doc.template_contents(tpl_copy).unwrap();
        let p_copy = doc.children(contents_copy)[0];
        let copy_inert = doc.template_contents_owner(copy);
        assert_eq!(doc.owner_document(tpl_copy), copy);
        assert_eq!(doc.owner_document(contents_copy), copy_inert);
        assert_eq!(doc.owner_document(p_copy), copy_inert);
        assert_eq!(doc.node_by_named_id_in(copy, "inside"), None, "contents ids stay out");
    }

    #[test]
    fn a_shallow_copy_of_a_template_gets_empty_contents_of_its_own() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let contents = template(&mut doc, root);
        element(&mut doc, "p", contents);
        let tpl = doc.children(root)[0];

        let copy = doc.duplicate_node(tpl);
        let copy_contents = doc.template_contents(copy).unwrap();
        assert_ne!(copy_contents, contents);
        assert!(doc.children(copy_contents).is_empty());
        assert_eq!(doc.owner_document(copy_contents), doc.template_contents_owner(root));
    }

    #[test]
    fn deleting_a_template_deletes_its_contents() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let contents = template(&mut doc, root);
        let p = element(&mut doc, "p", contents);
        let tpl = doc.children(root)[0];

        doc.delete_node_by_id(tpl);
        assert!(!doc.contains(contents));
        assert_eq!(doc.parent(p), None);
        assert!(!doc.owners.contains_key(&contents));
    }

    #[test]
    fn pointing_contents_at_a_shadow_root_drops_the_empty_fragment() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let host = element(&mut doc, "div", root);
        let shadow = shadow_root_of(&mut doc, host);
        let tpl = doc.create_element("template", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
        let contents = doc.template_contents(tpl).unwrap();

        doc.set_template_contents(tpl, shadow);
        assert_eq!(doc.template_contents(tpl), Some(shadow));
        assert!(!doc.contains(contents));
        assert!(!doc.owners.contains_key(&contents));
    }

    #[test]
    fn a_fragment_takes_children_and_is_no_ones_child() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let fragment = doc.create_document_fragment(Location::default());
        assert_eq!(doc.node_type(fragment), NodeType::DocumentFragmentNode);
        assert_eq!(doc.owner_document(fragment), root);
        let div = element_with_id(&mut doc, "div", fragment, Some("in"));
        assert_eq!(doc.tree_root(div), fragment);
        assert_eq!(doc.node_by_named_id("in"), None);
        assert_eq!(doc.node_by_named_id_in(fragment, "in"), Some(div));
    }

    #[test]
    fn a_template_cannot_be_attached_into_its_own_contents() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let contents = template(&mut doc, root);
        let tpl = doc.children(root)[0];
        assert_eq!(doc.attach_node(tpl, contents, None), Err(AttachError::Cycle));

        let div = element(&mut doc, "div", contents);
        assert_eq!(doc.attach_node(tpl, div, None), Err(AttachError::Cycle));
        assert_eq!(doc.parent(tpl), Some(root));
        assert_eq!(doc.fragment_host(contents), Some(tpl));
        let copy = doc.clone_node(contents);
        assert_eq!(doc.fragment_host(copy), None, "a copied fragment has no host");
    }

    #[test]
    fn the_printed_tree_shows_template_contents() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let contents = template(&mut doc, root);
        element(&mut doc, "p", contents);
        let printed = format!("{doc}");
        assert!(
            printed.contains("<template>\n      └─ #document-fragment\n         └─ <p>"),
            "{printed}"
        );
    }

    #[test]
    fn a_fragment_is_never_attached_and_template_contents_are_never_adopted() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let body = element(&mut doc, "body", root);
        let fragment = doc.create_document_fragment(Location::default());
        assert_eq!(doc.attach_node(fragment, body, None), Err(AttachError::Fragment));
        let contents = template(&mut doc, body);
        assert_eq!(doc.attach_node(contents, body, None), Err(AttachError::Fragment));
        assert_eq!(doc.parent(contents), None);

        let inert = doc.template_contents_owner(root);
        let copy = doc.clone_node(root);
        doc.adopt(contents, copy);
        assert_eq!(doc.owner_document(contents), inert, "contents go with their template");
        doc.adopt(fragment, copy);
        assert_eq!(
            doc.owner_document(fragment),
            copy,
            "a fragment of no template is adopted"
        );
    }

    #[test]
    fn set_template_contents_moves_the_host_and_a_deleted_contents_drops_the_pointer() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let contents = template(&mut doc, root);
        let tpl = doc.children(root)[0];
        element(&mut doc, "p", contents);
        let other = doc.create_document_fragment(Location::default());

        doc.set_template_contents(tpl, other);
        assert_eq!(doc.fragment_host(other), Some(tpl));
        assert_eq!(
            doc.fragment_host(contents),
            None,
            "the old contents are no template's now"
        );
        assert!(doc.contains(contents), "kept: they hold a node");

        doc.delete_node_by_id(other);
        assert_eq!(doc.template_contents(tpl), None);
        doc.delete_node_by_id(contents);
        assert_eq!(doc.template_contents(tpl), None);
    }

    #[test]
    fn set_template_contents_refuses_a_fragment_holding_the_template_or_another_templates() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let a_contents = template(&mut doc, root);
        let a = doc.children(root)[0];
        let fragment = doc.create_document_fragment(Location::default());
        let b = element(&mut doc, "template", fragment);
        let b_contents = doc.template_contents(b).unwrap();

        doc.set_template_contents(b, fragment);
        assert_eq!(doc.template_contents(b), Some(b_contents), "the fragment holds b");
        doc.set_template_contents(b, a_contents);
        assert_eq!(doc.template_contents(b), Some(b_contents), "a's contents stay a's");
        assert_eq!(doc.fragment_host(a_contents), Some(a));
    }

    #[test]
    fn replacement_contents_belong_to_the_inert_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let tpl = element(&mut doc, "template", root);
        let fragment = doc.create_document_fragment(Location::default());
        let p = element(&mut doc, "p", fragment);
        assert_eq!(doc.owner_document(p), root);

        doc.set_template_contents(tpl, fragment);
        let inert = doc.template_contents_owner(root);
        assert_eq!(doc.owner_document(fragment), inert);
        assert_eq!(doc.owner_document(p), inert);
    }

    #[test]
    fn deleting_a_copied_document_moves_its_templates_contents_to_the_main_inert_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let main_inert = doc.template_contents_owner(root);
        let copy = doc.clone_node(root);
        let tpl = element(&mut doc, "template", copy);
        let contents = doc.template_contents(tpl).unwrap();
        let p = element(&mut doc, "p", contents);
        let copy_inert = doc.template_contents_owner(copy);
        assert_ne!(copy_inert, main_inert);

        doc.detach_node(tpl);
        doc.delete_node_by_id(copy);
        assert_eq!(doc.owner_document(tpl), root);
        assert_eq!(doc.owner_document(contents), main_inert);
        assert_eq!(doc.owner_document(p), main_inert);
    }

    #[test]
    fn may_name_knows_every_id_and_html_name_in_or_out_of_the_tree() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let mut attributes = Attributes::new();
        attributes.insert("id".to_string(), "made".to_string());
        attributes.insert("name".to_string(), "n".to_string());
        let p = doc.create_element("p", Some(HTML_NAMESPACE), attributes, Location::default());
        assert!(
            doc.may_name("made") && doc.may_name("n"),
            "made with them, not in a tree"
        );
        let mut attributes = Attributes::new();
        attributes.insert("name".to_string(), "svgname".to_string());
        let svg = doc.create_element("svg", Some(crate::node::SVG_NAMESPACE), attributes, Location::default());
        assert!(!doc.may_name("svgname"), "a name outside HTML is no name");
        doc.set_attribute(svg, "id", "s");
        assert!(doc.may_name("s"));
        doc.set_attribute(p, "id", "");
        assert!(
            !doc.may_name("made") && !doc.may_name(""),
            "replaced, and empty is none"
        );
        doc.set_attribute(p, "id", "s");
        doc.remove_attribute(svg, "id");
        assert!(doc.may_name("s"), "the p still has it");
        let copy = doc.clone_node(p);
        doc.delete_node_by_id(copy);
        assert!(doc.may_name("s"), "a copy counts apart from its original");
        doc.remove_attribute(p, "name");
        assert!(!doc.may_name("n"));
        doc.delete_node_by_id(p);
        assert!(!doc.may_name("s"), "gone with its element");
        assert!(!doc.may_name("length"));
        doc.node_by_id_mut(svg);
        assert!(doc.may_name("length"), "after raw access any name may be there");
    }

    #[test]
    fn only_an_id_or_name_write_is_a_name_change() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let root = doc.root();
        let p = doc.create_element("p", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
        doc.attach_node(p, root, None).unwrap();
        let mut last = doc.name_changes();
        let mut step = |doc: &DocumentImpl<Config>, name: bool, what: &str| {
            assert_eq!(doc.name_changes() != last, name, "{what}");
            last = doc.name_changes();
        };
        doc.set_attribute(p, "data-x", "1");
        step(&doc, false, "other attribute");
        doc.set_attribute(p, "class", "a");
        step(&doc, false, "class");
        doc.set_attribute(p, "id", "a");
        step(&doc, true, "id");
        doc.set_attribute(p, "name", "n");
        step(&doc, true, "name");
        doc.remove_attribute(p, "id");
        step(&doc, true, "remove id");
        doc.remove_attribute(p, "name");
        step(&doc, true, "remove name");
        doc.node_by_id_mut(p);
        step(&doc, true, "node by id mut");
    }
}
