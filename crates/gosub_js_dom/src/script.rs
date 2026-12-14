//! Script elements a script makes and inserts (HTML 4.12.1.1, "prepare the script element").
//!
//! The parser runs the scripts it makes. One a script makes with `createElement` has not
//! started; it starts when it becomes connected, and an inline classic one runs right then,
//! inside the call that inserted it. A script element the parser made, moved by a script,
//! never runs again: it is not in the set.

use gosub_js::{Caught, DomString, JsResult, Runtime, Scope, ScriptOrigin};
use gosub_js_api::console;
use gosub_shared::node::NodeId;

use crate::realm::{dom, read, subtree};
use crate::tree::DomTree;

/// Whether `id` is an HTML `script` element.
fn is_script(doc: &dyn DomTree, id: NodeId) -> bool {
    doc.is_html_element(id) && doc.local_name(id) == Some("script")
}

/// `id` was made by the bindings: a script element among them has not started.
pub(crate) fn created<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<()> {
    if read::<R, _>(s, |doc| is_script(doc, id))? {
        dom::<R>(s)?.unstarted_scripts.borrow_mut().insert(id);
    }
    Ok(())
}

/// What a script element that starts does.
enum Start {
    /// Inline: run its text now.
    Inline { source: String, url: String },
    /// Not started: no text and no `src`, or not classic JavaScript. It may start later.
    Wait,
    /// Started, and nothing runs: a `src`, which is not fetched yet.
    Skip,
}

fn start(doc: &dyn DomTree, id: NodeId) -> Start {
    let attribute = |name: &str| {
        doc.get_attribute(id, &DomString::from(name))
            .map(|value| value.to_string_lossy().into_owned())
    };
    if attribute("src").is_some() {
        return Start::Skip;
    }
    let source = DomString::concat(doc.children(id).iter().filter_map(|&child| doc.text(child)));
    if source.is_empty() {
        return Start::Wait;
    }
    if !gosub_html5::parser::is_classic_script_type(attribute("type").as_deref(), attribute("language").as_deref()) {
        return Start::Wait;
    }
    Start::Inline {
        source: source.to_string_lossy().into_owned(),
        url: doc.url().unwrap_or_default(),
    }
}

/// After an insertion of `moved`: starts each unstarted script element now connected under
/// them, in tree order. An inline one runs here; what it throws is reported and the
/// insertion goes on. Only a termination is an error.
pub(crate) fn inserted<'s, R: Runtime>(s: &mut R::Scope<'s>, moved: &[NodeId]) -> JsResult<()> {
    let data = dom::<R>(s)?;
    if data.unstarted_scripts.borrow().is_empty() {
        return Ok(());
    }
    let mut scripts = Vec::new();
    for &node in moved {
        let found = read::<R, _>(s, |doc| {
            subtree(doc, node)
                .into_iter()
                .filter(|&id| data.unstarted_scripts.borrow().contains(&id) && doc.is_connected(id))
                .collect::<Vec<_>>()
        })?;
        scripts.extend(found);
    }
    for id in scripts {
        // an earlier one may have taken it out again, or run it by inserting it itself
        let ready = read::<R, _>(s, |doc| doc.is_connected(id).then(|| start(doc, id)))?;
        let Some(start) = ready else { continue };
        if matches!(start, Start::Wait) {
            continue;
        }
        if !data.unstarted_scripts.borrow_mut().remove(&id) {
            continue;
        }
        if let Start::Inline { source, url } = start {
            let origin = ScriptOrigin {
                url,
                ..Default::default()
            };
            match s.try_catch(|s| s.evaluate(&source, &origin).map(drop)) {
                Ok(()) => {}
                Err(Caught::Exception { message, .. }) => console::report::<R>(s, &message),
                Err(Caught::Terminated(ended)) => return Err(ended.into()),
            }
        }
    }
    Ok(())
}
