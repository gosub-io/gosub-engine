//! The stylesheets of `<style>` elements after a script changed them (HTML 4.2.6, "update a
//! style block"): a `<style>` a script inserts, removes, or gives other text or another
//! `media` gets its sheet made, dropped or made again.
//!
//! The parser adds the sheet of each `<style>` it closes; it says which element the sheet is
//! of, so a later change finds it. Only a `<style>`'s own text children make its sheet, so a
//! change below one of them changes nothing. A sheet a script's `<style>` gets is put after
//! the sheet of the `<style>` before it in tree order, else before the one after it, else
//! last. Its `@import`s are not fetched.

use gosub_interface::config::HasDocument;
use gosub_interface::css3::{CssOrigin, CssSystem};
use gosub_interface::document::Document;
use gosub_interface::node::NodeType;
use gosub_shared::config::{Context, ParserConfig};
use gosub_shared::node::NodeId;

use crate::document::document_impl::DocumentImpl;
use crate::node::HTML_NAMESPACE;

/// What a `<style>` element's sheet was made from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StyleSource {
    pub(crate) element: NodeId,
    text: String,
    media: Option<String>,
}

impl<C: HasDocument<Document = Self>> DocumentImpl<C> {
    /// Adds the sheet of `<style>` element `element`, as it is now.
    pub(crate) fn add_style_element_sheet(&mut self, element: NodeId, sheet: <C::CssSystem as CssSystem>::Stylesheet) {
        let source = self.style_source(element);
        self.stylesheets.push(sheet);
        self.pad_style_sources();
        if let Some(last) = self.style_sources.last_mut() {
            *last = Some(source);
        }
    }

    /// Whether `node` is a `<style>` element or holds one, also in a shadow tree below it:
    /// inserting or removing it may change a sheet.
    pub fn holds_style(&self, node: NodeId) -> bool {
        let mut stack = vec![node];
        while let Some(id) = stack.pop() {
            if !self.contains(id) {
                continue;
            }
            if self.is_style(id) {
                return true;
            }
            stack.extend(self.children(id).iter().copied());
            stack.extend(self.shadow_root(id));
        }
        false
    }

    /// Whether `id` is an HTML `<style>` element.
    pub fn is_style(&self, id: NodeId) -> bool {
        self.node_type(id) == NodeType::ElementNode
            && self.tag_name(id) == Some("style")
            && self.namespace(id).is_none_or(|ns| ns == HTML_NAMESPACE)
    }

    /// The `<style>` elements of the document and its shadow trees, in tree order.
    fn style_elements(&self) -> Vec<NodeId> {
        let mut found = Vec::new();
        let mut stack = vec![self.root()];
        while let Some(id) = stack.pop() {
            if self.is_style(id) {
                found.push(id);
                continue;
            }
            stack.extend(self.children(id).iter().rev().copied());
            if let Some(shadow) = self.shadow_root(id) {
                stack.push(shadow);
            }
        }
        found
    }

    fn style_source(&self, element: NodeId) -> StyleSource {
        let text = self
            .children(element)
            .iter()
            .filter_map(|&child| self.text_value(child))
            .collect();
        StyleSource {
            element,
            text,
            media: self.attribute(element, "media").map(str::to_owned),
        }
    }

    /// `style_sources` as long as `stylesheets`: a sheet added past it is of no `<style>`.
    fn pad_style_sources(&mut self) {
        let len = self.stylesheets.len();
        self.style_sources.resize(len, None);
    }

    /// Brings the sheets of the document's `<style>` elements up to date: one for each that
    /// has none, made again for one whose text or `media` changed, none for one that is gone.
    pub fn update_style_sheets(&mut self) {
        self.pad_style_sources();
        let elements = self.style_elements();

        // sheets of elements gone from the document, or changed since they were made
        let mut index = 0;
        while index < self.stylesheets.len() {
            let stale = match &self.style_sources[index] {
                Some(source) => !elements.contains(&source.element) || *source != self.style_source(source.element),
                None => false,
            };
            if stale {
                self.stylesheets.remove(index);
                self.style_sources.remove(index);
            } else {
                index += 1;
            }
        }

        for (order, &element) in elements.iter().enumerate() {
            let has_sheet = self
                .style_sources
                .iter()
                .any(|source| source.as_ref().is_some_and(|source| source.element == element));
            if has_sheet {
                continue;
            }
            let source = self.style_source(element);
            let Some(sheet) = self.parse_style(element, &source) else {
                continue;
            };
            let position = self.position_for(&elements, order);
            self.stylesheets.insert(position, sheet);
            self.style_sources.insert(position, Some(source));
        }
    }

    /// Where the sheet of `elements[order]` goes: after the sheet of a `<style>` before it,
    /// else before that of one after it, else last.
    fn position_for(&self, elements: &[NodeId], order: usize) -> usize {
        let at = |element: NodeId| {
            self.style_sources
                .iter()
                .position(|source| source.as_ref().is_some_and(|source| source.element == element))
        };
        if let Some(before) = elements[..order].iter().rev().find_map(|&element| at(element)) {
            return before + 1;
        }
        if let Some(after) = elements[order + 1..].iter().find_map(|&element| at(element)) {
            return after;
        }
        self.stylesheets.len()
    }

    fn parse_style(&self, element: NodeId, source: &StyleSource) -> Option<<C::CssSystem as CssSystem>::Stylesheet> {
        let url = match self.url() {
            Some(url) => format!("{url}#inline"),
            None => "<unknown>#inline".into(),
        };
        let config = ParserConfig {
            context: Context::Stylesheet,
            location: Default::default(),
            source: Some(url.clone()),
            ignore_errors: true,
            match_values: false,
        };
        let mut sheet = C::CssSystem::parse_str(&source.text, config, CssOrigin::Author, &url).ok()?;
        if let Some(media) = &source.media {
            C::CssSystem::set_stylesheet_media(&mut sheet, media);
        }
        let mut root = element;
        while let Some(parent) = self.parent(root) {
            root = parent;
        }
        let scope = (self.node_type(root) == NodeType::ShadowRootNode).then_some(root);
        C::CssSystem::set_stylesheet_scope(&mut sheet, scope);
        Some(sheet)
    }
}
