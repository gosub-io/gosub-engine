//! `Node` and the interfaces of the nodes that are not elements or documents: DOM 4.4,
//! 4.6 (`DocumentType`), 4.10 (`CharacterData`), 4.11 (`Text`) and 4.14 (`Comment`).

use std::pin::Pin;

use gosub_html5::document::mutation::MutationError;
use gosub_interface::node::NodeType;
use gosub_js::{DomString, Embeds, JsResult, Runtime, Scope, Traced, ValueKind};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_macros::{interface, Trace};
use gosub_shared::node::NodeId;

use crate::event::{EventTarget, EventTargetData};
use crate::node_list::{NodeList, NodeListData};
use crate::realm::{change, node_of, read, wrap, wrap_opt, write};
use crate::tree::DomTree;

/// What every node's wrapper carries: `Node` and all the interfaces below it share it.
#[derive(Trace)]
pub struct NodeData<R: Runtime> {
    target: EventTargetData<R>,
    #[trace(skip)]
    id: NodeId,
    /// `childNodes`, which is `[SameObject]`.
    child_nodes: Pin<Box<Traced<R>>>,
}

impl<R: Runtime> NodeData<R> {
    pub(crate) fn new(id: NodeId) -> Self {
        Self {
            target: EventTargetData::new(),
            id,
            child_nodes: Traced::boxed(),
        }
    }

    /// The node this wraps.
    pub fn id(&self) -> NodeId {
        self.id
    }
}

impl<R: Runtime> Embeds<EventTargetData<R>> for NodeData<R> {
    fn parent_data(&self) -> &EventTargetData<R> {
        &self.target
    }
}

pub struct Node;

// no comparison members yet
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

    #[attribute(readonly)]
    fn node_type<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<u16> {
        let node_type = read::<R, _>(s, |doc| doc.node_type(this.id))?;
        Ok(match node_type {
            NodeType::ElementNode => Self::ELEMENT_NODE,
            NodeType::TextNode => Self::TEXT_NODE,
            NodeType::CommentNode => Self::COMMENT_NODE,
            NodeType::DocumentNode => Self::DOCUMENT_NODE,
            NodeType::DocTypeNode => Self::DOCUMENT_TYPE_NODE,
            NodeType::ShadowRootNode => Self::DOCUMENT_FRAGMENT_NODE,
        })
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
            NodeType::ShadowRootNode => "#document-fragment".to_owned(),
        })
    }

    #[attribute(readonly)]
    fn is_connected<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        read::<R, _>(s, |doc| doc.is_connected(this.id))
    }

    /// `null` for the document itself.
    #[attribute(readonly)]
    fn owner_document<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let root = read::<R, _>(s, |doc| doc.root())?;
        wrap_opt::<R>(s, (this.id != root).then_some(root))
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
        s.new_instance::<NodeList>(NodeListData::children_of(this.id))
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
    fn node_value<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<String>> {
        read::<R, _>(s, |doc| doc.character_data(this.id).map(str::to_owned))
    }

    #[attribute]
    fn text_content<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<String>> {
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
        let value = value.map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
        write::<R, _>(s, |doc| {
            if doc.character_data(this.id).is_some() {
                doc.set_character_data(this.id, &value);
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
        let value = value.map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
        write::<R, _>(s, |doc| match doc.node_type(this.id) {
            NodeType::ElementNode | NodeType::ShadowRootNode => doc.replace_all_with_text(this.id, &value),
            NodeType::TextNode | NodeType::CommentNode => doc.set_character_data(this.id, &value),
            NodeType::DocumentNode | NodeType::DocTypeNode => {}
        })
    }

    #[operation]
    fn append_child<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        node: R::Object<'s>,
    ) -> JsResult<R::Object<'s>> {
        let node = node_of::<R>(s, node, "Node.appendChild: the node")?;
        mutate::<R>(s, |doc| doc.pre_insert(node, this.id, None))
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
        mutate::<R>(s, |doc| doc.pre_insert(node, this.id, child))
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
        mutate::<R>(s, |doc| doc.replace_child(child, node, this.id))
    }

    #[operation]
    fn remove_child<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        child: R::Object<'s>,
    ) -> JsResult<R::Object<'s>> {
        let child = node_of::<R>(s, child, "Node.removeChild: the child")?;
        mutate::<R>(s, |doc| doc.pre_remove(child, this.id))
    }

    /// A copy of this node, with its descendants when `subtree`. A document cannot be
    /// copied here: the copy would have to be a document of its own.
    #[operation]
    fn clone_node<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[optional(default = false)] subtree: bool,
    ) -> JsResult<R::Object<'s>> {
        let node_type = read::<R, _>(s, |doc| doc.node_type(this.id))?;
        match node_type {
            NodeType::ShadowRootNode => Err(dom_exception::throw::<R>(
                s,
                ErrorName::NotSupportedError,
                "a shadow root cannot be cloned",
            )),
            NodeType::DocumentNode => Err(dom_exception::throw::<R>(
                s,
                ErrorName::NotSupportedError,
                "cloning a document is not supported",
            )),
            _ => {
                let copy = write::<R, _>(s, |doc| doc.clone_node(this.id, subtree))?;
                wrap::<R>(s, copy)
            }
        }
    }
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
    fn data<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        read::<R, _>(s, |doc| doc.character_data(this.id).unwrap_or_default().to_owned())
    }

    /// `[LegacyNullToEmptyString]`, by hand: `null` is the empty string, not "null".
    fn set_data<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<()> {
        let value = match s.kind(value) {
            ValueKind::Null => String::new(),
            _ => s.to_dom_string(value)?.to_string_lossy().into_owned(),
        };
        write::<R, _>(s, |doc| doc.set_character_data(this.id, &value))
    }

    /// In UTF-16 code units, as a JS string counts them.
    #[attribute(readonly)]
    fn length<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<u32> {
        let units = read::<R, _>(s, |doc| {
            doc.character_data(this.id).unwrap_or_default().encode_utf16().count()
        })?;
        Ok(u32::try_from(units).unwrap_or(u32::MAX))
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
}

pub struct Text;

// interface Text : CharacterData
#[interface(extends = CharacterData)]
impl Text {}

pub struct Comment;

// interface Comment : CharacterData
#[interface(extends = CharacterData)]
impl Comment {}

/// Runs a mutation and wraps the node it returns, or throws the `DOMException` it refused
/// with.
fn mutate<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    f: impl FnOnce(&mut dyn DomTree) -> Result<NodeId, MutationError>,
) -> JsResult<R::Object<'s>> {
    let id = change::<R, _>(s, f)?;
    wrap::<R>(s, id)
}

/// `ChildNode.remove()`: takes the node out of its parent, if it has one.
pub(crate) fn remove_node<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<()> {
    write::<R, _>(s, |doc| {
        if let Some(parent) = doc.parent(id) {
            // its own parent: nothing to refuse
            let _ = doc.pre_remove(id, parent);
        }
    })
}
