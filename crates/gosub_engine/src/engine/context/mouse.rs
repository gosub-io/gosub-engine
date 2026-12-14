//! The mouse events a page with scripts gets (UI Events 3.5): `mousedown` at a press,
//! `mouseup`, `click` and at the second click `dblclick` at the release, each at the element
//! under the pointer. A link under a press is followed at the click, when no listener canceled
//! it, as browsers do. A page without a script host (scripts off) still follows it at the
//! press, as [`input::dispatch_event`] does. A form the event submits gets its `submit`
//! event (HTML 4.10.21.3), and a listener that cancels it stops the navigation.

use super::*;
use crate::engine::events::MouseButton;
use crate::engine::script::Scripts;
use crate::fork_server::protocol::{Effect, InputEvent, WireReferrerPolicy};
use gosub_interface::script::{DomEvent, EventDetail, EventTarget, MouseInput};

/// Two presses this close in time and place are a double click.
const DOUBLE_CLICK: std::time::Duration = std::time::Duration::from_millis(500);
const DOUBLE_CLICK_SLOP: f64 = 4.0;

/// A press whose release is still to come.
#[derive(Clone, Debug)]
pub(super) struct Press {
    target: Option<NodeId>,
    button: i16,
    /// The link under the press, followed at the click.
    link: Option<(String, Option<WireReferrerPolicy>)>,
    /// The click count of the press.
    detail: i32,
}

/// What the mouse did last on the page: the press waiting for its release, and the last
/// press for counting clicks.
#[derive(Clone, Debug, Default)]
pub(super) struct Mouse {
    press: Option<Press>,
    last: Option<(std::time::Instant, f64, f64, i32)>,
}

impl Mouse {
    /// The click count of a press at `(x, y)` now: one more than the last one's when it was
    /// close enough, else 1.
    fn count(&mut self, x: f64, y: f64) -> i32 {
        let now = std::time::Instant::now();
        let count = match self.last {
            Some((at, lx, ly, count))
                if now.duration_since(at) <= DOUBLE_CLICK
                    && (x - lx).abs() <= DOUBLE_CLICK_SLOP
                    && (y - ly).abs() <= DOUBLE_CLICK_SLOP =>
            {
                count.saturating_add(1)
            }
            _ => 1,
        };
        self.last = Some((now, x, y, count));
        count
    }
}

fn button_number(button: &MouseButton) -> i16 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    }
}

impl<C: RenderConfiguration> DocumentState<C> {
    /// [`Self::input`], with the page's scripts told of the mouse first, and of a form it
    /// submits: a `submit` a listener cancels navigates nowhere. A page without scripts takes
    /// it as [`Self::input`] does.
    pub(super) fn input_with_scripts(&mut self, event: InputEvent, scripts: &mut Scripts<'_>) -> Vec<Effect> {
        // what an event before this one submitted, without scripts to tell
        let _ = self.input.take_submitted_form();
        if !scripts.active() {
            return self.input(event);
        }
        let mut effects = self.mouse_input(event, scripts);
        if let Some(form) = self.input.take_submitted_form() {
            let event = DomEvent::new(EventTarget::Node(form), "submit", true, true, EventDetail::Plain);
            let mut not_canceled = true;
            self.lend_to_scripts(&mut |lent| match scripts.dispatch_event(&event, lent) {
                Ok(fired) => not_canceled = fired,
                Err(e) => log::debug!("a submit listener was ended: {e}"),
            });
            if !not_canceled {
                // the submission's, pushed after any other navigation the event asked for
                if let Some(at) = effects
                    .iter()
                    .rposition(|effect| matches!(effect, Effect::Navigate { .. }))
                {
                    effects.remove(at);
                }
            }
        }
        effects
    }

    fn mouse_input(&mut self, event: InputEvent, scripts: &mut Scripts<'_>) -> Vec<Effect> {
        match event {
            InputEvent::PointerDown { x, y, ref button } => {
                let button = button_number(button);
                let detail = self.mouse.count(x, y);
                let target = self.mouse_target(x, y);
                self.fire_mouse(scripts, "mousedown", target, button, x, y, detail);
                let link = (button == 0)
                    .then(|| self.hover_link_url.clone())
                    .flatten()
                    .map(|url| (url, self.hover_link_policy.map(Into::into)));
                let mut effects = self.input(event);
                if link.is_some() {
                    // the link is the click's to follow; a press on a link activates nothing else
                    effects.retain(|effect| !matches!(effect, Effect::Navigate { .. }));
                }
                self.mouse.press = Some(Press {
                    target,
                    button,
                    link,
                    detail,
                });
                effects
            }
            InputEvent::PointerUp { x, y, ref button } => {
                let button = button_number(button);
                let mut effects = self.input(event);
                let target = self.mouse_target(x, y);
                let press = self.mouse.press.take().filter(|press| press.button == button);
                let detail = press.as_ref().map_or(1, |press| press.detail);
                self.fire_mouse(scripts, "mouseup", target, button, x, y, detail);
                let Some(press) = press else {
                    return effects;
                };
                // UI Events 3.5: the click goes to the nearest element both the press and the
                // release were in
                let Some(clicked) = press
                    .target
                    .zip(target)
                    .and_then(|(down, up)| self.common_ancestor(down, up))
                else {
                    return effects;
                };
                let not_canceled = self.fire_mouse(scripts, "click", Some(clicked), button, x, y, detail);
                let link = press
                    .link
                    .filter(|_| not_canceled)
                    .filter(|(url, _)| self.hover_link_url.as_deref() == Some(url.as_str()))
                    // what a `javascript:` URL would run is the page's own business; it is not a place
                    .filter(|(url, _)| {
                        !url.trim_start()
                            .get(..11)
                            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("javascript:"))
                    });
                if let Some((url, referrer_policy)) = link {
                    effects.push(Effect::Navigate {
                        url,
                        post: false,
                        body: None,
                        referrer_policy,
                    });
                }
                if detail == 2 {
                    self.fire_mouse(scripts, "dblclick", Some(clicked), button, x, y, detail);
                }
                effects
            }
            other => self.input(other),
        }
    }

    /// The element under viewport point `(x, y)`: for a text node, its parent.
    fn mouse_target(&self, x: f64, y: f64) -> Option<NodeId> {
        let doc = self.document.as_deref()?;
        let (leaf, _) = input::hit_at(
            self.active_layer_list().map(|l| &**l),
            (self.scroll_x, self.scroll_y),
            x,
            y,
        );
        let leaf = leaf?;
        if doc.node_type(leaf) == NodeType::TextNode {
            doc.parent(leaf)
        } else {
            Some(leaf)
        }
    }

    /// The nearest node `a` and `b` are both in.
    fn common_ancestor(&self, a: NodeId, b: NodeId) -> Option<NodeId> {
        let doc = self.document.as_deref()?;
        let mut of_a = vec![a];
        while let Some(parent) = of_a.last().and_then(|&node| doc.parent(node)) {
            of_a.push(parent);
        }
        let mut node = Some(b);
        while let Some(at) = node {
            if of_a.contains(&at) {
                return Some(at);
            }
            node = doc.parent(at);
        }
        None
    }

    /// Fires mouse event `kind` at `target`, lent the document: false when a listener canceled
    /// it. Without a target nothing is fired.
    #[allow(clippy::too_many_arguments)] // an event's fields
    fn fire_mouse(
        &mut self,
        scripts: &mut Scripts<'_>,
        kind: &'static str,
        target: Option<NodeId>,
        button: i16,
        x: f64,
        y: f64,
        detail: i32,
    ) -> bool {
        let Some(target) = target else {
            return true;
        };
        let event = MouseInput {
            kind,
            target,
            button,
            client_x: x,
            client_y: y,
            detail,
        };
        let mut not_canceled = true;
        self.lend_to_scripts(&mut |lent| match scripts.dispatch_mouse(&event, lent) {
            Ok(fired) => not_canceled = fired,
            Err(e) => log::debug!("a {kind} listener was ended: {e}"),
        });
        not_canceled
    }
}
