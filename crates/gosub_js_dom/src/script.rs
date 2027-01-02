//! Script elements a script makes and inserts (HTML 4.12.1.1, "prepare the script element").
//!
//! The parser runs the scripts it makes. One a script makes with `createElement` has not
//! started; it starts when it becomes connected, and an inline classic one runs right then,
//! inside the call that inserted it. One with a `src` is fetched by the host's loader
//! ([`set_script_loader`]) and runs when the host hands back what came
//! ([`run_loaded_script`]), with `load` or `error` fired at it. A script element the parser
//! made, moved by a script, never runs again: it is not in the set.

use std::rc::Rc;

use gosub_js::{Caught, DomString, JsResult, Runtime, Scope, ScriptOrigin};
use gosub_js_api::console;
use gosub_shared::node::NodeId;

use crate::event::{fire, FireAt};
use crate::realm::{dom, enter_script, leave_script, read, subtree};
use crate::tree::DomTree;

/// Starts fetching the script for the element, from the absolute URL; `None` for a `src`
/// that is no URL, which fails to load. Must not call back into the realm: the host runs what
/// came later, with [`run_loaded_script`].
pub type Loader = dyn Fn(NodeId, Option<String>);

/// The scripts the realm's scripts insert with a `src` are fetched by `loader` from now on.
pub fn set_script_loader<'s, R: Runtime>(s: &mut R::Scope<'s>, loader: Rc<Loader>) -> JsResult<()> {
    *dom::<R>(s)?.script_loader.borrow_mut() = Some(loader);
    Ok(())
}

/// Runs the script `element` asked for from `url`, as it came (`None`: it could not be
/// had), and fires `load` at the element after it, or `error` instead. What the script or a
/// listener throws is reported, the script's own as `muted_errors` says
/// ([`ScriptOrigin::muted_errors`]); only a termination is an error. For the host, outside
/// any script.
pub fn run_loaded_script<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    element: NodeId,
    url: &str,
    source: Option<&str>,
    muted_errors: bool,
) -> JsResult<()> {
    let Some(source) = source else {
        return fire::<R>(s, FireAt::Node(element), "error", false);
    };
    let origin = ScriptOrigin {
        url: url.to_owned(),
        muted_errors,
        ..Default::default()
    };
    run::<R>(s, element, source, &origin)?;
    fire::<R>(s, FireAt::Node(element), "load", false)
}

/// Runs the classic script of `element`, which is `document.currentScript` meanwhile; what it
/// throws is reported.
fn run<'s, R: Runtime>(s: &mut R::Scope<'s>, element: NodeId, source: &str, origin: &ScriptOrigin) -> JsResult<()> {
    enter_script::<R>(s, Some(element))?;
    let ran = s.try_catch(|s| s.evaluate(source, origin).map(drop));
    leave_script::<R>(s)?;
    match ran {
        Ok(()) => Ok(()),
        Err(Caught::Exception {
            value,
            message,
            position,
        }) => console::report_exception::<R>(s, value, &message, &position).map_err(Into::into),
        Err(Caught::Terminated(ended)) => Err(ended.into()),
    }
}

/// Whether `id` is an HTML `script` element.
fn is_script(doc: &dyn DomTree, id: NodeId) -> bool {
    doc.is_html_element(id) && doc.local_name(id) == Some("script")
}

/// `id` was made by the bindings: a script element among them has not started.
pub(crate) fn created<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<()> {
    if read::<R, _>(s, |doc| is_script(doc, id))? {
        let dom = dom::<R>(s)?;
        dom.unstarted_scripts.borrow_mut().insert(id);
        dom.forced_async.borrow_mut().insert(id);
    }
    Ok(())
}

/// What a script element that starts does.
enum Start {
    /// Inline: run its text now.
    Inline { source: String, url: String },
    /// Fetch the script at this URL, then run it; `None` for a `src` that is no URL, which
    /// fails to load.
    Fetch(Option<String>),
    /// Not started: no text and no `src`, not classic JavaScript, or `nomodule`. It may start
    /// later.
    Wait,
}

fn start(doc: &dyn DomTree, id: NodeId) -> Start {
    let attribute = |name: &str| {
        doc.get_attribute(id, &DomString::from(name))
            .map(|value| value.to_string_lossy().into_owned())
    };
    let src = attribute("src");
    let source = DomString::concat(doc.children(id).iter().filter_map(|&child| doc.text(child)));
    if src.is_none() && source.is_empty() {
        return Start::Wait;
    }
    if !gosub_html5::parser::is_classic_script_type(attribute("type").as_deref(), attribute("language").as_deref()) {
        return Start::Wait;
    }
    // the fallback for a browser without modules (HTML 4.12.1.1)
    if attribute("nomodule").is_some() {
        return Start::Wait;
    }
    if let Some(src) = src {
        return Start::Fetch((!src.is_empty()).then(|| doc.resolve_url(&src)).flatten());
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
        match start {
            Start::Inline { source, url } => {
                let origin = ScriptOrigin {
                    url,
                    ..Default::default()
                };
                run::<R>(s, id, &source, &origin)?;
            }
            Start::Fetch(url) => {
                // without a loader nothing fetches it, and it never loads
                let loader = data.script_loader.borrow().clone();
                if let Some(loader) = loader {
                    loader(id, url);
                }
            }
            Start::Wait => {}
        }
    }
    Ok(())
}
