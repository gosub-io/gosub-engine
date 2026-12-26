//! What the tab half asks of the document half, as data: each command is run on the document's
//! thread by [`DocumentState::run`], and answered with a [`PageUpdate`].
//!
//! [`PageCommand`] is what a renderer process will take over its channel too; what only this
//! process can hand over (a rasterizer, the fonts a load kept back) is a [`PageLocal`].

use super::document::{DocumentState, Hover};
use super::page_update::{PageUpdate, Repaint};
use super::{InputProvenance, PageWheel};
use crate::engine::input::{EventHost as _, InputHost};
use crate::engine::resource_pipeline::webfonts::DeferredFonts;
use crate::engine::script::Scripts;
use crate::fork_server::protocol::{Effect, InputEvent};
use crate::html::RenderConfiguration;
use gosub_interface::document::Document as _;
use gosub_interface::script::{DomEvent, EventDetail, EventTarget};
use gosub_render_pipeline::rasterizer::{RasterStrategy, Rasterable};
use gosub_render_pipeline::render::backend::CompositeView;
use gosub_render_pipeline::render::Viewport;
use gosub_shared::node::NodeId;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// One command of the tab half to its document half.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum PageCommand {
    /// A new screen to lay the page out for.
    Viewport(Viewport),
    /// A new display scale.
    Scale(f64),
    Media(crate::tab::MediaOverrides),
    DevicePixelRatio(Option<f32>),
    /// Scroll to where the tab has the page; answered with where the document half put it.
    Scroll {
        x: f64,
        y: f64,
    },
    ScrollScale(f64),
    ResetScroll,
    TimingScope(Option<gosub_shared::timing::ScopeId>),
    InvalidateRender,
    /// A media fetch the document half shares the store of has landed.
    MediaLanded,
    /// Kept-back web fonts landed: register the ones that apply now. A document half that does
    /// not show the page is laid out for `screen` first, since it does not follow the screen.
    FontsLanded {
        shown: bool,
        screen: Viewport,
    },
    Input(InputEvent),
    /// A wheel turn at a viewport point, for an open dropdown or a scrolling textarea under it.
    Wheel {
        x: f64,
        y: f64,
        wheel: PageWheel,
    },
    EndDrag,
    /// What the pointer is over, as the tab half hit it.
    Pointer(Hover),
    Render(RenderKind),
    ZoomFill {
        view: CompositeView,
        settled: bool,
    },
    /// A form a script submitted, with the button that submitted it.
    SubmitForm {
        form: NodeId,
        submitter: Option<NodeId>,
    },
    /// The document moved to another entry of its own: `popstate`, then `hashchange` when the
    /// fragment changed. `state` is the key its scripts keep the entry's state under.
    SameDocument {
        old_url: String,
        new_url: String,
        state: Option<u64>,
    },
    FlushAutofocus,
    Diagnostics,
    /// The renderer process failed to show the page: the document half shows it, at the
    /// screen and scroll the tab has.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    TakeOver {
        hover_rerenders: bool,
        screen: Viewport,
        scroll: (f64, f64),
    },
    /// The renderer shows the page again; `handover` and `renders_at` come back with the answer.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    HandBack {
        handover: u64,
        renders_at: u64,
    },
    /// The hover the renderer's regions gave, for the document half's input layer. Its layout
    /// element is not shared: the renderer's layout is not this half's.
    ShareHover(Hover),
}

/// What a render builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RenderKind {
    /// The tiled display list.
    List,
    /// The GPU scene.
    Scene,
}

/// What only a document half in this process can be handed: these do not cross a process.
pub(crate) enum PageLocal {
    Rasterizer(Arc<dyn Rasterable + Send + Sync>, RasterStrategy),
    DeferredFonts(DeferredFonts),
}

impl<C: RenderConfiguration> DocumentState<C> {
    /// Run `command`, with the page's scripts at hand: the one place the document half takes
    /// the tab half's commands.
    pub(super) fn run(&mut self, command: PageCommand, scripts: &mut Scripts<'_>) -> PageUpdate {
        match command {
            PageCommand::Viewport(screen) => {
                self.set_viewport(screen);
                PageUpdate::Resized
            }
            PageCommand::Scale(scale) => {
                self.set_display_scale(scale);
                PageUpdate::Resized
            }
            PageCommand::Media(overrides) => {
                self.set_media_overrides(overrides);
                PageUpdate::Nothing
            }
            PageCommand::DevicePixelRatio(dpr) => {
                self.set_device_pixel_ratio(dpr);
                PageUpdate::Nothing
            }
            PageCommand::Scroll { x, y } => {
                self.set_scroll(x, y);
                PageUpdate::Clamped(self.scroll_xy())
            }
            PageCommand::ScrollScale(scale) => {
                self.set_scroll_scale(scale);
                PageUpdate::Nothing
            }
            PageCommand::ResetScroll => {
                self.reset_scroll();
                PageUpdate::Nothing
            }
            PageCommand::TimingScope(scope) => {
                self.timing_scope = scope;
                PageUpdate::Nothing
            }
            PageCommand::InvalidateRender => {
                self.invalidate_render();
                PageUpdate::Nothing
            }
            PageCommand::MediaLanded => {
                self.media_landed();
                PageUpdate::Nothing
            }
            PageCommand::FontsLanded { shown, screen } => {
                // a face's media condition is decided against the screen of now
                if !shown {
                    self.set_viewport(screen);
                }
                if self.register_landed_fonts() {
                    PageUpdate::FontsLanded { shown }
                } else {
                    PageUpdate::Nothing
                }
            }
            PageCommand::Input(event) => {
                let provenance = InputProvenance::of(&event);
                // A pointer move that resizes a textarea lays the page out again: the frame tick
                // paces those.
                let paced = matches!(event, InputEvent::PointerMove { .. });
                // What this event changed, not what was pending before it: a half a renderer
                // stands in for keeps the damage it was made with.
                let before = self.damage.reports();
                let effects = self.input_with_scripts(event, scripts);
                let changed = self.damage.reports() != before;
                PageUpdate::Effects {
                    provenance,
                    effects,
                    changed: changed.then_some(if paced { Repaint::Paced } else { Repaint::Now }),
                }
            }
            PageCommand::Wheel { x, y, wheel } => {
                let delta_y = f64::from(wheel.delta_y);
                if self.popup_scroll(x, y, delta_y) || self.area_scroll(x, y, delta_y) {
                    PageUpdate::Changed(Repaint::Now)
                } else {
                    PageUpdate::WheelNotTaken(wheel)
                }
            }
            PageCommand::EndDrag => {
                self.end_drag();
                PageUpdate::Nothing
            }
            PageCommand::Pointer(hover) => {
                if self.hover(hover) {
                    PageUpdate::Changed(Repaint::Paced)
                } else {
                    PageUpdate::Nothing
                }
            }
            PageCommand::Render(kind) => {
                match kind {
                    RenderKind::List => self.rebuild_pipeline_cache_if_needed(),
                    RenderKind::Scene => self.rebuild_scene_cache_if_needed(),
                }
                self.take_scroll_clamped()
                    .map_or(PageUpdate::Nothing, PageUpdate::Clamped)
            }
            PageCommand::ZoomFill { view, settled } => {
                let changed = self.update_zoom_tiles(&view, settled, true);
                PageUpdate::ZoomTiles(changed.then(|| (self.content_generation, self.zoom_tiles.clone())))
            }
            PageCommand::SubmitForm { form, submitter } => PageUpdate::Effects {
                // asked for by no input the user made
                provenance: InputProvenance {
                    pointer: false,
                    chord: super::ClipboardChord::None,
                    scroll_key: None,
                },
                effects: self.form_submission(form, submitter).into_iter().collect(),
                changed: None,
            },
            PageCommand::SameDocument {
                old_url,
                new_url,
                state,
            } => self.same_document(old_url, new_url, state),
            PageCommand::FlushAutofocus => PageUpdate::Autofocused(self.flush_autofocus()),
            PageCommand::Diagnostics => PageUpdate::Diagnostics(self.page_diagnostics()),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            PageCommand::TakeOver {
                hover_rerenders,
                screen,
                scroll,
            } => {
                self.hover_rerenders = hover_rerenders;
                self.set_viewport(screen);
                (self.scroll_x, self.scroll_y) = scroll;
                self.invalidate_render();
                PageUpdate::Nothing
            }
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            PageCommand::HandBack { handover, renders_at } => {
                self.drop_render();
                PageUpdate::HandedBack {
                    handover,
                    renders_at,
                    scroll: self.scroll_xy(),
                    owed: self.damage.level(),
                }
            }
            PageCommand::ShareHover(hover) => {
                self.hover_leaf = hover.leaf;
                self.hover_layout_element = None;
                self.hover_link_url = hover.link;
                self.hover_link_policy = hover.link_policy;
                self.hover_cursor = hover.cursor;
                PageUpdate::Nothing
            }
        }
    }

    /// Take what only this process could hand over.
    pub(super) fn take_local(&mut self, local: PageLocal) {
        match local {
            PageLocal::Rasterizer(rasterizer, strategy) => self.set_rasterizer(rasterizer, strategy),
            PageLocal::DeferredFonts(fonts) => self.set_deferred_fonts(fonts),
        }
    }

    /// The navigation submitting `form` makes, as an effect for the tab worker.
    fn form_submission(&self, form: NodeId, submitter: Option<NodeId>) -> Option<Effect> {
        let doc = InputHost::document(self)?;
        let base = doc.url()?;
        let submission = crate::engine::form::submission(&doc, &self.interaction_snapshot(), form, submitter, &base)?;
        Some(Effect::Navigate {
            url: submission.url.to_string(),
            post: submission.post,
            body: submission.body,
            referrer_policy: submission.referrer_policy.map(Into::into),
        })
    }

    /// `popstate`, then `hashchange` when the fragment changed (HTML 7.4.6.2, "update document
    /// for history step application").
    fn same_document(&mut self, old_url: String, new_url: String, state: Option<u64>) -> PageUpdate {
        let fragment = |url: &str| url.split_once('#').map(|(_, fragment)| fragment.to_owned());
        let hashchange = fragment(&old_url) != fragment(&new_url);
        let before = self.damage.reports();
        self.fire(DomEvent::new(
            EventTarget::Window,
            "popstate",
            false,
            false,
            EventDetail::PopState {
                url: new_url.clone(),
                state,
            },
        ));
        if hashchange {
            self.fire(DomEvent::new(
                EventTarget::Window,
                "hashchange",
                false,
                false,
                EventDetail::HashChange { old_url, new_url },
            ));
        }
        if self.damage.reports() != before {
            PageUpdate::Changed(Repaint::Now)
        } else {
            PageUpdate::Nothing
        }
    }
}

/// A [`LayoutElementId`](gosub_render_pipeline::layouter::LayoutElementId) as its number.
pub(super) mod layout_element {
    use gosub_render_pipeline::layouter::LayoutElementId;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(id: &Option<LayoutElementId>, to: S) -> Result<S::Ok, S::Error> {
        id.map(LayoutElementId::as_u64).serialize(to)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Option<LayoutElementId>, D::Error> {
        Ok(Option::<u64>::deserialize(from)?.map(LayoutElementId::new))
    }
}

/// A referrer policy in its wire form.
pub(super) mod referrer_policy {
    use crate::fork_server::protocol::WireReferrerPolicy;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(policy: &Option<gosub_sonar::ReferrerPolicy>, to: S) -> Result<S::Ok, S::Error> {
        policy.map(WireReferrerPolicy::from).serialize(to)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Option<gosub_sonar::ReferrerPolicy>, D::Error> {
        Ok(Option::<WireReferrerPolicy>::deserialize(from)?.map(Into::into))
    }
}
