//! What a point on a page parsed here hits, as a list made once per layer list: the boxes in
//! hit order ([`LayerList::hit_targets`]) with what the DOM says about each. Hit tests on it
//! give what `LayerList::find_element_at` and a walk up from the node it finds give.

use super::*;
use gosub_render_pipeline::common::document::pipeline_doc::pseudo_owner;
use gosub_render_pipeline::common::document::pipeline_doc::Restyled;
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
    /// What `leaf` and its ancestors make of it: what a hover on the box reads.
    pub(crate) hover: NodeFacts,
    /// The cursor a hover on the box shows: the pointing hand in a link, the I-beam over text
    /// or in a text field.
    pub(crate) cursor: CursorShape,
    /// A wheel over the box may be the page's to take instead of scrolling it: the box is an
    /// open dropdown's list, or `leaf` is a textarea (one whose rows overflow takes it).
    pub(crate) wheel: bool,
}

/// What a node and its ancestors make of a point on it. The URLs are shared with the node that
/// set them and every node below it.
#[derive(Clone, Debug, Default)]
pub(crate) struct NodeFacts {
    /// The `href` of the nearest enclosing `<a href>`, as written.
    pub(crate) link: Option<Arc<str>>,
    /// The referrer policy that link asks for (see [`crate::html::link_referrer_policy`]).
    pub(crate) link_policy: Option<gosub_sonar::ReferrerPolicy>,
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
            let leaf = pseudo_owner(node).unwrap_or(node);
            let hover = facts_of(doc, leaf, &mut facts);
            let cursor = if hover.link.is_some() {
                CursorShape::Pointer
            } else if hover.editable || doc.node_type(leaf) == NodeType::TextNode {
                CursorShape::Text
            } else {
                CursorShape::Default
            };
            let wheel = layer_list.layout_tree.popup == Some(target.element)
                || crate::engine::edit::text_entry_kind(doc, leaf) == Some(true);
            Some(PageRegion {
                target,
                leaf,
                text,
                facts: facts_of(doc, node, &mut facts),
                hover,
                cursor,
                wheel,
            })
        })
        .collect()
}

/// The regions of a layer list, kept with a weak handle on the list they were made from, and
/// which of them were visible when last asked.
pub(crate) struct RegionsOf {
    pub(crate) of: std::sync::Weak<LayerList>,
    list: Arc<[PageRegion]>,
    /// Each box's node with the index of its region, by node: where a restyled node's regions are.
    by_node: Vec<(NodeId, usize)>,
    visible: Arc<[bool]>,
}

impl RegionsOf {
    /// The regions of `layer_list` (made from `doc`) and what is visible of them now.
    pub(crate) fn new<C: RenderConfiguration>(layer_list: &Arc<LayerList>, doc: &EngineDocument<C>) -> Self {
        let list: Arc<[PageRegion]> = collect(layer_list, doc).into();
        let mut by_node: Vec<(NodeId, usize)> = list
            .iter()
            .enumerate()
            .map(|(index, region)| (region.target.node, index))
            .collect();
        by_node.sort_unstable_by_key(|&(node, index)| (u64::from(node), index));
        let visible = visibility(&list, layer_list);
        Self {
            of: Arc::downgrade(layer_list),
            list,
            by_node,
            visible,
        }
    }

    /// Read the visibility again where a style changed: everywhere, or for `restyled`'s nodes.
    /// A node whose style is still cached paints as it did, so the rest stands.
    pub(crate) fn restyle(&mut self, layer_list: &LayerList, restyled: &Restyled) {
        if restyled.all {
            self.visible = visibility(&self.list, layer_list);
            return;
        }
        let mut visible: Option<Vec<bool>> = None;
        for &node in &restyled.nodes {
            let start = self.by_node.partition_point(|&(n, _)| u64::from(n) < u64::from(node));
            let boxes = self.by_node[start..].iter().take_while(|&&(n, _)| n == node);
            let mut now = None;
            for &(_, index) in boxes {
                let now = *now.get_or_insert_with(|| layer_list.is_visible(node));
                if now != self.visible[index] {
                    visible.get_or_insert_with(|| self.visible.to_vec())[index] = now;
                }
            }
        }
        if let Some(visible) = visible {
            self.visible = visible.into();
        }
    }

    pub(crate) fn regions(&self) -> Regions {
        Regions {
            list: Arc::clone(&self.list),
            visible: Arc::clone(&self.visible),
        }
    }
}

/// Per region, whether `layer_list` shows its box now.
fn visibility(list: &[PageRegion], layer_list: &LayerList) -> Arc<[bool]> {
    list.iter()
        .map(|region| layer_list.is_visible(region.target.node))
        .collect()
}

/// The regions of a layer list, and which of them were visible when it was last painted.
/// Shared: each frame carries one, as cheap to clone as two `Arc`s.
#[derive(Clone)]
pub(crate) struct Regions {
    pub(crate) list: Arc<[PageRegion]>,
    /// Per region, whether its box is visible, as `find_element_at` asks: a paint-only repaint
    /// restyles boxes without a new list, so this is read again where styles changed.
    visible: Arc<[bool]>,
}

impl Regions {
    /// The first visible region under viewport point (`vp_x`, `vp_y`) at `scroll`.
    pub(crate) fn at(&self, vp_x: f64, vp_y: f64, (scroll_x, scroll_y): (f64, f64)) -> Option<&PageRegion> {
        self.list
            .iter()
            .zip(self.visible.iter())
            .find(|(region, visible)| **visible && region.target.contains(vp_x, vp_y, scroll_x, scroll_y))
            .map(|(region, _)| region)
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
                facts.link_policy = crate::html::link_referrer_policy(doc, current);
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
