//! Events that cross shadow boundaries on V8: the event path through slots and shadow roots,
//! retargeting, `composedPath()` and the composed flag, over declarative shadow roots.

// panics are how a test helper fails
#![allow(clippy::panic)]

use std::cell::RefCell;
use std::rc::Rc;

use gosub_css3::system::Css3System;
use gosub_html5::document::builder::DocumentBuilderImpl;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::parser::Html5Parser;
use gosub_interface::config::ModuleConfiguration;
use gosub_interface::document::Document as _;
use gosub_interface::script::{DomEvent, EventDetail, EventTarget, KeyInit};
use gosub_js::{Caught, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_dom::{DocHandle, MouseInit};
use gosub_js_v8::V8;
use gosub_shared::byte_stream::{ByteStream, Encoding};
use gosub_shared::node::NodeId;

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

type Doc = DocumentImpl<Config>;

fn parse(html: &str) -> Rc<RefCell<Doc>> {
    let mut stream = ByteStream::from_str(html, Encoding::UTF8);
    let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
    if let Err(e) = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, None) {
        panic!("parse failed: {e}");
    }
    Rc::new(RefCell::new(doc))
}

/// The element whose `id` is `id`, in the document or in any shadow tree of it.
fn find(doc: &Doc, id: &str) -> NodeId {
    let mut stack = vec![doc.root()];
    while let Some(node) = stack.pop() {
        if doc.attribute(node, "id") == Some(id) {
            return node;
        }
        stack.extend(doc.children(node).iter().copied());
        stack.extend(doc.shadow_root(node));
    }
    panic!("no element #{id}");
}

/// One step of a test: a script that is true, or an event the engine fires at an element
/// (by its id, which may be in a shadow tree), as the user's input would.
enum Step<'a> {
    Js(&'a str),
    Click(&'a str),
    Key(&'a str),
    Plain(&'a str, &'a str),
    Focus(&'a str, &'a str, Option<&'a str>),
}

fn run(html: &str, steps: &[Step<'_>]) {
    V8::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: Vec::new(),
    });
    let mut realm = match <V8 as Runtime>::Realm::new(&RealmOptions::default()) {
        Ok(realm) => realm,
        Err(err) => panic!("no realm: {err}"),
    };
    let doc = parse(html);
    let node = |id: &str| find(&doc.borrow(), id);
    let handle: DocHandle = Rc::clone(&doc) as DocHandle;
    realm.enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, handle)).is_err() {
            panic!("install failed");
        }
    });
    let origin = ScriptOrigin {
        url: "test.js".to_owned(),
        ..Default::default()
    };
    let fire = |target: NodeId, kind: &str, detail: EventDetail| {
        DomEvent::new(EventTarget::Node(target), kind, true, true, detail)
    };
    for step in steps {
        let event = match step {
            Step::Js(script) => {
                // true passes; anything else fails with what it gave, such as the log
                realm.enter(|s| {
                    match s.try_catch(|s| {
                        let value = s.evaluate(script, &origin)?;
                        s.to_string(value)
                    }) {
                        Ok(text) if text == "true" => {}
                        Ok(text) => panic!("{script}: {text}"),
                        Err(Caught::Exception { message, .. }) => panic!("{script}: {message}"),
                        Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
                    }
                });
                continue;
            }
            Step::Click(id) => {
                let target = node(id);
                realm.enter(|s| {
                    let fired =
                        s.try_catch(|s| gosub_js_dom::fire_mouse::<V8>(s, target, "click", MouseInit::default(), true));
                    if fired.is_err() {
                        panic!("click at #{id} failed");
                    }
                });
                continue;
            }
            Step::Key(id) => fire(node(id), "keydown", EventDetail::Keyboard(KeyInit::default())),
            Step::Plain(id, kind) => fire(node(id), kind, EventDetail::Plain),
            Step::Focus(id, kind, related) => fire(
                node(id),
                kind,
                EventDetail::Focus {
                    related: related.map(node),
                },
            ),
        };
        realm.enter(|s| {
            if s.try_catch(|s| gosub_js_dom::fire_event::<V8>(s, &event)).is_err() {
                panic!("firing {} failed", event.kind);
            }
        });
    }
}

/// Puts `log`, `who(node)` and `path(event)` on the global: `who` gives `window`, or a node's name and id.
const SETUP: &str = "globalThis.log = [];
    globalThis.who = (n) => n === window ? 'window' : n === null ? 'null' : n.nodeName + (n.id ? '#' + n.id : '');
    globalThis.path = (e) => e.composedPath().map(who).join(' ');
    true";

const OPEN: &str = "<body><div id=h><template shadowrootmode=open><p id=p><span id=in>x</span></p></template></div>\
    <span id=out></span></body>";

const CLOSED: &str = "<body><div id=h><template shadowrootmode=closed><p id=p>\
    <span id=in onclick=\"log.push('inside: ' + path(event))\">x</span></p></template></div></body>";

#[test]
fn a_click_inside_an_open_shadow_root_reaches_the_document_with_the_host_as_target() {
    run(
        OPEN,
        &[
            Step::Js(SETUP),
            Step::Js(
                "document.addEventListener('click', e => log.push('document ' + who(e.target) + ' '
                     + e.composed + ' ' + e.isTrusted + ' ' + e.eventPhase), true);
                 document.getElementById('h').addEventListener('click', e => log.push('host ' + who(e.target)
                     + ' ' + e.eventPhase));
                 window.addEventListener('click', e => log.push('window ' + who(e.target)));
                 true",
            ),
            Step::Click("in"),
            Step::Js("log.join() === 'document DIV#h true true 1,host DIV#h 2,window DIV#h' || log.join()"),
        ],
    );
}

#[test]
fn listeners_inside_the_shadow_tree_see_the_inner_target() {
    run(
        "<body><div id=h><template shadowrootmode=open><p id=p onclick=\"log.push('p ' + who(event.target)
            + ' ' + event.eventPhase)\"><span id=in onclick=\"log.push('in ' + who(event.target)
            + ' ' + event.eventPhase)\">x</span></p></template></div></body>",
        &[
            Step::Js(SETUP),
            Step::Js("document.addEventListener('click', e => log.push('document ' + who(e.target))); true"),
            Step::Click("in"),
            Step::Js("log.join() === 'in SPAN#in 2,p SPAN#in 3,document DIV#h' || log.join()"),
        ],
    );
}

#[test]
fn composed_path_lists_the_inner_nodes_of_an_open_root() {
    run(
        OPEN,
        &[
            Step::Js(SETUP),
            Step::Js("document.addEventListener('click', e => log.push(path(e))); true"),
            Step::Click("in"),
            Step::Js("log.join() === 'SPAN#in P#p #document-fragment DIV#h BODY HTML #document window' || log.join()"),
            // outside a dispatch the path is empty
            Step::Js("document.addEventListener('click', e => globalThis.kept = e); true"),
            Step::Click("in"),
            Step::Js("kept.composedPath().length === 0"),
        ],
    );
}

#[test]
fn composed_path_hides_a_closed_root_from_listeners_outside_it() {
    run(
        CLOSED,
        &[
            Step::Js(SETUP),
            Step::Js(
                "document.addEventListener('click', e => log.push('document: ' + path(e) + ' ' + who(e.target))); true",
            ),
            Step::Click("in"),
            Step::Js(
                "log.join() === 'inside: SPAN#in P#p #document-fragment DIV#h BODY HTML #document window,\
                 document: DIV#h BODY HTML #document window DIV#h' || log.join()",
            ),
        ],
    );
}

#[test]
fn a_non_composed_event_stops_at_the_shadow_root_and_a_composed_one_does_not() {
    run(
        OPEN,
        &[
            Step::Js(SETUP),
            // the inner node and its shadow root, from the path of an open root
            Step::Js(
                "document.addEventListener('click', e => { globalThis.inner = e.composedPath()[0];
                     globalThis.root = e.composedPath()[2]; }, { once: true }); true",
            ),
            Step::Click("in"),
            Step::Js(
                "root.addEventListener('x', e => log.push('root ' + who(e.target) + ' ' + e.composed));
                 document.getElementById('h').addEventListener('x', e => log.push('host ' + who(e.target)));
                 document.addEventListener('x', e => log.push('document ' + who(e.target)));
                 inner.dispatchEvent(new CustomEvent('x', { bubbles: true }));
                 log.join() === 'root SPAN#in false' || log.join()",
            ),
            Step::Js(
                "log = []; inner.dispatchEvent(new CustomEvent('x', { bubbles: true, composed: true }));
                 log.join() === 'root SPAN#in true,host DIV#h,document DIV#h' || log.join()",
            ),
            Step::Js(
                "log = []; inner.dispatchEvent(new Event('x', { bubbles: true, composed: true }));
                 log.join() === 'root SPAN#in true,host DIV#h,document DIV#h' || log.join()",
            ),
            // a non-composed event fired at the shadow root itself stops there too
            Step::Js(
                "log = []; root.dispatchEvent(new Event('x', { bubbles: true }));
                 log.join() === 'root #document-fragment false' || log.join()",
            ),
        ],
    );
}

/// A host in `mode` with a default slot (with `attributes`) and one named `b`, and three light
/// children: one for each slot and one that no slot takes.
fn slots(mode: &str, attributes: &str) -> String {
    format!(
        "<body><div id=h><template shadowrootmode={mode}><p id=p><slot id=s{attributes}></slot>\
         <slot id=b name=b></slot></p></template><span id=light></span><span id=named slot=b></span>\
         <span id=lost slot=nowhere></span></div></body>"
    )
}

#[test]
fn a_slotted_light_child_passes_through_its_slot() {
    run(
        &slots("open", ""),
        &[
            Step::Js(SETUP),
            Step::Js(
                "document.addEventListener('x', e => log.push(path(e) + ' ' + who(e.target)));
                 ['light', 'named', 'lost'].forEach(id => document.getElementById(id).dispatchEvent(
                     new Event('x', { bubbles: true })));
                 log.join() === 'SPAN#light SLOT#s P#p #document-fragment DIV#h BODY HTML #document window SPAN#light,\
                     SPAN#named SLOT#b P#p #document-fragment DIV#h BODY HTML #document window SPAN#named,\
                     SPAN#lost DIV#h BODY HTML #document window SPAN#lost' || log.join()",
            ),
            // the slot's listeners see the light child as the target: it is not in their tree
            Step::Js(
                "log = []; document.addEventListener('click', e => {
                     const slot = e.composedPath()[1];
                     slot.addEventListener('y', e => log.push('slot ' + who(e.target) + ' ' + e.eventPhase));
                 }, { once: true });
                 document.getElementById('light').click();
                 document.getElementById('light').dispatchEvent(new Event('y', { bubbles: true }));
                 log.join() === 'slot SPAN#light 3' || log.join()",
            ),
        ],
    );
}

#[test]
fn a_slot_in_a_closed_root_is_hidden_from_listeners_outside_it() {
    run(
        &slots("closed", " onclick=\"log.push('slot: ' + path(event))\""),
        &[
            Step::Js(SETUP),
            Step::Js(
                "document.addEventListener('click', e => log.push('document: ' + path(e)));
                 document.getElementById('light').click();
                 log.join() === 'slot: SPAN#light SLOT#s P#p #document-fragment DIV#h BODY HTML #document window,\
                     document: SPAN#light DIV#h BODY HTML #document window' || log.join()",
            ),
        ],
    );
}

#[test]
fn nested_shadow_roots_retarget_at_each_level() {
    run(
        "<body><div id=h><template shadowrootmode=open><div id=h2 onclick=\"log.push('h2 ' + who(event.target))\">\
         <template shadowrootmode=closed><span id=in onclick=\"log.push('in ' + who(event.target))\">x</span>\
         </template></div></template></div></body>",
        &[
            Step::Js(SETUP),
            Step::Js("document.addEventListener('click', e => log.push('document ' + who(e.target) + ': ' + path(e))); true"),
            Step::Click("in"),
            Step::Js(
                "log.join() === 'in SPAN#in,h2 DIV#h2,document DIV#h: DIV#h2 #document-fragment DIV#h BODY HTML #document window' || log.join()",
            ),
        ],
    );
}

#[test]
fn the_engines_key_focus_and_input_events_are_composed() {
    run(
        "<body><div id=h><template shadowrootmode=open><input id=in><input id=other></template></div>\
         <input id=out></body>",
        &[
            Step::Js(SETUP),
            Step::Js(
                "['keydown', 'input', 'change', 'focusin', 'focusout'].forEach(type =>
                     document.addEventListener(type, e => log.push(type + ' ' + who(e.target) + ' '
                         + e.composed + (e.relatedTarget !== undefined ? ' ' + who(e.relatedTarget) : ''))));
                 true",
            ),
            Step::Key("in"),
            Step::Plain("in", "input"),
            Step::Plain("in", "change"),
            // into the shadow tree from outside: relatedTarget stays, target is retargeted
            Step::Focus("in", "focusin", Some("out")),
            // out of it: the inner node is retargeted as relatedTarget
            Step::Focus("out", "focusin", Some("in")),
            // a move inside the shadow tree is not heard outside it
            Step::Focus("other", "focusin", Some("in")),
            Step::Focus("in", "focusout", Some("other")),
            Step::Js(
                "log.join() === 'keydown DIV#h true,input DIV#h true,focusin DIV#h true INPUT#out,\
                 focusin INPUT#out true DIV#h' || log.join()",
            ),
            // an event whose relatedTarget is inside its target's shadow tree goes nowhere
            Step::Js(
                "document.addEventListener('focusin', e => globalThis.inner = e.composedPath()[0], { once: true });
                 true",
            ),
            Step::Focus("in", "focusin", Some("out")),
            Step::Js(
                "const g = new FocusEvent('g', { relatedTarget: inner, bubbles: true, composed: true }); let heard = 0;
                 document.addEventListener('g', () => heard++);
                 document.getElementById('h').dispatchEvent(g); heard === 0 && g.target === null",
            ),
            // a relatedTarget that is not a node is left as it is
            Step::Js(
                "const f = new FocusEvent('f', { relatedTarget: window }); let seen;
                 document.getElementById('out').addEventListener('f', e => seen = e.relatedTarget);
                 document.getElementById('out').dispatchEvent(f); seen === window && f.relatedTarget === window",
            ),
        ],
    );
}

#[test]
fn a_checkbox_in_a_shadow_tree_fires_a_composed_input_and_a_change_that_is_not() {
    run(
        "<body><div id=h><template shadowrootmode=open><input id=c type=checkbox></template></div></body>",
        &[
            Step::Js(SETUP),
            Step::Js(
                "document.addEventListener('click', e => globalThis.box = e.composedPath()[0], { once: true });
                 ['input', 'change'].forEach(type => document.addEventListener(type, e => log.push(type + ' '
                     + who(e.target))));
                 true",
            ),
            Step::Click("c"),
            Step::Js("box.click(); box.checked && log.join() === 'input DIV#h' || log.join()"),
        ],
    );
}

/// DOM 2.9 step 8: a dispatch whose outermost target is still in a shadow tree leaves no
/// target behind; one that left the tree keeps the host.
#[test]
fn the_target_is_cleared_after_a_dispatch_that_stays_in_a_shadow_tree() {
    run(
        OPEN,
        &[
            Step::Js(SETUP),
            Step::Js("document.addEventListener('click', e => globalThis.kept = e); true"),
            Step::Click("in"),
            Step::Js("who(kept.target) === 'DIV#h' && kept.currentTarget === null"),
            Step::Js(
                "document.addEventListener('click', e => globalThis.inner = e.composedPath()[0], { once: true }); true",
            ),
            Step::Click("in"),
            Step::Js(
                "const local = new Event('x', { bubbles: true }); inner.dispatchEvent(local);
                 const composed = new Event('x', { bubbles: true, composed: true }); inner.dispatchEvent(composed);
                 local.target === null && who(composed.target) === 'DIV#h'",
            ),
            Step::Click("out"),
            Step::Js("who(kept.target) === 'SPAN#out'"),
        ],
    );
}

/// Builds `deep`, a chain of 20000 elements under the body, deeper than the parser allows,
/// `other`, a second one, and `ms(f)`, how long `f()` takes in milliseconds.
const DEEP: &str = "globalThis.deep = document.body; globalThis.other = document.body;
    for (let i = 0; i < 20000; i++) deep = deep.appendChild(document.createElement('div'));
    for (let i = 0; i < 20000; i++) other = other.appendChild(document.createElement('p'));
    globalThis.ms = (f) => { const t = Date.now(); f(); return Date.now() - t; };
    true";

/// The path of a deep node, and the relatedTarget at each of its stops, take one walk up the
/// tree, not one for every stop.
#[test]
fn the_path_of_a_deep_node_is_built_in_one_walk() {
    run(
        "<body></body>",
        &[
            Step::Js(DEEP),
            Step::Js(
                "const took = ms(() => deep.dispatchEvent(new FocusEvent('x', { bubbles: true, relatedTarget: other })));
                 took < 3500 || took",
            ),
        ],
    );
}

/// Each stop of a deep node's path finds its shadow-adjusted target without looking back
/// along the path.
#[test]
fn a_deep_node_dispatches_in_time_linear_in_its_depth() {
    run(
        "<body></body>",
        &[
            Step::Js(DEEP),
            Step::Js(
                "const took = ms(() => { for (let i = 0; i < 3; i++) deep.dispatchEvent(new Event('x', { bubbles: true })); });
                 took < 2000 || took",
            ),
        ],
    );
}

/// A user's click in a disabled button ends before the button, in a shadow tree: its target is
/// not left for a script to find, as no stop outside that tree retargets it.
#[test]
fn a_click_a_disabled_button_in_a_shadow_tree_stopped_keeps_no_target() {
    run(
        "<div id=host><template shadowrootmode=open><button disabled><span id=in>x</span></button></template></div>",
        &[
            Step::Js(
                "globalThis.kept = null; globalThis.outside = 0; \
                 document.addEventListener('click', () => outside++); \
                 document.getElementById('host').shadowRoot.getElementById('in') \
                     .addEventListener('click', (e) => { kept = e; seenTarget = e.target.id; }); \
                 globalThis.seenTarget = ''; true",
            ),
            Step::Click("in"),
            Step::Js("seenTarget === 'in' && kept.target === null && outside === 0"),
        ],
    );
}
