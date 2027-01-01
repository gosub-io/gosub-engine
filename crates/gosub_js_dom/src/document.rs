//! `Document` (DOM 4.5, with HTML 3.1's additions) and `DocumentFragment` (DOM 4.7).

use gosub_html5::document::mutation::MutationError;
use gosub_html5::document::query::Collection;
use gosub_interface::node::NodeType;
use gosub_interface::script::DocumentReadiness;
use gosub_js::{DomString, JsResult, Runtime, Scope};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_api::location::Location;
use gosub_js_api::url::Url;
use gosub_js_macros::interface;
use gosub_shared::node::NodeId;

use crate::child_node;
use crate::event::{CustomEvent, Event, MouseEvent};
use crate::html_collection::HTMLCollectionData;
use crate::node::{Node, NodeData};
use crate::node_list::{NodeList, NodeListData};
use crate::parent_node;
use crate::realm::{self, change, held, node_of, read, settle, wrap, wrap_opt, write};
use crate::tree::DomTree;
use crate::ui_event::{FocusEvent, HashChangeEvent, KeyboardEvent};

pub struct Document;

// interface Document : Node, with ParentNode and NonElementParentNode
#[interface(extends = Node)]
impl Document {
    /// An HTML element named `local_name` in ASCII lower case (an HTML document is all there
    /// is). The options argument is not read.
    #[operation]
    fn create_element<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        local_name: DomString,
    ) -> JsResult<R::Object<'s>> {
        let local_name = local_name.to_string_lossy();
        held::<R>(s, this.id())?;
        if let Some(definition) = crate::custom::definition_for::<R>(s, this.id(), &local_name)? {
            return crate::custom::create::<R>(s, definition);
        }
        let element = change::<R, _>(s, |doc| doc.create_html_element(this.id(), &local_name))?;
        crate::script::created::<R>(s, element)?;
        wrap::<R>(s, element)
    }

    /// An element in `namespace`; its prefix is not kept, and `null` or `""` give an HTML
    /// element, as the document holds no element in no namespace. The options argument is not
    /// read.
    #[operation(name = "createElementNS")]
    fn create_element_ns<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        namespace: Option<DomString>,
        qualified_name: DomString,
    ) -> JsResult<R::Object<'s>> {
        let namespace = namespace.map(|namespace| namespace.to_string_lossy().into_owned());
        let qualified_name = qualified_name.to_string_lossy();
        held::<R>(s, this.id())?;
        let element = change::<R, _>(s, |doc| {
            doc.create_element_ns(this.id(), namespace.as_deref(), &qualified_name)
        })?;
        crate::script::created::<R>(s, element)?;
        wrap::<R>(s, element)
    }

    #[operation]
    fn create_text_node<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        data: DomString,
    ) -> JsResult<R::Object<'s>> {
        held::<R>(s, this.id())?;
        let text = write::<R, _>(s, |doc| doc.create_text(this.id(), data))?;
        wrap::<R>(s, text)
    }

    #[operation]
    fn create_comment<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        data: DomString,
    ) -> JsResult<R::Object<'s>> {
        held::<R>(s, this.id())?;
        let comment = write::<R, _>(s, |doc| doc.create_comment(this.id(), data))?;
        wrap::<R>(s, comment)
    }

    #[operation]
    fn create_document_fragment<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        held::<R>(s, this.id())?;
        let fragment = write::<R, _>(s, |doc| doc.create_document_fragment(this.id()))?;
        wrap::<R>(s, fragment)
    }

    /// A `TreeWalker` at `root` (DOM 6.2).
    #[operation]
    fn create_tree_walker<'s, R: Runtime>(
        _this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        root: R::Object<'s>,
        #[optional(default = 0xFFFF_FFFF)] what_to_show: u32,
        #[optional] filter: Option<R::Value<'s>>,
    ) -> JsResult<R::Object<'s>> {
        crate::tree_walker::create::<R>(s, root, what_to_show, filter)
    }

    /// DOM 4.5: takes `node` out of its parent and makes this document the node document of it
    /// and its descendants. A template's contents stay with their template.
    #[operation]
    fn adopt_node<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        node: R::Object<'s>,
    ) -> JsResult<R::Object<'s>> {
        let id = node_of::<R>(s, node, "Document.adoptNode: the node")?;
        held::<R>(s, this.id())?;
        held::<R>(s, id)?;
        let (node_type, host) = read::<R, _>(s, |doc| (doc.node_type(id), doc.fragment_host(id)))?;
        match node_type {
            NodeType::DocumentNode => {
                let message = "Document.adoptNode: a document cannot be adopted";
                return Err(dom_exception::throw::<R>(s, ErrorName::NotSupportedError, message));
            }
            NodeType::ShadowRootNode => {
                let message = "Document.adoptNode: a shadow root cannot be adopted";
                return Err(dom_exception::throw::<R>(s, ErrorName::HierarchyRequestError, message));
            }
            NodeType::DocumentFragmentNode if host.is_some() => return Ok(node),
            _ => {}
        }
        crate::node::remove_node::<R>(s, id)?;
        write::<R, _>(s, |doc| doc.adopt(id, this.id()))?;
        Ok(node)
    }

    /// DOM 4.5: a copy of `node` whose node document is this one, with its descendants when
    /// `subtree`.
    #[operation]
    fn import_node<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        node: R::Object<'s>,
        #[optional(default = false)] subtree: bool,
    ) -> JsResult<R::Object<'s>> {
        let id = node_of::<R>(s, node, "Document.importNode: the node")?;
        held::<R>(s, this.id())?;
        held::<R>(s, id)?;
        let node_type = read::<R, _>(s, |doc| doc.node_type(id))?;
        if matches!(node_type, NodeType::DocumentNode | NodeType::ShadowRootNode) {
            let message = "Document.importNode: a document or a shadow root cannot be imported";
            return Err(dom_exception::throw::<R>(s, ErrorName::NotSupportedError, message));
        }
        let copy = crate::node::copy_node::<R>(s, id, subtree, Some(this.id()))?;
        wrap::<R>(s, copy)
    }

    /// DOM 4.5: an event of the interface `interface` names, ASCII case-insensitive, of type
    /// `""`. `UIEvent` and `UIEvents` give an `Event`, as there is no `UIEvent` yet. A name
    /// the table does not have, or whose interface the realm lacks, is a `NotSupportedError`.
    #[operation]
    fn create_event<'s, R: Runtime>(
        _this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        interface: DomString,
    ) -> JsResult<R::Object<'s>> {
        let name = interface.to_string_lossy();
        let named = |names: &[&str]| names.iter().any(|wanted| name.eq_ignore_ascii_case(wanted));
        let constructor = if named(&["event", "events", "htmlevents", "svgevents", "uievent", "uievents"]) {
            s.constructor::<Event>()?
        } else if named(&["customevent"]) {
            s.constructor::<CustomEvent>()?
        } else if named(&["focusevent"]) {
            s.constructor::<FocusEvent>()?
        } else if named(&["hashchangeevent"]) {
            s.constructor::<HashChangeEvent>()?
        } else if named(&["keyboardevent"]) {
            s.constructor::<KeyboardEvent>()?
        } else if named(&["mouseevent", "mouseevents"]) {
            s.constructor::<MouseEvent>()?
        } else {
            let message = format!("Document.createEvent: '{name}' is not an event interface");
            return Err(dom_exception::throw::<R>(s, ErrorName::NotSupportedError, &message));
        };
        let kind = s.string("")?;
        s.construct(constructor, &[kind.into()])
    }

    #[attribute(readonly)]
    fn doctype<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let doctype = read::<R, _>(s, |doc| doc.doctype_node(this.id()))?;
        wrap_opt::<R>(s, doctype)
    }

    #[attribute(readonly)]
    fn document_element<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let element = read::<R, _>(s, |doc| doc.document_element(this.id()))?;
        wrap_opt::<R>(s, element)
    }

    #[attribute(readonly)]
    fn head<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let head = read::<R, _>(s, |doc| doc.head(this.id()))?;
        wrap_opt::<R>(s, head)
    }

    /// The focused element, else the body (HTML 6.6.4; no iframes, no shadow trees).
    #[attribute(readonly)]
    fn active_element<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let active = crate::focus::active_element::<R>(s, this.id())?;
        wrap_opt::<R>(s, active)
    }

    #[attribute]
    fn body<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let body = read::<R, _>(s, |doc| doc.body(this.id()))?;
        wrap_opt::<R>(s, body)
    }

    /// The text of the first `title` element in the document, with ASCII whitespace stripped
    /// and collapsed (HTML 3.1.3). An SVG document's title is not looked for.
    #[attribute]
    fn title<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        read::<R, _>(s, |doc| {
            let Some(title) = title_element(doc, this.id()) else {
                return DomString::default();
            };
            let text = DomString::concat(doc.children(title).iter().filter_map(|&child| doc.text(child)));
            DomString::join(&text.split_ascii_whitespace().collect::<Vec<_>>(), " ")
        })
    }

    /// Replaces the children of the first `title` element with the text, or puts a new
    /// `title` with it at the end of `head` when there is none (HTML 3.1.3). Without either
    /// nothing changes. An SVG document element is not handled.
    fn set_title<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        let document = this.id();
        held::<R>(s, document)?;
        let former = change::<R, _>(s, |doc| {
            let title = match title_element(doc, document) {
                Some(title) => title,
                None => {
                    let Some(head) = doc.head(document) else {
                        return Ok(Vec::new());
                    };
                    let title = doc.create_html_element(document, "title")?;
                    doc.pre_insert(title, head, None)?;
                    title
                }
            };
            let former = doc.children(title).to_vec();
            doc.replace_all_with_text(title, value);
            Ok(former)
        })?;
        settle::<R>(s, &former)
    }

    /// The document's cookies as a script sees them (HTML 3.1.6). The cookie jar does not
    /// reach the realm yet, so this is what a cookie-averse document gives: the empty string,
    /// and a set that does nothing.
    #[attribute]
    fn cookie<R: Runtime>(_this: &NodeData<R>) -> String {
        String::new()
    }

    fn set_cookie<R: Runtime>(_this: &NodeData<R>, _value: DomString) {}

    /// "loading" while the realm's document is parsed, "interactive" once it is and
    /// "complete" after its deferred scripts ran (HTML 3.1.1). Any other document is
    /// "complete".
    #[attribute(readonly)]
    fn ready_state<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        let root = read::<R, _>(s, |doc| doc.root())?;
        let readiness = if this.id() == root {
            realm::readiness::<R>(s)?
        } else {
            DocumentReadiness::Complete
        };
        Ok(match readiness {
            DocumentReadiness::Loading => "loading",
            DocumentReadiness::Interactive => "interactive",
            DocumentReadiness::Complete => "complete",
        }
        .to_owned())
    }

    /// The window's `location` for the realm's document (HTML 7.2.4), null for any other
    /// document and in a realm the host gave no `location`.
    #[attribute(readonly)]
    fn location<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let root = read::<R, _>(s, |doc| doc.root())?;
        if this.id() != root {
            return Ok(None);
        }
        // the host's `location` is unforgeable; in a realm without one a script may have put
        // anything there, so only a `Location` counts
        let global = s.global();
        let location = s.get(global, "location")?;
        Ok(s.as_object(location)
            .filter(|&object| s.unwrap::<Location>(object).is_some()))
    }

    /// The window of the realm's document (HTML 7.2.2.2, "browsing context"), null for any
    /// other: a document a script made has none.
    #[attribute(readonly)]
    fn default_view<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let root = read::<R, _>(s, |doc| doc.root())?;
        Ok((this.id() == root).then(|| s.global()))
    }

    /// "visible" for the realm's document, which is shown; "hidden" for any other, which has
    /// no browsing context (HTML 6.2).
    #[attribute(readonly)]
    fn visibility_state<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        let shown = is_realms::<R>(s, this.id())?;
        Ok(if shown { "visible" } else { "hidden" }.to_owned())
    }

    #[attribute(readonly)]
    fn hidden<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        Ok(!is_realms::<R>(s, this.id())?)
    }

    /// The URL of the document that led here (HTML 3.1.2). The navigation's referrer does not
    /// reach the document, so this is what a document reached without one gives.
    #[attribute(readonly)]
    fn referrer<R: Runtime>(_this: &NodeData<R>) -> String {
        String::new()
    }

    /// The script element whose script runs now, null between scripts, in a listener or a
    /// timer (HTML 3.1.3).
    #[attribute(readonly)]
    fn current_script<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        if !is_realms::<R>(s, this.id())? {
            return Ok(None);
        }
        let current = realm::dom::<R>(s)?.current_script();
        let current = match current {
            Some(id) => read::<R, _>(s, |doc| doc.has_node(id).then_some(id))?,
            None => None,
        };
        wrap_opt::<R>(s, current)
    }

    /// The document's URL (DOM 4.5), "about:blank" for one without, and for a document a
    /// script made.
    #[attribute(readonly, name = "URL")]
    fn url<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        document_url::<R>(s, this.id())
    }

    #[attribute(readonly, name = "documentURI")]
    fn document_uri<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        document_url::<R>(s, this.id())
    }

    /// The host of the document's URL, without a port; "" for a URL without one (HTML
    /// 7.1.5.1).
    #[attribute]
    fn domain<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        let url = document_url::<R>(s, this.id())?;
        Ok(Url::parse(&url, None)
            .map(|url| url.hostname().to_owned())
            .unwrap_or_default())
    }

    /// HTML 7.1.5.1: a value that is not the domain or a suffix of it after a dot is a
    /// `SecurityError`, and so is any value for a URL without a host. One that is changes
    /// nothing: the document's agent cluster is origin-keyed, the step that returns before the
    /// origin is set. The public suffix list is not checked, so a public suffix (`com`) is let
    /// through as a suffix.
    fn set_domain<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        let url = document_url::<R>(s, this.id())?;
        let domain = Url::parse(&url, None)
            .map(|url| url.hostname().to_owned())
            .unwrap_or_default();
        let value = value.to_ascii_lowercase().to_string_lossy().into_owned();
        let suffix = !value.is_empty()
            && domain
                .strip_suffix(value.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'));
        if domain.is_empty() || !suffix {
            return Err(dom_exception::throw::<R>(
                s,
                ErrorName::SecurityError,
                &format!("'{value}' is not a suffix of the document's domain"),
            ));
        }
        Ok(())
    }

    /// "BackCompat" in quirks mode, "CSS1Compat" otherwise (DOM 4.5).
    #[attribute(readonly)]
    fn compat_mode<'s, R: Runtime>(_this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        let quirks = read::<R, _>(s, |doc| doc.quirks())?;
        Ok(if quirks { "BackCompat" } else { "CSS1Compat" }.to_owned())
    }

    /// The document's encoding (DOM 4.5). Which one the page was decoded with does not reach
    /// the document; pages are UTF-8 nearly always, and a document a script made always is.
    #[attribute(readonly)]
    fn character_set<R: Runtime>(_this: &NodeData<R>) -> String {
        "UTF-8".to_owned()
    }

    #[attribute(readonly)]
    fn charset<R: Runtime>(_this: &NodeData<R>) -> String {
        "UTF-8".to_owned()
    }

    #[attribute(readonly)]
    fn input_encoding<R: Runtime>(_this: &NodeData<R>) -> String {
        "UTF-8".to_owned()
    }

    /// Whether the document is where the user's input goes (HTML 6.6.5): the realm's document,
    /// the page shown; not a document a script made.
    #[operation]
    fn has_focus<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        is_realms::<R>(s, this.id())
    }

    /// The element that scrolls the viewport (CSSOM View 5): the body in quirks mode, the
    /// document element otherwise. In quirks mode a body that is potentially scrollable should
    /// give null; whether it is is not asked.
    #[attribute(readonly)]
    fn scrolling_element<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let element = read::<R, _>(s, |doc| {
            if doc.quirks() {
                doc.body(this.id()).filter(|&body| doc.is_html_named(body, "body"))
            } else {
                doc.document_element(this.id())
            }
        })?;
        wrap_opt::<R>(s, element)
    }

    /// The document's `form` elements, live (HTML 3.1.4).
    #[attribute(readonly)]
    fn forms<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        realm::collection::<R>(s, HTMLCollectionData::of(this.id(), Collection::HtmlNamed(&["form"])))
    }

    #[attribute(readonly)]
    fn images<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        realm::collection::<R>(s, HTMLCollectionData::of(this.id(), Collection::HtmlNamed(&["img"])))
    }

    #[attribute(readonly)]
    fn scripts<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        realm::collection::<R>(s, HTMLCollectionData::of(this.id(), Collection::HtmlNamed(&["script"])))
    }

    /// The `a` and `area` elements with an `href`, live.
    #[attribute(readonly)]
    fn links<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        realm::collection::<R>(s, HTMLCollectionData::of(this.id(), Collection::Links))
    }

    /// The HTML elements whose `name` attribute is `element_name`, as a live `NodeList`
    /// (HTML 3.1.4).
    #[operation]
    fn get_elements_by_name<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        element_name: DomString,
    ) -> JsResult<R::Object<'s>> {
        // a name that is not valid text is no element's
        let collection = element_name
            .as_str()
            .map_or(Collection::Nothing, |name| Collection::Name(name.to_owned()));
        let owner = wrap::<R>(s, this.id())?;
        let list = s.new_instance::<NodeList>(NodeListData::elements(this.id(), collection))?;
        if let Some(data) = s.unwrap::<NodeList>(list) {
            data.hold(s, owner);
        }
        Ok(list)
    }

    /// No editing commands are supported, so none is run (HTML's `execCommand`, obsolete):
    /// false.
    #[operation]
    fn exec_command<R: Runtime>(
        _this: &NodeData<R>,
        _command_id: DomString,
        #[optional] _show_ui: Option<bool>,
        #[optional] _value: Option<DomString>,
    ) -> bool {
        false
    }

    /// An empty selection (see [`crate::selection`]).
    #[operation]
    fn get_selection<'s, R: Runtime>(_this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        crate::selection::get::<R>(s)
    }

    /// Puts a `body` or `frameset` element in place of the body element, or appends it to
    /// the document element when there is no body (HTML 3.1.4).
    fn set_body<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        value: Option<R::Object<'s>>,
    ) -> JsResult<()> {
        let new = match value {
            Some(value) => Some(node_of::<R>(s, value, "the new body")?),
            None => None,
        };
        let document = this.id();
        change::<R, _>(s, |doc| {
            let Some(new) = new.filter(|&new| doc.is_html_named(new, "body") || doc.is_html_named(new, "frameset"))
            else {
                return Err(MutationError::HierarchyRequest(
                    "the body must be a body or frameset element",
                ));
            };
            match doc.body(document) {
                Some(old) if old == new => Ok(()),
                Some(old) => {
                    let parent = doc.parent(old).unwrap_or(document);
                    doc.replace_child(old, new, parent).map(|_| ())
                }
                None => match doc.document_element(document) {
                    Some(html) => doc.pre_insert(new, html, None).map(|_| ()),
                    None => Err(MutationError::HierarchyRequest("the document has no document element")),
                },
            }
        })
    }

    /// The first element in tree order with id `element_id`, compared code unit for code
    /// unit, so an id with a lone surrogate finds the element `el.id` reads it from.
    #[operation]
    fn get_element_by_id<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        element_id: DomString,
    ) -> JsResult<Option<R::Object<'s>>> {
        let found = read::<R, _>(s, |doc| doc.element_by_id(this.id(), &element_id))?;
        wrap_opt::<R>(s, found)
    }

    #[attribute(readonly)]
    fn first_element_child<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
    ) -> JsResult<Option<R::Object<'s>>> {
        let child = read::<R, _>(s, |doc| doc.first_element_child(this.id()))?;
        wrap_opt::<R>(s, child)
    }

    #[attribute(readonly)]
    fn last_element_child<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let child = read::<R, _>(s, |doc| doc.last_element_child(this.id()))?;
        wrap_opt::<R>(s, child)
    }

    #[attribute(readonly)]
    fn child_element_count<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<u32> {
        let count = read::<R, _>(s, |doc| doc.child_element_count(this.id()))?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    #[attribute(readonly)]
    fn children<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        realm::children::<R>(s, this)
    }

    #[operation]
    fn prepend<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::prepend::<R>(s, this.id(), nodes)
    }

    #[operation]
    fn append<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::append::<R>(s, this.id(), nodes)
    }

    #[operation]
    fn replace_children<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::replace_children::<R>(s, this.id(), nodes)
    }

    #[operation]
    fn query_selector<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        selectors: DomString,
    ) -> JsResult<Option<R::Object<'s>>> {
        parent_node::query_selector::<R>(s, this.id(), &selectors)
    }

    #[operation]
    fn query_selector_all<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        selectors: DomString,
    ) -> JsResult<R::Object<'s>> {
        parent_node::query_selector_all::<R>(s, this.id(), &selectors)
    }

    #[operation]
    fn get_elements_by_tag_name<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        qualified_name: DomString,
    ) -> JsResult<R::Object<'s>> {
        parent_node::elements_by_tag_name::<R>(s, this.id(), &qualified_name)
    }

    #[operation]
    fn get_elements_by_class_name<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        class_names: DomString,
    ) -> JsResult<R::Object<'s>> {
        parent_node::elements_by_class_name::<R>(s, this.id(), &class_names)
    }
}

pub struct DocumentFragment;

// interface DocumentFragment : Node, with ParentNode and NonElementParentNode
#[interface(extends = Node)]
impl DocumentFragment {
    /// An empty fragment of the page's document (DOM 4.7: the current global object's
    /// associated Document). Made through `wrap`, so it is the one wrapper of its node.
    #[constructor]
    fn constructor<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        let fragment = write::<R, _>(s, |doc| {
            let page = doc.root();
            doc.create_document_fragment(page)
        })?;
        wrap::<R>(s, fragment)
    }

    #[attribute(readonly)]
    fn first_element_child<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
    ) -> JsResult<Option<R::Object<'s>>> {
        let child = read::<R, _>(s, |doc| doc.first_element_child(this.id()))?;
        wrap_opt::<R>(s, child)
    }

    #[attribute(readonly)]
    fn last_element_child<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<R::Object<'s>>> {
        let child = read::<R, _>(s, |doc| doc.last_element_child(this.id()))?;
        wrap_opt::<R>(s, child)
    }

    #[attribute(readonly)]
    fn child_element_count<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<u32> {
        let count = read::<R, _>(s, |doc| doc.child_element_count(this.id()))?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    #[attribute(readonly)]
    fn children<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        realm::children::<R>(s, this)
    }

    #[operation]
    fn prepend<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::prepend::<R>(s, this.id(), nodes)
    }

    #[operation]
    fn append<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::append::<R>(s, this.id(), nodes)
    }

    #[operation]
    fn replace_children<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[variadic] nodes: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        child_node::replace_children::<R>(s, this.id(), nodes)
    }

    #[operation]
    fn query_selector<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        selectors: DomString,
    ) -> JsResult<Option<R::Object<'s>>> {
        parent_node::query_selector::<R>(s, this.id(), &selectors)
    }

    #[operation]
    fn query_selector_all<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        selectors: DomString,
    ) -> JsResult<R::Object<'s>> {
        parent_node::query_selector_all::<R>(s, this.id(), &selectors)
    }
}

/// The first HTML `title` element in tree order under `document`.
fn title_element(doc: &dyn DomTree, document: NodeId) -> Option<NodeId> {
    let mut stack = doc.children(document).to_vec();
    stack.reverse();
    while let Some(node) = stack.pop() {
        if doc.is_html_named(node, "title") {
            return Some(node);
        }
        stack.extend(doc.children(node).iter().rev());
    }
    None
}

/// Whether `document` is the realm's document, the one its window shows.
fn is_realms<'s, R: Runtime>(s: &mut R::Scope<'s>, document: NodeId) -> JsResult<bool> {
    Ok(read::<R, _>(s, |doc| doc.root())? == document)
}

/// The URL of `document`: for the realm's document the window's `location`, which follows
/// `pushState`, `replaceState` and fragment navigations (HTML 7.4.6.4, "URL and history update
/// steps"), else the URL it was loaded from; "about:blank" for any other or one without.
fn document_url<'s, R: Runtime>(s: &mut R::Scope<'s>, document: NodeId) -> JsResult<String> {
    if !is_realms::<R>(s, document)? {
        return Ok("about:blank".to_owned());
    }
    if let Some(url) = gosub_js_api::location::current::<R>(s)? {
        return Ok(url.href().to_owned());
    }
    let url = read::<R, _>(s, |doc| doc.url())?;
    Ok(url.unwrap_or_else(|| "about:blank".to_owned()))
}
