//! Form submission and reset: the form data set (with what the user typed/toggled/picked), its
//! `application/x-www-form-urlencoded` encoding, and the request a submit turns into.

use crate::engine::edit;
use crate::html::{EngineDocument, RenderConfiguration};
use cow_utils::CowUtils;
use gosub_interface::document::Document as _;
use gosub_interface::interaction::InteractionSnapshot;
use gosub_shared::node::NodeId;
use url::Url;

pub mod validity;

/// What a form submit navigates to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submission {
    pub url: Url,
    pub post: bool,
    /// urlencoded body for POST; GET carries the data in `url`'s query.
    pub body: Option<String>,
    /// The referrer policy the form asks for: `no-referrer` for `rel="noreferrer"`, else
    /// `None`, the document's.
    pub referrer_policy: Option<gosub_sonar::ReferrerPolicy>,
}

/// The `<form>` a control belongs to: its `form` attribute's target, else the nearest ancestor.
/// A connected control with a `form` attribute that names no form has no owner (HTML 4.10.17.3,
/// "reset the form owner").
pub fn form_owner<C: RenderConfiguration>(doc: &EngineDocument<C>, id: NodeId) -> Option<NodeId> {
    if let Some(f) = doc.attribute(id, "form") {
        if is_connected(doc, id) {
            let target = doc.node_by_named_id_in(doc.tree_root(id), f)?;
            return (doc.tag_name(target) == Some("form")).then_some(target);
        }
    }
    let mut cur = doc.parent(id)?;
    loop {
        if doc.tag_name(cur) == Some("form") {
            return Some(cur);
        }
        cur = doc.parent(cur)?;
    }
}

/// Whether `id`'s shadow-including root is the document: up through each shadow root's host.
fn is_connected<C: RenderConfiguration>(doc: &EngineDocument<C>, id: NodeId) -> bool {
    let mut root = doc.tree_root(id);
    while let Some(host) = doc.shadow_host(root) {
        root = doc.tree_root(host);
    }
    root == doc.root()
}

fn input_type<C: RenderConfiguration>(doc: &EngineDocument<C>, id: NodeId) -> String {
    doc.attribute(id, "type")
        .map(|t| t.cow_to_ascii_lowercase().into_owned())
        .unwrap_or_else(|| "text".to_string())
}

/// `Some(is_reset)` when `id` is an enabled submit or reset button.
pub fn button_kind<C: RenderConfiguration>(doc: &EngineDocument<C>, id: NodeId) -> Option<bool> {
    if doc.attribute(id, "disabled").is_some() {
        return None;
    }
    button_type(doc, id)
}

/// `Some(is_reset)` when `id` is a submit or reset button, enabled or not.
fn button_type<C: RenderConfiguration>(doc: &EngineDocument<C>, id: NodeId) -> Option<bool> {
    let ty = match doc.tag_name(id) {
        Some("button") => doc
            .attribute(id, "type")
            .map(|t| t.cow_to_ascii_lowercase().into_owned())
            .unwrap_or_else(|| "submit".to_string()),
        Some("input") => input_type(doc, id),
        _ => return None,
    };
    match ty.as_str() {
        "submit" | "image" => Some(false),
        "reset" => Some(true),
        _ => None,
    }
}

/// The form data set: `(name, value)` of every successful control in `form`, in tree order.
/// `submitter` is the button that triggered the submit (other buttons don't contribute).
pub fn data_set<C: RenderConfiguration>(
    doc: &EngineDocument<C>,
    ix: &InteractionSnapshot,
    form: NodeId,
    submitter: Option<NodeId>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut stack: Vec<NodeId> = doc.children(form).iter().rev().copied().collect();
    while let Some(id) = stack.pop() {
        stack.extend(doc.children(id).iter().rev());
        let (Some(tag), Some(name)) = (doc.tag_name(id), doc.attribute(id, "name")) else {
            continue;
        };
        if name.is_empty() || doc.attribute(id, "disabled").is_some() {
            continue;
        }
        let value = match tag {
            "input" => match input_type(doc, id).as_str() {
                "checkbox" | "radio" => {
                    if !ix.is_checked::<C>(doc, id) {
                        continue;
                    }
                    doc.attribute(id, "value").unwrap_or("on").to_string()
                }
                "submit" | "reset" | "button" | "image" => {
                    if Some(id) != submitter {
                        continue;
                    }
                    doc.attribute(id, "value").unwrap_or_default().to_string()
                }
                "file" => continue,
                _ => live_value(doc, ix, id),
            },
            "textarea" => live_value(doc, ix, id),
            "select" => {
                let Some(opt) = ix.selected_option::<C>(doc, id) else {
                    continue;
                };
                option_value(doc, opt)
            }
            "button" => {
                if Some(id) != submitter {
                    continue;
                }
                doc.attribute(id, "value").unwrap_or_default().to_string()
            }
            _ => continue,
        };
        out.push((name.to_string(), value));
    }
    out
}

fn live_value<C: RenderConfiguration>(doc: &EngineDocument<C>, ix: &InteractionSnapshot, id: NodeId) -> String {
    ix.control_edit_state(id)
        .map(|s| s.value.clone())
        .unwrap_or_else(|| edit::initial_value(doc, id))
}

/// An option's submission value: its `value` attribute, else its text.
fn option_value<C: RenderConfiguration>(doc: &EngineDocument<C>, opt: NodeId) -> String {
    if let Some(v) = doc.attribute(opt, "value") {
        return v.to_string();
    }
    doc.children(opt)
        .iter()
        .filter_map(|&c| doc.text_value(c))
        .collect::<String>()
        .trim()
        .to_string()
}

/// The request for submitting `form` via `submitter`, resolved against `base`. Only
/// urlencoded GET/POST; other methods/enctypes fall back to that.
pub fn submission<C: RenderConfiguration>(
    doc: &EngineDocument<C>,
    ix: &InteractionSnapshot,
    form: NodeId,
    submitter: Option<NodeId>,
    base: &Url,
) -> Option<Submission> {
    // formaction/formmethod on the submitter override the form's.
    let attr = |name: &str, form_name: &str| {
        submitter
            .and_then(|s| doc.attribute(s, name))
            .or_else(|| doc.attribute(form, form_name))
    };
    let action = attr("formaction", "action").unwrap_or("");
    let mut url = if action.trim().is_empty() {
        base.clone()
    } else {
        base.join(action.trim()).ok()?
    };
    let post = attr("formmethod", "method").is_some_and(|m| m.eq_ignore_ascii_case("post"));

    let data = data_set(doc, ix, form, submitter);
    let mut encoded = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in &data {
        encoded.append_pair(k, v);
    }
    let encoded = encoded.finish();
    let referrer_policy = crate::html::link_referrer_policy(doc, form);

    if post {
        return Some(Submission {
            url,
            post: true,
            body: Some(encoded),
            referrer_policy,
        });
    }
    // A protocol of the engine's own may carry the data its own way: gemini's query is the
    // input itself (`net::protocols::Protocol::form_query`), sent even when empty, as `?`.
    let query = match crate::net::protocols::lookup(url.scheme()).and_then(|p| p.form_query(&data)) {
        Some(query) => Some(query),
        None => (!encoded.is_empty()).then_some(encoded),
    };
    url.set_query(query.as_deref());
    url.set_fragment(None);
    Some(Submission {
        url,
        post: false,
        body: None,
        referrer_policy,
    })
}

/// The controls of `form` whose live state a reset should forget.
pub fn controls<C: RenderConfiguration>(doc: &EngineDocument<C>, form: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut stack: Vec<NodeId> = doc.children(form).iter().rev().copied().collect();
    while let Some(id) = stack.pop() {
        stack.extend(doc.children(id).iter().rev());
        if matches!(doc.tag_name(id), Some("input" | "textarea" | "select")) {
            out.push(id);
        }
    }
    out
}

/// The button an Enter key in a text field submits through: the form's first submit button in
/// tree order, of the controls whose form owner it is (a button elsewhere with `form=` too).
/// When that one is disabled, by its own attribute or a fieldset, Enter does nothing (HTML
/// 4.10.21.2). Without one, implicit submission still happens when the form has a single text
/// field.
pub fn default_submitter<C: RenderConfiguration>(doc: &EngineDocument<C>, form: NodeId) -> Option<Option<NodeId>> {
    let mut text_fields = 0;
    let mut stack = vec![doc.tree_root(form)];
    while let Some(id) = stack.pop() {
        if doc.tag_name(id) == Some("template") {
            continue;
        }
        stack.extend(doc.children(id).iter().rev());
        if form_owner(doc, id) != Some(form) {
            continue;
        }
        if button_type(doc, id) == Some(false) {
            return (!validity::disabled(doc, id)).then_some(Some(id));
        }
        if edit::text_entry_kind(doc, id) == Some(false) {
            text_fields += 1;
        }
    }
    (text_fields == 1).then_some(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A form's `rel="noreferrer"` rides on its submission.
    #[test]
    fn a_noreferrer_form_submits_without_a_referrer() {
        let doc = gosub_html5::html_compile::<crate::html::DefaultRenderConfig>(
            r#"<form id="x" action="/s" rel="noreferrer"><input name="q" value="1"></form>"#,
        );
        let form = doc.node_by_named_id("x").unwrap();
        let base = url::Url::parse("https://site.test/page").unwrap();
        let submission = submission(&doc, &InteractionSnapshot::default(), form, None, &base).expect("a submission");
        assert_eq!(
            submission.referrer_policy,
            Some(gosub_sonar::ReferrerPolicy::NoReferrer)
        );
    }

    /// `form=` resolves in the control's own tree: inside a shadow tree, a form there with that
    /// id, never the document's.
    #[test]
    fn form_attribute_resolves_in_the_shadow_tree() {
        let doc = gosub_html5::html_compile::<crate::html::DefaultRenderConfig>(
            r#"<form id="f"></form><form id="g"></form><div id="host"><template shadowrootmode="open"><form id="f"></form><input id="i" form="f"><input id="j" form="g"></template></div>"#,
        );
        let shadow = doc.shadow_root(doc.node_by_named_id("host").unwrap()).unwrap();
        let inner_form = doc.node_by_named_id_in(shadow, "f").unwrap();
        assert_ne!(Some(inner_form), doc.node_by_named_id("f"));
        let input = doc.node_by_named_id_in(shadow, "i").unwrap();
        assert_eq!(form_owner(&doc, input), Some(inner_form));
        let unmatched = doc.node_by_named_id_in(shadow, "j").unwrap();
        assert_eq!(form_owner(&doc, unmatched), None);
    }

    /// A connected control whose `form` names no form has no owner, even inside a form.
    #[test]
    fn a_form_attribute_that_misses_does_not_fall_back_to_the_ancestor() {
        let doc = gosub_html5::html_compile::<crate::html::DefaultRenderConfig>(
            r#"<form id="a"><input id="miss" form="nope"><input id="div" form="d"><input id="plain"></form><div id="d"></div>"#,
        );
        let form = doc.node_by_named_id("a").unwrap();
        assert_eq!(form_owner(&doc, doc.node_by_named_id("miss").unwrap()), None);
        assert_eq!(form_owner(&doc, doc.node_by_named_id("div").unwrap()), None);
        assert_eq!(form_owner(&doc, doc.node_by_named_id("plain").unwrap()), Some(form));
    }

    /// Gemini input that is empty is still input: the query is there, empty, so the server
    /// does not take the request for one that sent none and ask again.
    #[cfg(feature = "gemini")]
    #[test]
    fn empty_gemini_input_is_an_empty_query() {
        let doc = gosub_html5::html_compile::<crate::html::DefaultRenderConfig>(
            r#"<form id="x" method="get" action="gemini://h.test/search"><input name="input"></form>"#,
        );
        let form = doc.node_by_named_id("x").unwrap();
        let base = url::Url::parse("gemini://h.test/search").unwrap();
        let submission = submission(&doc, &InteractionSnapshot::default(), form, None, &base).expect("a submission");
        assert_eq!(submission.url.as_str(), "gemini://h.test/search?");
    }
}
