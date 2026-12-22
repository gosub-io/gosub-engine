//! What the document half answers a task with, as data: the tab half applies it in
//! [`BrowsingContext::apply_update`], at once for a document half here and when the reply is
//! taken for one on its thread.

use super::zoom_tiles::ZoomTiles;
use super::{BrowsingContext, Frame, FrameContent, InputProvenance, PageWheel};
use crate::engine::diagnostics::PageDiagnostics;
use crate::fork_server::protocol::Effect;
use crate::html::RenderConfiguration;

/// One answer of the document half. What the tab half had when it asked (a scroll count, a post
/// number, where the input came from) comes back in it, so the answer is judged against what
/// happened on the tab since.
pub(super) enum PageUpdate {
    /// Nothing to apply: the facts and frame that come with every answer are all.
    Nothing,
    /// The kept-back fonts that landed were registered (`done`); `shown` is whether the
    /// document half showed the page when it was asked.
    FontsRegistered { done: bool, shown: bool },
    /// The document's diagnostics.
    Diagnostics(Option<PageDiagnostics>),
    /// A new screen or display scale was taken.
    Resized,
    /// Where the document half put the scroll offset the tab gave it; `moves` is the tab's
    /// scroll count when it asked.
    Scrolled { moves: u64, at: (f64, f64) },
    /// The document half handed the page back to the renderer: where it had it scrolled and
    /// the damage it had not rendered.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    HandedBack {
        handover: u64,
        renders_at: u64,
        moves: u64,
        scroll: (f64, f64),
        owed: crate::engine::damage::DamageLevel,
    },
    /// What an input event asked of the tab, and whether it changed the page.
    Input {
        provenance: InputProvenance,
        paced: bool,
        effects: Vec<Effect>,
        changed: bool,
    },
    /// The request of a form a script submitted, if it makes one.
    Submitted(Option<crate::engine::form::Submission>),
    /// Same-document navigation events were fired; whether they changed the page.
    Fired { changed: bool },
    /// The render posted as `id`, and where it clamped the scroll offset, if it did.
    Rendered {
        id: u64,
        moves: u64,
        clamped: Option<(f64, f64)>,
    },
    /// A zoom tile fill: the content generation and tiles it painted, when they changed.
    ZoomFilled(Option<(u64, Option<ZoomTiles>)>),
    /// An autofocus flush; whether focus moved.
    Autofocused(bool),
    /// A wheel turn offered to the page; whether a dropdown or textarea took it.
    Wheel { wheel: PageWheel, taken: bool },
    /// A new hover; whether it needs a repaint.
    Hovered { repaint: bool },
}

impl<C: RenderConfiguration> BrowsingContext<C> {
    /// Apply what the document half answered a task with.
    pub(super) fn apply_update(&mut self, update: PageUpdate) {
        match update {
            PageUpdate::Nothing => {}
            PageUpdate::FontsRegistered { done, shown } => {
                if done && !shown {
                    // the page shown is the renderer's: it is laid out again there
                    self.damage.rebuild();
                }
                self.page_notes.dirty |= done;
            }
            PageUpdate::Diagnostics(diagnostics) => {
                self.page_notes.diagnostics = diagnostics.is_some();
                self.page_diagnostics = diagnostics;
            }
            PageUpdate::Resized => self.drop_frame_if_gone(),
            PageUpdate::Scrolled { moves, at } => {
                if self.scroll_moves == moves && at != (self.scroll_x, self.scroll_y) {
                    (self.scroll_x, self.scroll_y) = at;
                    self.scroll_moves += 1;
                    self.scroll_dirty = true;
                    self.page_notes.scroll_moved = true;
                }
            }
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            PageUpdate::HandedBack {
                handover,
                renders_at,
                moves,
                scroll,
                owed,
            } => {
                if self.handovers != handover {
                    return;
                }
                if self.remote_epoch() == renders_at {
                    self.damage.escalate(owed);
                }
                if self.scroll_moves == moves && scroll != (self.scroll_x, self.scroll_y) {
                    (self.scroll_x, self.scroll_y) = scroll;
                    self.scroll_moves += 1;
                    self.scroll_dirty = true;
                }
            }
            PageUpdate::Input {
                provenance,
                paced,
                effects,
                changed,
            } => {
                self.input_effects
                    .extend(effects.into_iter().map(|effect| (provenance, effect)));
                if changed {
                    self.page_notes.dirty = true;
                    self.page_notes.render_now |= !(paced && self.is_resizing());
                }
            }
            PageUpdate::Submitted(submission) => {
                let Some(submission) = submission else {
                    return;
                };
                let asked = InputProvenance {
                    pointer: false,
                    chord: super::ClipboardChord::None,
                    scroll_key: None,
                };
                self.input_effects.push((
                    asked,
                    Effect::Navigate {
                        url: submission.url.to_string(),
                        post: submission.post,
                        body: submission.body,
                        referrer_policy: submission.referrer_policy.map(Into::into),
                    },
                ));
            }
            PageUpdate::Fired { changed } => {
                if changed {
                    self.page_notes.dirty = true;
                    self.page_notes.render_now = true;
                }
            }
            PageUpdate::Rendered { id, moves, clamped } => {
                if let Some(last) = self.render_post.as_mut() {
                    last.answered |= last.id == id;
                }
                // A scroll posted after the render was clamped there against the page it laid out.
                if let Some(at) = clamped.filter(|_| self.scroll_moves == moves) {
                    self.follow_page_clamp(at);
                }
            }
            PageUpdate::ZoomFilled(filled) => {
                self.zoom_fill.posted = false;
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
                    self.page_notes.dirty = true;
                    self.page_notes.render_now = true;
                }
                if let Some((view, settled)) = self.zoom_fill.next.take() {
                    self.post_zoom_fill(view, settled);
                }
            }
            PageUpdate::Autofocused(moved) => {
                self.autofocus_posted = false;
                self.page_notes.focus_moved |= moved;
            }
            PageUpdate::Wheel { wheel, taken } => {
                if taken {
                    self.page_notes.dirty = true;
                    self.page_notes.render_now = true;
                } else {
                    self.page_notes.wheel.push(wheel);
                }
            }
            PageUpdate::Hovered { repaint } => {
                if repaint {
                    self.page_notes.dirty = true;
                    // paced while a textarea is resized, as for a move answered here
                    self.page_notes.render_now |= !self.is_resizing();
                }
            }
        }
    }
}
