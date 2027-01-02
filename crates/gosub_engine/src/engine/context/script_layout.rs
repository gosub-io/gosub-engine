//! What a page's scripts read of its layout ([`LayoutQuery`]): the viewport, and the computed
//! values `getComputedStyle` reports.
//!
//! One is made for each call the document is lent for, and the styles it resolved go with it.
//! The scripts change the document during the call, so each read checks that the styles it
//! kept are still of the document as it is now; a change since throws them all away. What the
//! user did (`:hover`, `:focus`) is taken as it was when the call began.

use std::collections::HashMap;

use gosub_interface::config::ModuleConfiguration;
use gosub_interface::css3::{CssProperty as _, CssPropertyMap as _};
use gosub_interface::script::{LayoutQuery, ScriptViewport};
use gosub_interface::style::Display;

use super::*;

type Map<C> = <<C as ModuleConfiguration>::CssSystem as CssSystem>::PropertyMap;
type Sheet<C> = <<C as ModuleConfiguration>::CssSystem as CssSystem>::Stylesheet;

/// An element's resolved cascade, and whether it is its own (`false`: its parent's, for an
/// element the cascade has nothing for).
type Resolved<C> = (Option<Arc<Map<C>>>, bool);

/// The layout query a document's owner lends its scripts: the [`DocumentState`] for a call
/// after the parse, the parse itself for the scripts it runs.
pub(crate) struct ScriptLayout<C: RenderConfiguration> {
    viewport: ScriptViewport,
    /// What `@media` and the viewport units resolve against.
    environment: MediaEnvironment,
    /// The interaction as it was when the call began.
    interaction: InteractionSnapshot,
    /// The user-agent sheet, for a document that does not have it yet: one being parsed.
    user_agent: Option<Sheet<C>>,
    styles: Styles<C>,
}

/// The resolved cascade of each element read, and of what document state.
struct Styles<C: RenderConfiguration> {
    /// The document, by address, and its counts of changes: other values mean other styles.
    stamp: Option<(usize, u64, u64, usize)>,
    /// Each element read and its ancestors.
    elements: HashMap<NodeId, Resolved<C>>,
    /// The user-agent sheet and the document's, when there is a user-agent sheet to add.
    sheets: Option<Vec<Sheet<C>>>,
}

impl<C: RenderConfiguration> ScriptLayout<C> {
    pub(crate) fn new(
        viewport: ScriptViewport,
        environment: MediaEnvironment,
        interaction: InteractionSnapshot,
    ) -> Self {
        Self {
            viewport,
            environment,
            interaction,
            user_agent: None,
            styles: Styles {
                stamp: None,
                elements: HashMap::new(),
                sheets: None,
            },
        }
    }

    /// The layout of a document being parsed in `environment`: unscrolled, nothing hovered or
    /// focused, and styled with the user-agent sheet the parse adds to it at the end.
    pub(crate) fn for_parse(environment: MediaEnvironment) -> Self {
        let viewport = ScriptViewport {
            width: f64::from(environment.width),
            height: f64::from(environment.height),
            scroll_x: 0.0,
            scroll_y: 0.0,
            device_pixel_ratio: f64::from(environment.device_pixel_ratio),
            screen_width: f64::from(environment.device_width),
            screen_height: f64::from(environment.device_height),
        };
        let mut layout = Self::new(viewport, environment, InteractionSnapshot::default());
        layout.user_agent = Some(<C::CssSystem as CssSystem>::load_default_useragent_stylesheet());
        layout
    }

    /// Drops what was resolved for another state of the document.
    fn check(&mut self, doc: &EngineDocument<C>) {
        let stamp = (
            std::ptr::from_ref(doc) as usize,
            doc.changes(),
            doc.data_changes(),
            doc.stylesheets().len(),
        );
        if self.styles.stamp == Some(stamp) {
            return;
        }
        self.styles.stamp = Some(stamp);
        self.styles.elements.clear();
        // a script may replace a sheet without changing how many there are
        self.styles.sheets = self.user_agent.as_ref().map(|user_agent| {
            let mut sheets = vec![user_agent.clone()];
            sheets.extend(doc.stylesheets().iter().cloned());
            sheets
        });
    }

    /// The resolved cascade of `id`, top down from the nearest element whose map is kept, and
    /// whether it is its own: an element the cascade has nothing for (a `<script>`) has its
    /// parent's.
    fn element_style(&mut self, doc: &EngineDocument<C>, id: NodeId) -> Resolved<C> {
        let mut chain = Vec::new();
        let mut resolved = None;
        let mut current = Some(id);
        while let Some(node) = current {
            if doc.node_type(node) == NodeType::ElementNode {
                if let Some(kept) = self.styles.elements.get(&node) {
                    if node == id {
                        return kept.clone();
                    }
                    resolved = kept.0.clone();
                    break;
                }
                chain.push(node);
            }
            current = doc.parent(node);
        }
        let mut answer = (resolved.clone(), true);
        for node in chain.into_iter().rev() {
            let sheets = self.styles.sheets.as_deref().unwrap_or(doc.stylesheets());
            let map =
                C::CssSystem::properties_from_node::<C>(doc, &self.interaction, node, sheets, resolved.as_deref()).map(
                    |mut map| {
                        for (_, property) in map.iter_mut() {
                            property.compute_value();
                        }
                        Arc::new(map)
                    },
                );
            let own = map.is_some();
            if own {
                resolved = map;
            }
            answer = (resolved.clone(), own);
            self.styles.elements.insert(node, answer.clone());
        }
        answer
    }

    fn pseudo_style(&mut self, doc: &EngineDocument<C>, id: NodeId, pseudo: &str) -> Option<Map<C>> {
        let (owner, _) = self.element_style(doc, id);
        let sheets = self.styles.sheets.as_deref().unwrap_or(doc.stylesheets());
        let mut map = C::CssSystem::pseudo_properties_from_node::<C>(
            doc,
            &self.interaction,
            id,
            sheets,
            pseudo,
            owner.as_deref(),
        )?;
        for (_, property) in map.iter_mut() {
            property.compute_value();
        }
        Some(map)
    }
}

/// `node` of `document` when it is an element in the document: one a detached element, or one
/// in a template's contents, has no computed style (CSSOM 7.2).
fn connected<C: RenderConfiguration>(document: &dyn Any, node: NodeId) -> Option<&EngineDocument<C>> {
    let doc = document.downcast_ref::<EngineDocument<C>>()?;
    if doc.node_type(node) != NodeType::ElementNode {
        return None;
    }
    let mut top = node;
    while let Some(parent) = doc.parent(top) {
        top = parent;
    }
    (doc.node_type(top) == NodeType::DocumentNode).then_some(doc)
}

impl<C: RenderConfiguration> LayoutQuery for ScriptLayout<C> {
    fn viewport(&self) -> ScriptViewport {
        self.viewport
    }

    fn computed_value(&mut self, document: &dyn Any, node: NodeId, pseudo: Option<&str>, name: &str) -> String {
        let Some(doc) = connected::<C>(document, node) else {
            return String::new();
        };
        self.check(doc);
        gosub_css3::media_query::set_media_environment(self.environment);
        let value = match pseudo {
            Some(pseudo) => {
                let map = self.pseudo_style(doc, node, pseudo);
                C::CssSystem::computed_value_text(map.as_ref(), name, true)
            }
            None => {
                let (map, own) = self.element_style(doc, node);
                C::CssSystem::computed_value_text(map.as_deref(), name, own)
            }
        };
        // `contents` computes to something else on the root, and on replaced elements and form
        // controls (css-display-3 2.8)
        if pseudo.is_none() && name == "display" && value == "contents" {
            let is_root = doc
                .parent(node)
                .is_none_or(|parent| doc.node_type(parent) == NodeType::DocumentNode);
            let tag = doc.tag_name(node).unwrap_or("");
            match Display::contents_computes_to(tag, is_root) {
                Some(Display::Block) => return "block".to_owned(),
                Some(_) => return "none".to_owned(),
                None => {}
            }
        }
        value
    }

    fn property_names(&mut self, document: &dyn Any, node: NodeId, _pseudo: Option<&str>) -> Vec<String> {
        if connected::<C>(document, node).is_none() {
            return Vec::new();
        }
        C::CssSystem::computed_property_names()
    }
}
