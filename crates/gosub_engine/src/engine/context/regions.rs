//! What a point on a page parsed here hits, as a list made once per layer list: the boxes in
//! hit order ([`LayerList::hit_targets`]) with what the DOM says about each. Hit tests on it
//! give what `LayerList::find_element_at` and a walk up from the node it finds give.

use super::*;
use gosub_render_pipeline::common::document::pipeline_doc::pseudo_owner;
use gosub_render_pipeline::layering::layer::HitTarget;
use std::collections::HashMap;

/// A box a point can hit, with what a hover and a context menu read about it.
#[derive(Clone, Debug)]
pub(crate) struct PageRegion {
    pub(crate) target: HitTarget,
    /// What a hit on the box hovers: the node laid out into it, or for a `::before`/`::after`
    /// box the element that generated it.
    pub(crate) leaf: NodeId,
    /// The text of the node laid out into the box, trimmed, when it is a text node with any:
    /// one copy per node, shared by its boxes (a word each, in mixed inline content).
    pub(crate) text: Option<Arc<str>>,
    /// What that node and its ancestors make of it.
    pub(crate) facts: NodeFacts,
}

/// What a node and its ancestors make of a point on it. The URLs are shared with the node that
/// set them and every node below it.
#[derive(Clone, Debug, Default)]
pub(crate) struct NodeFacts {
    /// The `href` of the nearest enclosing `<a href>`, as written.
    pub(crate) link: Option<Arc<str>>,
    /// The URL the nearest enclosing `<img>` fetched, as written.
    pub(crate) image: Option<Arc<str>>,
    /// Inside a text-editable control.
    pub(crate) editable: bool,
}

/// The regions of `layer_list`, topmost first, described from `doc`.
pub(crate) fn collect<C: RenderConfiguration>(layer_list: &LayerList, doc: &EngineDocument<C>) -> Vec<PageRegion> {
    let mut facts = HashMap::new();
    let mut texts: HashMap<NodeId, Option<Arc<str>>> = HashMap::new();
    layer_list
        .hit_targets()
        .into_iter()
        .filter_map(|target| {
            let node = layer_list.layout_tree.get_node_by_id(target.element)?.dom_node_id;
            let text = texts
                .entry(node)
                .or_insert_with(|| {
                    (doc.node_type(node) == NodeType::TextNode)
                        .then(|| {
                            doc.text_value(node)
                                .map(|t| t.trim())
                                .filter(|t| !t.is_empty())
                                .map(Arc::from)
                        })
                        .flatten()
                })
                .clone();
            Some(PageRegion {
                target,
                leaf: pseudo_owner(node).unwrap_or(node),
                text,
                facts: facts_of(doc, node, &mut facts),
            })
        })
        .collect()
}

/// The regions of a layer list, kept with a weak handle on the list they were made from.
pub(crate) type RegionsOf = (std::sync::Weak<LayerList>, Arc<[PageRegion]>);

/// The regions of a layer list, with the list they were made from.
#[derive(Clone)]
pub(crate) struct Regions {
    pub(crate) list: Arc<[PageRegion]>,
    /// Asked whether a box under the point is hidden, as `find_element_at` asks: a paint-only
    /// repaint restyles boxes without a new list.
    pub(crate) layer_list: Arc<LayerList>,
}

impl Regions {
    /// The first visible region under viewport point (`vp_x`, `vp_y`) at `scroll`.
    pub(crate) fn at(&self, vp_x: f64, vp_y: f64, (scroll_x, scroll_y): (f64, f64)) -> Option<&PageRegion> {
        self.list.iter().find(|region| {
            region.target.contains(vp_x, vp_y, scroll_x, scroll_y) && self.layer_list.is_visible(region.target.node)
        })
    }
}

/// `node`'s facts, from its parent's: each node is described once per page, however many boxes
/// it or its descendants have.
fn facts_of<C: RenderConfiguration>(
    doc: &EngineDocument<C>,
    node: NodeId,
    memo: &mut HashMap<NodeId, NodeFacts>,
) -> NodeFacts {
    // Up to the first node already described, then back down.
    let mut chain = Vec::new();
    let mut id = Some(node);
    while let Some(current) = id {
        if memo.contains_key(&current) {
            break;
        }
        chain.push(current);
        id = doc.parent(current);
    }
    let mut facts = id.and_then(|known| memo.get(&known).cloned()).unwrap_or_default();
    for current in chain.into_iter().rev() {
        if doc.tag_name(current) == Some("a") {
            if let Some(href) = doc.attribute(current, "href") {
                facts.link = Some(Arc::from(href));
            }
        }
        if doc.tag_name(current) == Some("img") {
            // The candidate layout fetched, not necessarily `src`.
            if let Some(selected) =
                gosub_render_pipeline::common::media::image_source::select_in_document::<C>(doc, current)
            {
                facts.image = Some(Arc::from(selected.url));
            }
        }
        facts.editable |= is_text_input(doc, current);
        memo.insert(current, facts.clone());
    }
    facts
}
