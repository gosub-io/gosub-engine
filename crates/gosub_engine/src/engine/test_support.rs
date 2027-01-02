//! Helpers shared by the engine's unit tests.

use gosub_interface::document::Document;
use gosub_shared::node::NodeId;

use crate::html::{EngineDocument, RenderConfiguration};

/// The first element with id `id`, depth first, looking in the document tree, shadow trees and
/// template contents alike. `node_by_named_id` sees the document tree only.
pub(crate) fn anywhere<C: RenderConfiguration>(doc: &EngineDocument<C>, id: &str) -> NodeId {
    let mut stack = vec![doc.root()];
    while let Some(node) = stack.pop() {
        if doc.attribute(node, "id") == Some(id) {
            return node;
        }
        stack.extend(doc.children(node).iter().rev());
        stack.extend(doc.template_contents(node));
        stack.extend(doc.shadow_root(node));
    }
    panic!("no #{id}")
}
