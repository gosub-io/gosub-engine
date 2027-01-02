//! The DOM events a page's listeners get for what the user does (UI Events, HTML 4.10.5.5):
//! a key before the engine acts on it, and what the engine's action changed after it - focus,
//! a typed value, a toggled checkbox, a picked option.
//!
//! Focus a listener moves (`el.focus()`) fires its events in the realm; what is compared here
//! is only what the engine itself changed, so those are not fired twice.

use super::EventHost;
use crate::engine::edit;
use crate::engine::events::Modifiers;
use gosub_interface::document::Document as _;
use gosub_interface::script::{DomEvent, EventDetail, EventTarget, KeyInit};
use gosub_shared::node::NodeId;
use std::collections::HashMap;

/// The text field whose `change` is owed: the user changed its value (`edited`) since it got
/// the focus or since its last `change`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChangeWatch {
    node: NodeId,
    edited: bool,
}

/// What a key event says of the key: `keypress` (a character) gives its code as `keyCode` and
/// `charCode`; `keydown` and `keyup` give the legacy virtual key code as `keyCode`.
pub(crate) fn key_init(key: &str, modifiers: Modifiers, press: bool) -> KeyInit {
    let (key_code, char_code) = if press {
        let code = if key == "Enter" {
            13
        } else {
            key.chars().next().map_or(0, u32::from)
        };
        (code, code)
    } else {
        (key_code(key), 0)
    };
    KeyInit {
        key: key.to_owned(),
        code: key_code_name(key),
        key_code,
        char_code,
        ctrl: modifiers.contains(Modifiers::CONTROL),
        shift: modifiers.contains(Modifiers::SHIFT),
        alt: modifiers.contains(Modifiers::ALT),
        meta: modifiers.contains(Modifiers::META),
    }
}

/// The legacy `keyCode` of `key` on a US layout (UI Events 7.3.3); 0 for keys it has none for.
fn key_code(key: &str) -> u32 {
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return match c {
            'a'..='z' => u32::from(c.to_ascii_uppercase()),
            'A'..='Z' | '0'..='9' | ' ' => u32::from(c),
            ';' | ':' => 186,
            '=' | '+' => 187,
            ',' | '<' => 188,
            '-' | '_' => 189,
            '.' | '>' => 190,
            '/' | '?' => 191,
            '`' | '~' => 192,
            '[' | '{' => 219,
            '\\' | '|' => 220,
            ']' | '}' => 221,
            '\'' | '"' => 222,
            ')' => 48,
            '!' => 49,
            '@' => 50,
            '#' => 51,
            '$' => 52,
            '%' => 53,
            '^' => 54,
            '&' => 55,
            '*' => 56,
            '(' => 57,
            _ => 0,
        };
    }
    match key {
        "Backspace" => 8,
        "Tab" => 9,
        "Enter" => 13,
        "Shift" => 16,
        "Control" => 17,
        "Alt" => 18,
        "Pause" => 19,
        "CapsLock" => 20,
        "Escape" => 27,
        "PageUp" => 33,
        "PageDown" => 34,
        "End" => 35,
        "Home" => 36,
        "ArrowLeft" => 37,
        "ArrowUp" => 38,
        "ArrowRight" => 39,
        "ArrowDown" => 40,
        "Insert" => 45,
        "Delete" => 46,
        "Meta" => 91,
        "ContextMenu" => 93,
        _ => match key.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()) {
            Some(n @ 1..=24) => 111 + n,
            _ => 0,
        },
    }
}

/// The `code` of `key`: the physical key, guessed from the key it gave on a US layout, as the
/// embedder sends only the key.
fn key_code_name(key: &str) -> String {
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphabetic() => format!("Key{}", c.to_ascii_uppercase()),
        (Some(c), None) if c.is_ascii_digit() => format!("Digit{c}"),
        (Some(' '), None) => "Space".to_owned(),
        (Some(_), None) => String::new(),
        _ => key.to_owned(),
    }
}

/// Whether `key` makes a character: a `keypress` comes after its `keydown`.
fn makes_character(key: &str, modifiers: Modifiers) -> bool {
    if modifiers.intersects(Modifiers::CONTROL | Modifiers::META) {
        return false;
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => !c.is_control(),
        _ => key == "Enter",
    }
}

fn node_event(target: NodeId, kind: &str, bubbles: bool, cancelable: bool) -> DomEvent {
    DomEvent::new(EventTarget::Node(target), kind, bubbles, cancelable, EventDetail::Plain)
}

/// Where a key goes: the focused element, else the body.
fn key_target<H: EventHost>(host: &H) -> Option<NodeId> {
    if let Some(focused) = host.interaction_snapshot().focused_node() {
        return Some(focused);
    }
    let doc = host.document()?;
    let html = doc
        .children(doc.root())
        .iter()
        .copied()
        .find(|&n| doc.tag_name(n) == Some("html"))?;
    let body = doc
        .children(html)
        .iter()
        .copied()
        .find(|&n| doc.tag_name(n) == Some("body"));
    Some(body.unwrap_or(html))
}

/// The focused node when it is a text control, and its value.
fn focused_text<H: EventHost>(host: &H) -> Option<(NodeId, String)> {
    let doc = host.document()?;
    let node = host.interaction_snapshot().focused_node()?;
    edit::text_entry_kind(&doc, node)?;
    Some((node, super::PageInput::edit_state(host, node).value))
}

/// `keydown`, then `keypress` for a key that makes a character, at the focused element. False
/// when a listener canceled one: the engine does not act on the key then. Enter in a text
/// field commits it first (`change`), as it does before the form is submitted.
pub(crate) fn key_down<H: EventHost>(host: &mut H, key: &str, modifiers: Modifiers) -> bool {
    let Some(target) = key_target(host) else {
        return true;
    };
    let down = DomEvent::new(
        EventTarget::Node(target),
        "keydown",
        true,
        true,
        EventDetail::Keyboard(key_init(key, modifiers, false)),
    );
    if !host.fire(down) {
        return false;
    }
    if makes_character(key, modifiers) {
        // a keydown listener may have moved the focus
        let Some(target) = key_target(host) else {
            return true;
        };
        let press = DomEvent::new(
            EventTarget::Node(target),
            "keypress",
            true,
            true,
            EventDetail::Keyboard(key_init(key, modifiers, true)),
        );
        if !host.fire(press) {
            return false;
        }
    }
    if key == "Enter" && !modifiers.intersects(Modifiers::CONTROL | Modifiers::META) {
        commit(host);
    }
    true
}

pub(crate) fn key_up<H: EventHost>(host: &mut H, key: &str, modifiers: Modifiers) {
    if let Some(target) = key_target(host) {
        let up = DomEvent::new(
            EventTarget::Node(target),
            "keyup",
            true,
            true,
            EventDetail::Keyboard(key_init(key, modifiers, false)),
        );
        host.fire(up);
    }
}

/// `change` at the focused single-line text field when the user changed it since the last
/// one. Enter in a textarea is a new line, not a commit: its `change` waits for the blur.
fn commit<H: EventHost>(host: &mut H) {
    let Some(focused) = host.interaction_snapshot().focused_node() else {
        return;
    };
    let single_line = host
        .document()
        .is_some_and(|doc| edit::text_entry_kind(&doc, focused) == Some(false));
    if !single_line {
        return;
    }
    let watch = &mut host.page_input().change_watch;
    if *watch
        != Some(ChangeWatch {
            node: focused,
            edited: true,
        })
    {
        return;
    }
    *watch = Some(ChangeWatch {
        node: focused,
        edited: false,
    });
    host.fire(node_event(focused, "change", true, false));
}

/// The state an action of the engine may change, as the page's listeners are told of it.
pub(crate) struct Seen {
    focus: Option<NodeId>,
    text: Option<(NodeId, String)>,
    checked: HashMap<NodeId, bool>,
    selected: HashMap<NodeId, NodeId>,
}

impl Seen {
    pub(crate) fn of<H: EventHost>(host: &H) -> Self {
        let state = host.interaction();
        Self {
            focus: host.interaction_snapshot().focused_node(),
            text: focused_text(host),
            checked: state.checked.clone(),
            selected: state.selected.clone(),
        }
    }

    /// Fires what changed since `self` was read: `change` at a text field the user left after
    /// changing it, the focus events, `input` at the field typed into, and `input` and `change`
    /// at a checkbox the user toggled, a radio button it checked and a select it picked from.
    pub(crate) fn fire_changes<H: EventHost>(self, host: &mut H) {
        let focus = host.interaction_snapshot().focused_node();
        if focus != self.focus {
            if let Some(before) = self.focus {
                if host.page_input().change_watch
                    == Some(ChangeWatch {
                        node: before,
                        edited: true,
                    })
                {
                    host.fire(node_event(before, "change", true, false));
                }
            }
            let moved = |target: NodeId, kind: &str, bubbles: bool, related: Option<NodeId>| {
                DomEvent::new(
                    EventTarget::Node(target),
                    kind,
                    bubbles,
                    false,
                    EventDetail::Focus { related },
                )
            };
            if let Some(before) = self.focus {
                host.fire(moved(before, "blur", false, focus));
                host.fire(moved(before, "focusout", true, focus));
            }
            if let Some(after) = focus {
                host.fire(moved(after, "focus", false, self.focus));
                host.fire(moved(after, "focusin", true, self.focus));
            }
            let watch = focused_text(host).map(|(node, _)| ChangeWatch { node, edited: false });
            host.page_input().change_watch = watch;
        } else if let (Some((node, before)), Some((now, after))) = (&self.text, focused_text(host)) {
            if *node == now && *before != after {
                host.page_input().change_watch = Some(ChangeWatch {
                    node: now,
                    edited: true,
                });
                host.fire(node_event(now, "input", true, false));
            }
        }

        let Some(doc) = host.document() else {
            return;
        };
        let toggled: Vec<NodeId> = host
            .interaction()
            .checked
            .iter()
            .filter(|(node, &checked)| {
                let before = match self.checked.get(node) {
                    Some(&before) => before,
                    None => doc.attribute(**node, "checked").is_some(),
                };
                // a radio button the user unchecked by checking another gets no event
                before != checked && (checked || edit::toggle_kind(&doc, **node) == Some(false))
            })
            .map(|(&node, _)| node)
            .collect();
        let picked: Vec<NodeId> = host
            .interaction()
            .selected
            .iter()
            .filter(|(select, option)| self.selected.get(select) != Some(option))
            .map(|(&select, _)| select)
            .collect();
        for node in toggled.into_iter().chain(picked) {
            host.fire(node_event(node, "input", true, false));
            host.fire(node_event(node, "change", true, false));
        }
    }
}
