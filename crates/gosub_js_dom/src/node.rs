//! `Node` and the interfaces of the nodes that are not elements or documents: DOM 4.4,
//! 4.6 (`DocumentType`), 4.10 (`CharacterData`), 4.11 (`Text`) and 4.14 (`Comment`).

use std::pin::Pin;

use gosub_html5::document::mutation::MutationError;
use gosub_interface::node::NodeType;
use gosub_js::{DomString, Embeds, ErrorKind, JsResult, Runtime, Scope, Traced, ValueKind};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_macros::{interface, Trace};
use gosub_shared::node::NodeId;

use crate::child_node;
use crate::event::{EventTarget, EventTargetData};
use crate::node_list::{NodeList, NodeListData};
use crate::realm::{change, change_interaction, held, node_of, read, settle, wrap, wrap_opt, write};
use crate::tree::DomTree;

/// What every node's wrapper carries: `Node` and all the interfaces below it share it.
#[derive(Trace)]
pub struct NodeData<R: Runtime> {
    target: EventTargetData<R>,
    #[trace(skip)]
    id: NodeId,
    /// `childNodes`, which is `[SameObject]`.
    child_nodes: Pin<Box<Traced<R>>>,
    /// An element's `classList`, which is `[SameObject]`.
    class_list: Pin<Box<Traced<R>>>,
    /// An element's, document's or fragment's `children`, `[SameObject]` as well.
    children: Pin<Box<Traced<R>>>,
    /// The group of the wrappers of this node's tree, which keeps them all alive while this
    /// one lives.
    group: Pin<Box<Traced<R>>>,
}

impl<R: Runtime> NodeData<R> {
    pub(crate) fn new(id: NodeId) -> Self {
        Self {
            target: EventTargetData::new(),
            id,
            child_nodes: Traced::boxed(),
            class_list: Traced::boxed(),
            children: Traced::boxed(),
            group: Traced::boxed(),
        }
    }

    /// The node this wraps.
    pub fn id(&self) -> NodeId {
        self.id
    }

    pub(crate) fn class_list(&self) -> Pin<&Traced<R>> {
        self.class_list.as_ref()
    }

    pub(crate) fn children(&self) -> Pin<&Traced<R>> {
        self.children.as_ref()
    }

    pub(crate) fn group(&self) -> Pin<&Traced<R>> {
        self.group.as_ref()
    }
}

impl<R: Runtime> Embeds<EventTargetData<R>> for NodeData<R> {
    fn parent_data(&self) -> &EventTargetData<R> {
        &self.target
    }
}

pub struct Node;

#[interface(extends = EventTarget, data = NodeData<R>)]
impl Node {
    #[constant]
    pub const ELEMENT_NODE: u16 = 1;
    #[constant]
    pub const ATTRIBUTE_NODE: u16 = 2;
    #[constant]
    pub const TEXT_NODE: u16 = 3;
    #[constant]
    pub const CDATA_SECTION_NODE: u16 = 4;
    #[constant]
    pub const ENTITY_REFERENCE_NODE: u16 = 5;
    #[constant]
    pub const ENTITY_NODE: u16 = 6;
    #[constant]
    pub const PROCESSING_INSTRUCTION_NODE: u16 = 7;
    #[constant]
    pub const COMMENT_NODE: u16 = 8;
    #[constant]
    pub const DOCUMENT_NODE: u16 = 9;
    #[constant]
    pub const DOCUMENT_TYPE_NODE: u16 = 10;
    #[constant]
    pub const DOCUMENT_FRAGMENT_NODE: u16 = 11;
    #[constant]
    pub const NOTATION_NODE: u16 = 12;

    #[constant]
    pub const DOCUMENT_POSITION_DISCONNECTED: u16 = 0x01;
    #[constant]
    pub const DOCUMENT_POSITION_PRECEDING: u16 = 0x02;
    #[constant]
    pub const DOCUMENT_POSITION_FOLLOWING: u16 = 0x04;
    #[constant]
    pub const DOCUMENT_POSITION_CONTAINS: u16 = 0x08;
    #[constant]
    pub const DOCUMENT_POSITION_CONTAINED_BY: u16 = 0x10;
    #[constant]
    pub const DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC: u16 = 0x20;

    /// The document's URL: there is no `<base>` element support, so it is the URL relative
    /// URLs resolve against everywhere else too.
    #[attribute(readonly, name = "baseURI")]
    fn base_uri<'s, R: Runtime>(_this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        let url = read::<R, _>(s, |doc| doc.url())?;
        Ok(url.unwrap_or_else(|| "about:blank".to_owned()))
    }

    /// The root of this node's tree, or with `composed` its shadow-including root: from a
    /// shadow root on to its host.
    #[operation]
    fn get_root_node<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[optional] options: Option<R::Value<'s>>,
    ) -> JsResult<R::Object<'s>> {
        let composed = match options {
            None => false,
            Some(value) => match s.kind(value) {
                ValueKind::Undefined | ValueKind::Null => false,
                _ => match s.as_object(value) {
                    Some(object) => crate::event::member::<R>(s, object, "composed")?.unwrap_or(false),
                    None => {
                        return Err(
                            s.throw_error(ErrorKind::TypeError, "Node.getRootNode: the options are not an object")
                        )
                    }
                },
            },
        };
        let root = read::<R, _>(s, |doc| {
            let mut root = dom_root(doc, this.id);
            while let Some(host) = doc.shadow_host(root).filter(|_| composed) {
                root = dom_root(doc, host);
            }
            root
        })?;
        wrap::<R>(s, root)
    }

    #[operation]
    fn is_same_node<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        other: Option<R::Object<'s>>,
    ) -> JsResult<bool> {
        let Some(other) = other else {
            return Ok(false);
        };
        Ok(node_of::<R>(s, other, "Node.isSameNode: the argument")? == this.id)
    }

    /// Whether `other` is a node of the same kind, with the same name, attributes or data,
    /// and equal children (DOM 4.4).
    #[operation]
    fn is_equal_node<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        other: Option<R::Object<'s>>,
    ) -> JsResult<bool> {
        let Some(other) = other else {
            return Ok(false);
        };
        let other = node_of::<R>(s, other, "Node.isEqualNode: the argument")?;
        read::<R, _>(s, |doc| equal_nodes(doc, this.id, other))
    }

    /// Where `other` is from this node (DOM 4.4): the `DOCUMENT_POSITION_*` bits.
    #[operation]
    fn compare_document_position<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        other: R::Object<'s>,
    ) -> JsResult<u16> {
        let other = node_of::<R>(s, other, "Node.compareDocumentPosition: the argument")?;
        read::<R, _>(s, |doc| document_position(doc, this.id, other))
    }

    /// Takes out the empty text nodes below this node, and joins each run of adjacent text
    /// nodes into its first.
    #[operation]
    fn normalize<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<()> {
        let removed = write::<R, _>(s, |doc| normalize_below(doc, this.id))?;
        settle::<R>(s, &removed)
    }

    #[attribute(readonly)]
    fn node_type<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<u16> {
        read::<R, _>(s, |doc| node_type_value(doc.node_type(this.id)))
    }

    #[attribute(readonly)]
    fn node_name<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        read::<R, _>(s, |doc| match doc.node_type(this.id) {
            NodeType::ElementNode => tag_name(doc, this.id),
            NodeType::TextNode => "#text".to_owned(),
            NodeType::CommentNode => "#comment".to_owned(),
            NodeType::DocumentNode => "#document".to_owned(),
            NodeType::DocTypeNode => doc
                .doctype(this.id)
                .map(|(name, ..)| name.to_owned())
                .unwrap_or_default(),
            NodeType::ShadowRootNode | NodeType::DocumentFragmentNode => "#document-fragment".to_owned(),
        })
    }

    #[attribute(readonly)]
    fn is_connected<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        read::<R, _>(s, |doc| doc.is_connected(this.id))
    }

    /// `null` for a document.
    #[attribute(readonly)]
    fn owner_document<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let owner = read::<R, _>(s, |doc| doc.owner_document(this.id))?;
        wrap_opt::<R>(s, (this.id != owner).then_some(owner))
    }

    #[attribute(readonly)]
    fn parent_node<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let parent = read::<R, _>(s, |doc| doc.parent(this.id))?;
        wrap_opt::<R>(s, parent)
    }

    #[attribute(readonly)]
    fn parent_element<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let parent = read::<R, _>(s, |doc| doc.parent(this.id).filter(|&p| doc.is_element(p)))?;
        wrap_opt::<R>(s, parent)
    }

    #[operation]
    fn has_child_nodes<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        read::<R, _>(s, |doc| !doc.children(this.id).is_empty())
    }

    #[attribute(readonly)]
    #[same_object(cache = child_nodes)]
    fn child_nodes<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        // the list holds the node's wrapper, so a script that keeps only the list keeps the node
        let owner = wrap::<R>(s, this.id)?;
        let list = s.new_instance::<NodeList>(NodeListData::children_of(this.id))?;
        if let Some(data) = s.unwrap::<NodeList>(list) {
            data.hold(s, owner);
        }
        Ok(list)
    }

    #[attribute(readonly)]
    fn first_child<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let child = read::<R, _>(s, |doc| doc.children(this.id).first().copied())?;
        wrap_opt::<R>(s, child)
    }

    #[attribute(readonly)]
    fn last_child<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let child = read::<R, _>(s, |doc| doc.children(this.id).last().copied())?;
        wrap_opt::<R>(s, child)
    }

    #[attribute(readonly)]
    fn previous_sibling<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let sibling = read::<R, _>(s, |doc| doc.previous_sibling(this.id))?;
        wrap_opt::<R>(s, sibling)
    }

    #[attribute(readonly)]
    fn next_sibling<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let sibling = read::<R, _>(s, |doc| doc.next_sibling(this.id))?;
        wrap_opt::<R>(s, sibling)
    }

    /// The data of a text node or comment, `null` for the others.
    #[attribute]
    fn node_value<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<DomString>> {
        read::<R, _>(s, |doc| doc.character_data(this.id).cloned())
    }

    #[attribute]
    fn text_content<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<DomString>> {
        read::<R, _>(s, |doc| doc.text_content(this.id))
    }

    /// Whether `other` is this node or one of its descendants.
    #[operation]
    fn contains<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        other: Option<R::Object<'s>>,
    ) -> JsResult<bool> {
        let Some(other) = other else {
            return Ok(false);
        };
        let other = node_of::<R>(s, other, "Node.contains: the argument")?;
        read::<R, _>(s, |doc| doc.is_inclusive_ancestor(this.id, other))
    }

    /// Setting it on a text node or comment replaces the data; on any other node it does
    /// nothing. `null` is the empty string.
    fn set_node_value<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        value: Option<DomString>,
    ) -> JsResult<()> {
        let value = value.unwrap_or_default();
        write::<R, _>(s, |doc| {
            if doc.character_data(this.id).is_some() {
                doc.set_character_data(this.id, value);
            }
        })
    }

    /// Setting it replaces an element's children with one text node (none for the empty
    /// string), and a text node's or comment's data; on a document or doctype it does nothing.
    fn set_text_content<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        value: Option<DomString>,
    ) -> JsResult<()> {
        let value = value.unwrap_or_default();
        let former = write::<R, _>(s, |doc| match doc.node_type(this.id) {
            NodeType::ElementNode | NodeType::ShadowRootNode | NodeType::DocumentFragmentNode => {
                let former = doc.children(this.id).to_vec();
                doc.replace_all_with_text(this.id, value);
                former
            }
            NodeType::TextNode | NodeType::CommentNode => {
                doc.set_character_data(this.id, value);
                Vec::new()
            }
            NodeType::DocumentNode | NodeType::DocTypeNode => Vec::new(),
        })?;
        settle::<R>(s, &former)
    }

    #[operation]
    fn append_child<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        node: R::Object<'s>,
    ) -> JsResult<R::Object<'s>> {
        let node = node_of::<R>(s, node, "Node.appendChild: the node")?;
        let moved = inserted::<R>(s, node)?;
        mutate::<R>(s, &moved, |doc| doc.pre_insert(node, this.id, None))
    }

    #[operation]
    fn insert_before<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        node: R::Object<'s>,
        child: Option<R::Object<'s>>,
    ) -> JsResult<R::Object<'s>> {
        let node = node_of::<R>(s, node, "Node.insertBefore: the node")?;
        let child = match child {
            Some(child) => Some(node_of::<R>(s, child, "Node.insertBefore: the child")?),
            None => None,
        };
        let moved = inserted::<R>(s, node)?;
        mutate::<R>(s, &moved, |doc| doc.pre_insert(node, this.id, child))
    }

    #[operation]
    fn replace_child<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        node: R::Object<'s>,
        child: R::Object<'s>,
    ) -> JsResult<R::Object<'s>> {
        let node = node_of::<R>(s, node, "Node.replaceChild: the node")?;
        let child = node_of::<R>(s, child, "Node.replaceChild: the child")?;
        let mut moved = inserted::<R>(s, node)?;
        moved.push(child);
        mutate::<R>(s, &moved, |doc| doc.replace_child(child, node, this.id))
    }

    #[operation]
    fn remove_child<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        child: R::Object<'s>,
    ) -> JsResult<R::Object<'s>> {
        let child = node_of::<R>(s, child, "Node.removeChild: the child")?;
        mutate::<R>(s, &[child], |doc| doc.pre_remove(child, this.id))
    }

    /// A copy of this node, with its descendants when `subtree`. The copy of a document is a
    /// new document, which owns the copies of its descendants.
    #[operation]
    fn clone_node<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[optional(default = false)] subtree: bool,
    ) -> JsResult<R::Object<'s>> {
        held::<R>(s, this.id)?;
        let node_type = read::<R, _>(s, |doc| doc.node_type(this.id))?;
        match node_type {
            NodeType::ShadowRootNode => Err(dom_exception::throw::<R>(
                s,
                ErrorName::NotSupportedError,
                "a shadow root cannot be cloned",
            )),
            _ => {
                let copy = copy_node::<R>(s, this.id, subtree, None)?;
                wrap::<R>(s, copy)
            }
        }
    }
}

/// DOM 4.4, "clone" `id`, with its descendants when `subtree`: a copy not in the tree, whose
/// node document is `document`, or that of `id` when `None`.
pub(crate) fn copy_node<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    id: NodeId,
    subtree: bool,
    document: Option<NodeId>,
) -> JsResult<NodeId> {
    let copy = write::<R, _>(s, |doc| {
        let copy = doc.clone_node(id, subtree);
        // a node the store refuses to copy comes back as itself, and stays where it is
        if let Some(document) = document.filter(|_| copy != id) {
            doc.adopt(copy, document);
        }
        copy
    })?;
    copy_control_state::<R>(s, id, copy)?;
    crate::image::cloned::<R>(s, copy)?;
    Ok(copy)
}

/// The cloning steps of `input` and `textarea` (HTML 4.10.5, 4.10.11): a copy takes the value
/// and checkedness of its original, which live in the interaction state, not in the attributes
/// `clone_node` copies.
/// `copy` is a clone of `original`, so their trees have the same shape.
fn copy_control_state<'s, R: Runtime>(s: &mut R::Scope<'s>, original: NodeId, copy: NodeId) -> JsResult<()> {
    let pairs = read::<R, _>(s, |doc| {
        let mut pairs = Vec::new();
        let mut stack = vec![(original, copy)];
        while let Some((from, to)) = stack.pop() {
            if doc.is_html_named(from, "input") || doc.is_html_named(from, "textarea") {
                pairs.push((from, to));
            }
            stack.extend(doc.children(from).iter().copied().zip(doc.children(to).iter().copied()));
        }
        pairs
    })?;
    if pairs.is_empty() {
        return Ok(());
    }
    change_interaction::<R, _>(s, |state| {
        for (from, to) in pairs {
            if let Some(value) = state.edits.get(&from).map(|edit| edit.value.clone()) {
                crate::html_element::set_edit_value(state, to, value);
            }
            if let Some(checked) = state.checked.get(&from).copied() {
                state.set_checked(to, Some(checked));
            }
        }
    })
}

/// An element's `tagName`: its local name, in upper case for an HTML element (an HTML
/// document is all there is). Element names have no prefix here.
pub(crate) fn tag_name(doc: &dyn DomTree, id: NodeId) -> String {
    let mut name = doc.local_name(id).unwrap_or_default().to_owned();
    if doc.is_html_element(id) {
        name.make_ascii_uppercase();
    }
    name
}

pub struct DocumentType;

// interface DocumentType : Node, with ChildNode
#[interface(extends = Node)]
impl DocumentType {
    #[operation]
    fn remove<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<()> {
        remove_node::<R>(s, this.id)
    }

    #[operation]
    fn before<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::before::<R>(s, this.id, nodes)
    }

    #[operation]
    fn after<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::after::<R>(s, this.id, nodes)
    }

    #[operation]
    fn replace_with<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::replace_with::<R>(s, this.id, nodes)
    }

    #[attribute(readonly)]
    fn name<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        read::<R, _>(s, |doc| {
            doc.doctype(this.id)
                .map(|(name, ..)| name.to_owned())
                .unwrap_or_default()
        })
    }

    #[attribute(readonly)]
    fn public_id<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        read::<R, _>(s, |doc| {
            doc.doctype(this.id).map(|(_, id, _)| id.to_owned()).unwrap_or_default()
        })
    }

    #[attribute(readonly)]
    fn system_id<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        read::<R, _>(s, |doc| {
            doc.doctype(this.id).map(|(.., id)| id.to_owned()).unwrap_or_default()
        })
    }
}

pub struct CharacterData;

// interface CharacterData : Node, with NonDocumentTypeChildNode and ChildNode
#[interface(extends = Node)]
impl CharacterData {
    #[attribute]
    fn data<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        read::<R, _>(s, |doc| doc.character_data(this.id).cloned().unwrap_or_default())
    }

    /// `[LegacyNullToEmptyString]`, by hand: `null` is the empty string, not "null".
    fn set_data<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<()> {
        let value = match s.kind(value) {
            ValueKind::Null => DomString::default(),
            _ => s.to_dom_string(value)?,
        };
        write::<R, _>(s, |doc| doc.set_character_data(this.id, value))
    }

    /// In UTF-16 code units, as a JS string counts them.
    #[attribute(readonly)]
    fn length<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<u32> {
        let units = read::<R, _>(s, |doc| {
            doc.character_data(this.id)
                .map_or(0, |data| data.lossy().encode_utf16().count())
        })?;
        Ok(u32::try_from(units).unwrap_or(u32::MAX))
    }

    /// `count` code units from `offset`, fewer at the end of the data.
    #[operation]
    fn substring_data<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        offset: u32,
        count: u32,
    ) -> JsResult<DomString> {
        let units = units::<R>(s, this.id)?;
        let (start, end) = span::<R>(s, units.len(), offset, count)?;
        Ok(DomString::from_utf16(&units[start..end]))
    }

    #[operation]
    fn append_data<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, data: DomString) -> JsResult<()> {
        let length = units::<R>(s, this.id)?.len();
        replace_data_units::<R>(s, this.id, u32::try_from(length).unwrap_or(u32::MAX), 0, &data)
    }

    #[operation]
    fn insert_data<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        offset: u32,
        data: DomString,
    ) -> JsResult<()> {
        replace_data_units::<R>(s, this.id, offset, 0, &data)
    }

    #[operation]
    fn delete_data<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, offset: u32, count: u32) -> JsResult<()> {
        replace_data_units::<R>(s, this.id, offset, count, &DomString::default())
    }

    #[operation]
    fn replace_data<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        offset: u32,
        count: u32,
        data: DomString,
    ) -> JsResult<()> {
        replace_data_units::<R>(s, this.id, offset, count, &data)
    }

    #[attribute(readonly)]
    fn previous_element_sibling<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
    ) -> JsResult<Option<R::Object<'s>>> {
        let sibling = read::<R, _>(s, |doc| doc.previous_element_sibling(this.id))?;
        wrap_opt::<R>(s, sibling)
    }

    #[attribute(readonly)]
    fn next_element_sibling<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
    ) -> JsResult<Option<R::Object<'s>>> {
        let sibling = read::<R, _>(s, |doc| doc.next_element_sibling(this.id))?;
        wrap_opt::<R>(s, sibling)
    }

    #[operation]
    fn remove<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<()> {
        remove_node::<R>(s, this.id)
    }

    #[operation]
    fn before<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::before::<R>(s, this.id, nodes)
    }

    #[operation]
    fn after<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::after::<R>(s, this.id, nodes)
    }

    #[operation]
    fn replace_with<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::replace_with::<R>(s, this.id, nodes)
    }
}

pub struct Text;

// interface Text : CharacterData, without wholeText
#[interface(extends = CharacterData)]
impl Text {
    /// Moves the data from `offset` on into a new text node, after this one when it has a
    /// parent (DOM 4.11). Returns the new node.
    #[operation]
    fn split_text<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, offset: u32) -> JsResult<R::Object<'s>> {
        held::<R>(s, this.id)?;
        let units = units::<R>(s, this.id)?;
        let (start, _) = span::<R>(s, units.len(), offset, 0)?;
        let id = this.id;
        let new = change::<R, _>(s, |doc| {
            let document = doc.owner_document(id);
            let new = doc.create_text(document, DomString::from_utf16(&units[start..]));
            if let Some(parent) = doc.parent(id) {
                let next = doc.next_sibling(id);
                doc.pre_insert(new, parent, next)?;
            }
            doc.set_character_data(id, DomString::from_utf16(&units[..start]));
            Ok(new)
        })?;
        wrap::<R>(s, new)
    }
}

pub struct Comment;

// interface Comment : CharacterData
#[interface(extends = CharacterData)]
impl Comment {}

/// Runs a mutation and wraps the node it returns, or throws the `DOMException` it refused
/// with. `moved` are the nodes it takes from one tree to another, for [`settle`].
fn mutate<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    moved: &[NodeId],
    f: impl FnOnce(&mut dyn DomTree) -> Result<NodeId, MutationError>,
) -> JsResult<R::Object<'s>> {
    let id = change::<R, _>(s, f)?;
    settle::<R>(s, moved)?;
    crate::form::options_inserted::<R>(s, moved)?;
    crate::script::inserted::<R>(s, moved)?;
    // an image the page now has, such as one of a template's contents, has no request yet
    crate::image::request_in::<R>(s, moved)?;
    wrap::<R>(s, id)
}

/// The nodes inserting `node` moves: the node, or a fragment's children, which go without it.
fn inserted<'s, R: Runtime>(s: &mut R::Scope<'s>, node: NodeId) -> JsResult<Vec<NodeId>> {
    read::<R, _>(s, |doc| match doc.node_type(node) {
        NodeType::DocumentFragmentNode | NodeType::ShadowRootNode => doc.children(node).to_vec(),
        _ => vec![node],
    })
}

/// `ChildNode.remove()`: takes the node out of its parent, if it has one.
pub(crate) fn remove_node<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<()> {
    write::<R, _>(s, |doc| {
        if let Some(parent) = doc.parent(id) {
            // its own parent: nothing to refuse
            let _ = doc.pre_remove(id, parent);
        }
    })?;
    settle::<R>(s, &[id])
}

/// The data of character data node `id`, in UTF-16 code units.
fn units<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<Vec<u16>> {
    read::<R, _>(s, |doc| {
        doc.character_data(id).map(DomString::to_utf16).unwrap_or_default()
    })
}

/// The code units `offset..offset + count` of data `length` long, cut at its end; an
/// `IndexSizeError` when `offset` is past it.
fn span<'s, R: Runtime>(s: &mut R::Scope<'s>, length: usize, offset: u32, count: u32) -> JsResult<(usize, usize)> {
    let offset = usize::try_from(offset).unwrap_or(usize::MAX);
    if offset > length {
        return Err(dom_exception::throw::<R>(
            s,
            ErrorName::IndexSizeError,
            "the offset is past the end of the data",
        ));
    }
    let count = usize::try_from(count).unwrap_or(usize::MAX);
    Ok((offset, offset + count.min(length - offset)))
}

/// "Replace data" (DOM 4.10): `count` code units from `offset` make way for `data`.
fn replace_data_units<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    id: NodeId,
    offset: u32,
    count: u32,
    data: &DomString,
) -> JsResult<()> {
    let mut units = units::<R>(s, id)?;
    let (start, end) = span::<R>(s, units.len(), offset, count)?;
    units.splice(start..end, data.to_utf16());
    write::<R, _>(s, |doc| doc.set_character_data(id, DomString::from_utf16(&units)))
}

/// The root of `id`'s tree: up the parents only, so a shadow root or a template's contents is
/// a root of its own.
pub(crate) fn dom_root(doc: &dyn DomTree, id: NodeId) -> NodeId {
    let mut root = id;
    while let Some(parent) = doc.parent(root) {
        root = parent;
    }
    root
}

/// `id` and its ancestors, the root first.
fn ancestors(doc: &dyn DomTree, id: NodeId) -> Vec<NodeId> {
    let mut chain = vec![id];
    let mut at = id;
    while let Some(parent) = doc.parent(at) {
        chain.push(parent);
        at = parent;
    }
    chain.reverse();
    chain
}

/// `compareDocumentPosition` (DOM 4.4) without attributes, which are no nodes here.
fn document_position(doc: &dyn DomTree, this: NodeId, other: NodeId) -> u16 {
    if this == other {
        return 0;
    }
    let mine = ancestors(doc, this);
    let theirs = ancestors(doc, other);
    if mine[0] != theirs[0] {
        // any order, as long as it is the same each time
        let order = if other < this {
            Node::DOCUMENT_POSITION_PRECEDING
        } else {
            Node::DOCUMENT_POSITION_FOLLOWING
        };
        return Node::DOCUMENT_POSITION_DISCONNECTED | Node::DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC | order;
    }
    let common = mine.iter().zip(&theirs).take_while(|(a, b)| a == b).count();
    if common == theirs.len() {
        return Node::DOCUMENT_POSITION_CONTAINS | Node::DOCUMENT_POSITION_PRECEDING;
    }
    if common == mine.len() {
        return Node::DOCUMENT_POSITION_CONTAINED_BY | Node::DOCUMENT_POSITION_FOLLOWING;
    }
    // the two children of the last common ancestor that lead to each
    let siblings = doc.children(mine[common - 1]);
    let index = |id: NodeId| siblings.iter().position(|&c| c == id);
    if index(theirs[common]) < index(mine[common]) {
        Node::DOCUMENT_POSITION_PRECEDING
    } else {
        Node::DOCUMENT_POSITION_FOLLOWING
    }
}

/// "A node equals another" (DOM 4.4), without recursion: a deep tree must not run out of
/// stack.
fn equal_nodes(doc: &dyn DomTree, a: NodeId, b: NodeId) -> bool {
    let mut pairs = vec![(a, b)];
    while let Some((a, b)) = pairs.pop() {
        let kind = doc.node_type(a);
        if kind != doc.node_type(b) {
            return false;
        }
        let same = match kind {
            NodeType::DocTypeNode => doc.doctype(a) == doc.doctype(b),
            NodeType::ElementNode => {
                let names = doc.attribute_names(a);
                doc.namespace(a) == doc.namespace(b)
                    && doc.local_name(a) == doc.local_name(b)
                    && names.len() == doc.attribute_names(b).len()
                    && names
                        .iter()
                        .all(|name| doc.get_attribute(a, name) == doc.get_attribute(b, name))
            }
            NodeType::TextNode | NodeType::CommentNode => doc.character_data(a) == doc.character_data(b),
            NodeType::DocumentNode | NodeType::DocumentFragmentNode | NodeType::ShadowRootNode => true,
        };
        let (left, right) = (doc.children(a), doc.children(b));
        if !same || left.len() != right.len() {
            return false;
        }
        pairs.extend(left.iter().copied().zip(right.iter().copied()));
    }
    true
}

/// `normalize()` below `id` (DOM 4.4). Returns the text nodes it took out.
fn normalize_below(doc: &mut dyn DomTree, id: NodeId) -> Vec<NodeId> {
    let mut removed = Vec::new();
    let mut stack: Vec<NodeId> = doc.children(id).iter().rev().copied().collect();
    while let Some(node) = stack.pop() {
        if doc.node_type(node) != NodeType::TextNode {
            stack.extend(doc.children(node).iter().rev());
            continue;
        }
        // a text node an earlier run took out has no parent
        let Some(parent) = doc.parent(node) else { continue };
        if doc.character_data(node).is_none_or(DomString::is_empty) {
            let _ = doc.pre_remove(node, parent);
            removed.push(node);
            continue;
        }
        let mut run = Vec::new();
        let mut next = doc.next_sibling(node);
        while let Some(sibling) = next.filter(|&n| doc.node_type(n) == NodeType::TextNode) {
            run.push(sibling);
            next = doc.next_sibling(sibling);
        }
        if run.is_empty() {
            continue;
        }
        let data = {
            let mut parts = vec![node];
            parts.extend_from_slice(&run);
            DomString::concat(parts.iter().filter_map(|&n| doc.character_data(n)))
        };
        doc.set_character_data(node, data);
        // from the last, which a child list gives up without moving the others
        for sibling in run.into_iter().rev() {
            // its own parent: nothing to refuse
            let _ = doc.pre_remove(sibling, parent);
            removed.push(sibling);
        }
    }
    removed
}

/// `nodeType` for a node of `node_type`.
pub(crate) fn node_type_value(node_type: NodeType) -> u16 {
    match node_type {
        NodeType::ElementNode => Node::ELEMENT_NODE,
        NodeType::TextNode => Node::TEXT_NODE,
        NodeType::CommentNode => Node::COMMENT_NODE,
        NodeType::DocumentNode => Node::DOCUMENT_NODE,
        NodeType::DocTypeNode => Node::DOCUMENT_TYPE_NODE,
        NodeType::ShadowRootNode | NodeType::DocumentFragmentNode => Node::DOCUMENT_FRAGMENT_NODE,
    }
}
