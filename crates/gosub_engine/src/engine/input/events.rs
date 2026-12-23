//! A page's input as events in and effects out: what a renderer process does with the page it
//! retains, and the document half of a tab with a page parsed here. The tab worker sends an
//! [`InputEvent`] and acts on the [`Effect`]s that come back, after judging each
//! (`engine::tab::remote_effects`), whichever of the two holds the page.

use super::page_events::{self, Seen};
use super::{InputHost, KeyOutcome, PageInput};
use crate::engine::context::ScrollKey;
use crate::engine::events::{CursorShape, Modifiers, MouseButton};
use crate::fork_server::protocol::{Effect, HitCursor, InputEvent, WireRect, WireReferrerPolicy};
use gosub_interface::script::DomEvent;
use gosub_shared::node::NodeId;

/// A page that takes input as events: an [`InputHost`] that also keeps the page's
/// [`PageInput`] and says what an effect needs to carry.
pub(crate) trait EventHost: InputHost {
    /// The page's input layer. Taken out for each call into it: the host borrow is the whole
    /// page.
    fn page_input(&mut self) -> &mut PageInput;
    /// The link a press at a viewport point follows, as a navigation effect carries it, and
    /// the referrer policy it asks for.
    fn press_link(&self, vp_x: f64, vp_y: f64) -> Option<(String, Option<WireReferrerPolicy>)>;
    /// A focused link's `href` as a navigation effect carries it; `None` follows nothing.
    fn link_target(&self, href: &str) -> Option<String>;
    /// The border box of `node`'s layout element, in viewport CSS px.
    fn control_bounds(&self, node: NodeId) -> Option<WireRect>;
    /// Fires `event` at the page's listeners; false when one canceled it. A page whose scripts
    /// are elsewhere, or that has none, fires nothing.
    fn fire(&mut self, _event: DomEvent) -> bool {
        true
    }
}

/// The input layer, run against `host`. Taken out for the call: the host borrow is the whole
/// page, and the input state is not part of what a host is. A panic inside leaves the host with
/// a fresh `PageInput`; nothing catches a panic there, so the page is gone with it either way.
pub(crate) fn with_input<H: EventHost, R>(host: &mut H, f: impl FnOnce(&mut PageInput, &mut H) -> R) -> R {
    let mut input = std::mem::take(host.page_input());
    let out = f(&mut input, host);
    *host.page_input() = input;
    out
}

/// Whether a gesture or an open dropdown holds the pointer.
fn holds_pointer<H: EventHost>(host: &mut H) -> bool {
    host.page_input().has_capture() || host.interaction_snapshot().open_select().is_some()
}

/// Apply `event` to the page through the input layer and return what it asks of the tab, in
/// the order the tab acts on it: the focus first, as the press or key moved it before it
/// activated anything. What it changed on the page is the host's damage.
pub(crate) fn dispatch_event<H: EventHost>(host: &mut H, event: InputEvent) -> Vec<Effect> {
    let focus_before = host.interaction_snapshot().focused_node();
    let capture_before = holds_pointer(host);
    let pointer = match &event {
        InputEvent::PointerDown { x, y, .. }
        | InputEvent::PointerUp { x, y, .. }
        | InputEvent::PointerMove { x, y }
        | InputEvent::Wheel { x, y, .. } => Some((*x, *y)),
        _ => None,
    };
    let mut effects = Vec::new();

    // The page's listeners get a key before the engine acts on it, and may cancel it. What
    // they change themselves (a script's focus(), a value) is theirs: it is seen before the
    // engine acts, so no event is fired for it twice.
    let taken_by_page = match &event {
        InputEvent::KeyDown { key, modifiers } => {
            !page_events::key_down(host, key, Modifiers::from_bits_truncate(*modifiers))
        }
        InputEvent::KeyUp { key, modifiers } => {
            page_events::key_up(host, key, Modifiers::from_bits_truncate(*modifiers));
            false
        }
        _ => false,
    };
    let seen = Seen::of(host);

    match event {
        InputEvent::KeyDown { .. } if taken_by_page => {}
        InputEvent::PointerDown { x, y, button } => {
            if button == MouseButton::Left {
                // Click-to-focus before any activation; a link under the pointer is the tab's
                // to follow, not a control to activate.
                with_input(host, |input, host| input.focus_at(host, x, y));
                match host.press_link(x, y) {
                    Some((url, referrer_policy)) => effects.push(Effect::Navigate {
                        url,
                        post: false,
                        body: None,
                        referrer_policy,
                    }),
                    None => {
                        with_input(host, |input, host| input.activate_at(host, x, y));
                    }
                }
            }
        }
        InputEvent::PointerUp { .. } => host.page_input().end_drag(),
        InputEvent::PointerMove { x, y } => {
            with_input(host, |input, host| {
                PageInput::popup_hover_at(host, x, y);
                input.drag_move(host, x, y)
            });
        }
        InputEvent::Wheel { x, y, delta_y } => {
            let _ = PageInput::popup_scroll(host, x, y, delta_y) || PageInput::area_scroll(host, x, y, delta_y);
        }
        InputEvent::KeyDown { key, modifiers } => {
            let modifiers = Modifiers::from_bits_truncate(modifiers);
            match with_input(host, |input, host| input.key_down(host, &key, modifiers)) {
                KeyOutcome::FollowLink { href, referrer_policy } => {
                    if let Some(url) = host.link_target(&href) {
                        effects.push(Effect::Navigate {
                            url,
                            post: false,
                            body: None,
                            referrer_policy: referrer_policy.map(Into::into),
                        });
                    }
                }
                KeyOutcome::Unhandled
                    if ScrollKey::of(&key, modifiers).is_some() && !PageInput::focused_editable(host) =>
                {
                    effects.push(Effect::KeyNotTaken)
                }
                KeyOutcome::Unhandled | KeyOutcome::Consumed => {}
            }
        }
        InputEvent::KeyUp { .. } => {}
        InputEvent::Text { text } => {
            with_input(host, |input, host| input.insert_text(host, &text));
        }
        InputEvent::PickerChanged { value } => {
            with_input(host, |input, host| input.set_picker_value(host, &value));
        }
        InputEvent::PickerClosed => host.page_input().end_picker(),
        InputEvent::Blur => {
            with_input(host, |input, host| input.blur(host));
        }
    }

    seen.fire_changes(host);

    let focus_after = host.interaction_snapshot().focused_node();
    if focus_after != focus_before {
        let focus = Effect::Focus {
            focused: focus_after.is_some(),
            editable: PageInput::focused_editable(host),
            bounds: focus_after.and_then(|node| host.control_bounds(node)),
        };
        effects.insert(0, focus);
    }
    let input = host.page_input();
    let submission = input.take_submission();
    let picker = input.take_picker_request();
    let clipboard = input.take_clipboard_write();
    let paste = input.take_paste_request();
    if let Some(submission) = submission {
        effects.push(Effect::Navigate {
            url: submission.url.to_string(),
            post: submission.post,
            body: submission.body,
            referrer_policy: submission.referrer_policy.map(Into::into),
        });
    }
    if let Some(request) = picker {
        effects.push(Effect::Picker {
            kind: request.kind,
            bounds: wire_rect(request.anchor),
            value: request.value,
            min: request.min,
            max: request.max,
            step: request.step,
        });
    }
    if let Some(text) = clipboard {
        effects.push(Effect::ClipboardWrite { text });
    }
    if paste {
        effects.push(Effect::PasteRequested);
    }
    // After the focus it moved, as the embedder is told in that order.
    if let Some(report) = host.page_input().take_invalid_report() {
        match report.anchor {
            Some((bounds, anchor)) => effects.push(Effect::Invalid {
                bounds: wire_rect(bounds),
                anchor: anchor.into(),
                message: report.message,
            }),
            None => log::warn!("an invalid form control that is not rendered stopped a submit"),
        }
    }
    let capture = holds_pointer(host);
    if capture != capture_before {
        effects.push(Effect::Capture { pointer: capture });
    }
    if let Some((x, y)) = pointer {
        let cursor = with_input(host, |input, host| input.cursor_at(host, x, y));
        effects.push(Effect::Cursor {
            cursor: wire_cursor(cursor),
        });
    }

    effects
}

/// A pipeline rectangle in viewport coordinates, as an effect carries it.
pub(crate) fn wire_rect(r: gosub_render_pipeline::common::geo::Rect) -> WireRect {
    WireRect {
        x: r.x,
        y: r.y,
        width: r.width,
        height: r.height,
    }
}

pub(crate) fn wire_cursor(cursor: CursorShape) -> HitCursor {
    match cursor {
        CursorShape::Default => HitCursor::Default,
        CursorShape::Pointer => HitCursor::Pointer,
        CursorShape::Text => HitCursor::Text,
        CursorShape::Resize => HitCursor::Resize,
    }
}
