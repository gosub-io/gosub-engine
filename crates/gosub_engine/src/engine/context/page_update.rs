//! What the document half answers a task with, as data: the tab half applies it in
//! [`BrowsingContext::apply_update`] when the reply is taken.

use super::zoom_tiles::ZoomTiles;
use super::{BrowsingContext, Frame, FrameContent, InputProvenance, PageWheel};
use crate::engine::diagnostics::PageDiagnostics;
use crate::fork_server::protocol::Effect;
use crate::html::RenderConfiguration;
use gosub_interface::script::ScriptError;

/// One answer of the document half. It says what the document decided (content, effects,
/// where it put the scroll); what the tab half asked meanwhile is told apart by the `acked` of
/// the reply it comes with ([`BrowsingContext::apply_update`]).
pub(super) enum PageUpdate {
    /// Nothing to apply: the facts and frame that come with every answer are all.
    Nothing,
    /// The document half was set up: the facts that come with it are its first.
    SetUp,
    /// The page changed and has something new to render.
    Changed(Repaint),
    /// What input asked of the tab (focus, cursor, a navigation, ...), with what produced it,
    /// and how soon what it changed is to be drawn.
    Effects {
        provenance: InputProvenance,
        effects: Vec<Effect>,
        changed: Option<Repaint>,
    },
    /// Where the document half has the page scrolled to after a command that may move it (a
    /// scroll, a render that laid the page out shorter). Tab-owned: see
    /// [`BrowsingContext::apply_update`].
    Clamped((f64, f64)),
    /// The document's diagnostics.
    Diagnostics(Option<PageDiagnostics>),
    /// A zoom tile fill: the content generation and tiles it painted, when they changed.
    ZoomTiles(Option<(u64, Option<ZoomTiles>)>),
    /// An autofocus flush; whether focus moved.
    Autofocused(bool),
    /// A wheel turn the page did not take (no dropdown or textarea under it): the page
    /// scrolls by it.
    WheelNotTaken(PageWheel),
    /// What a script sent to the page evaluated to, or why it did not run to its end.
    Script(Result<serde_json::Value, ScriptError>),
}

/// How soon a change of the page is to be drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Repaint {
    /// At the next tick.
    Later,
    /// Now: the user is waiting for it.
    Now,
    /// Now, unless a textarea is being resized: the tick paces those draws.
    Paced,
}

impl<C: RenderConfiguration> BrowsingContext<C> {
    /// Apply what the document half answered a task with, in a reply that acked post
    /// [`Self::acked`]. What is the document's to decide is applied as it comes. Where the page
    /// is scrolled is the tab's: the document's say on it counts only when no scroll of the
    /// tab came after the command it answers (`scroll_from`).
    pub(super) fn apply_update(&mut self, update: PageUpdate) {
        let scroll_current = self.acked >= self.scroll_from;
        match update {
            PageUpdate::Nothing => {}
            // the layout viewport a viewport `<meta>` asks for: the tab resolved it before it had
            // the document half's facts
            PageUpdate::SetUp => self.resolve_layout_viewport(),
            PageUpdate::Changed(repaint) => self.repaint(repaint),
            PageUpdate::Effects {
                provenance,
                effects,
                changed,
            } => {
                self.input_effects
                    .extend(effects.into_iter().map(|effect| (provenance, effect)));
                if let Some(repaint) = changed {
                    self.repaint(repaint);
                }
            }
            PageUpdate::Clamped(at) => {
                if scroll_current && at != (self.scroll_x, self.scroll_y) {
                    (self.scroll_x, self.scroll_y) = at;
                    self.scroll_dirty = true;
                    self.page_notes.scroll_moved = true;
                }
            }
            PageUpdate::Diagnostics(diagnostics) => {
                self.page_notes.diagnostics = diagnostics.is_some();
                self.page_diagnostics = diagnostics;
            }
            PageUpdate::ZoomTiles(filled) => {
                if let Some((generation, zoom)) = filled {
                    // The frame of the content they were painted from: one of an older render
                    // is still to be replaced, and comes with them.
                    if let Some(Frame {
                        content: FrameContent::Tiles { placing, .. },
                        ..
                    }) = self.frame.as_mut()
                    {
                        if placing.generation == generation {
                            placing.zoom = zoom;
                        }
                    }
                    self.zoom_fill.landed = true;
                    self.repaint(Repaint::Now);
                }
                if let Some((view, settled)) = self.zoom_fill.next.take() {
                    self.post_zoom_fill(view, settled);
                }
            }
            PageUpdate::Autofocused(moved) => self.page_notes.focus_moved |= moved,
            PageUpdate::WheelNotTaken(wheel) => self.page_notes.wheel.push(wheel),
            PageUpdate::Script(result) => self.page_notes.scripts.push(result),
        }
    }

    /// Note a change of the page for the tab worker to draw.
    fn repaint(&mut self, repaint: Repaint) {
        self.page_notes.dirty = true;
        self.page_notes.render_now |= match repaint {
            Repaint::Later => false,
            Repaint::Now => true,
            Repaint::Paced => !self.is_resizing(),
        };
    }
}
