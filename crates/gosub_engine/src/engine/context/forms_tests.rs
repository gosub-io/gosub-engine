//! Form interaction tests: drive the document half's input layer (hit-test, focus, activate,
//! keys, drags) and assert the state it leaves on the document. The tab worker sends the same
//! input as events; "events in, effects out" below covers that path. Runs the real
//! pipeline in-process, with the document half on a thread of its own as the tab worker has it;
//! the helpers wait for its answers. Coordinates come from the layout tree, never from pixels.

use super::*;
use crate::engine::form::FormBody;
use crate::engine::settings_store;
use crate::html::DefaultRenderConfig;
use gosub_css3::system::Css3System;
use gosub_interface::render::backend::TileAnchor;
use gosub_render_pipeline::common::media::MediaStore;
use gosub_render_pipeline::common::texture::TextureId;
use gosub_render_pipeline::common::texture_store::TextureStore;
use gosub_render_pipeline::layouter::ElementContext;
use gosub_render_pipeline::painter::text_field;
use gosub_render_pipeline::render::backend::PixelFormat;
use gosub_render_pipeline::tiler::Tile;

/// The input layer of a page driven straight, as `input::dispatch_event` drives it, and what it
/// leaves for the tab read back: the forms tests reach a control without a pointer event's hit
/// test, and see a report or a submission the event path would hand on as an effect.
pub(super) trait DriveInput {
    fn focus_at(&mut self, vp_x: f64, vp_y: f64) -> bool;
    fn activate_at(&mut self, vp_x: f64, vp_y: f64) -> bool;
    fn set_picker_value(&mut self, value: &str) -> bool;
    fn drag_move(&mut self, vp_x: f64, vp_y: f64) -> bool;
    fn edit_key(&mut self, key: &str, ctrl_or_meta: bool, alt: bool, shift: bool) -> bool;
    fn insert_text(&mut self, text: &str) -> bool;
    fn focus_step(&mut self, backwards: bool) -> bool;
    fn end_picker(&mut self);
    fn take_picker_request(&mut self) -> Option<crate::engine::input::PickerRequest>;
    fn take_submission(&mut self) -> Option<crate::engine::input::Submission>;
    fn take_invalid_report(&mut self) -> Option<crate::engine::input::InvalidReport>;
    fn take_clipboard_write(&mut self) -> Option<String>;
    fn take_paste_request(&mut self) -> bool;
    fn focused_link(&self) -> Option<(String, Option<gosub_sonar::ReferrerPolicy>)>;
}

impl<C: RenderConfiguration> DriveInput for DocumentState<C> {
    fn focus_at(&mut self, vp_x: f64, vp_y: f64) -> bool {
        input::with_input(self, |input, host| input.focus_at(host, vp_x, vp_y))
    }
    fn activate_at(&mut self, vp_x: f64, vp_y: f64) -> bool {
        input::with_input(self, |input, host| input.activate_at(host, vp_x, vp_y))
    }
    fn set_picker_value(&mut self, value: &str) -> bool {
        input::with_input(self, |input, host| input.set_picker_value(host, value))
    }
    fn drag_move(&mut self, vp_x: f64, vp_y: f64) -> bool {
        input::with_input(self, |input, host| input.drag_move(host, vp_x, vp_y))
    }
    fn edit_key(&mut self, key: &str, ctrl_or_meta: bool, alt: bool, shift: bool) -> bool {
        input::with_input(self, |input, host| input.edit_key(host, key, ctrl_or_meta, alt, shift))
    }
    fn insert_text(&mut self, text: &str) -> bool {
        input::with_input(self, |input, host| input.insert_text(host, text))
    }
    fn focus_step(&mut self, backwards: bool) -> bool {
        input::with_input(self, |input, host| input.focus_step(host, backwards))
    }
    fn end_picker(&mut self) {
        input::EventHost::page_input(self).end_picker();
    }
    fn take_picker_request(&mut self) -> Option<crate::engine::input::PickerRequest> {
        input::EventHost::page_input(self).take_picker_request()
    }
    fn take_submission(&mut self) -> Option<crate::engine::input::Submission> {
        input::EventHost::page_input(self).take_submission()
    }
    fn take_invalid_report(&mut self) -> Option<crate::engine::input::InvalidReport> {
        input::EventHost::page_input(self).take_invalid_report()
    }
    fn take_clipboard_write(&mut self) -> Option<String> {
        input::EventHost::page_input(self).take_clipboard_write()
    }
    fn take_paste_request(&mut self) -> bool {
        input::EventHost::page_input(self).take_paste_request()
    }
    fn focused_link(&self) -> Option<(String, Option<gosub_sonar::ReferrerPolicy>)> {
        PageInput::focused_link(self)
    }
}

struct StubRasterizer;

impl Rasterable for StubRasterizer {
    fn rasterize(&self, tile: &Tile, _scale: f64, store: &mut TextureStore, _media: &MediaStore) -> Option<TextureId> {
        let (w, h) = (tile.rect.width as usize, tile.rect.height as usize);
        Some(store.add(w, h, vec![0u8; w * h * 4], PixelFormat::PreMulArgb32))
    }
}

type Ctx = BrowsingContext<DefaultRenderConfig>;

/// A laid-out context for `body_html` at http://test.local/page.html.
fn page(body_html: &str) -> Ctx {
    page_at("http://test.local/page.html", body_html)
}

/// A laid-out context for `body_html` at `url`.
fn page_at(url: &str, body_html: &str) -> Ctx {
    let mut ctx = unrendered_page_at(url, body_html);
    render(&mut ctx);
    ctx
}

/// A context for `body_html` at `url` with its document set, not yet rendered.
fn unrendered_page_at(url: &str, body_html: &str) -> Ctx {
    let mut ctx: Ctx = BrowsingContext::new(settings_store::default_config());
    ctx.set_rasterizer(Box::new(StubRasterizer), RasterStrategy::ParallelCached);
    ctx.set_viewport(Viewport {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    });
    let html = format!("<!DOCTYPE html><html><body style=\"margin:0;padding:20px\">{body_html}</body></html>");
    let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(&html);
    doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
    doc.url = Some(url::Url::parse(url).unwrap_or_else(|_| unreachable!()));
    ctx.set_document(Arc::new(doc), None);
    on_its_thread(&mut ctx);
    ctx
}

/// Move the document half onto a thread of its own, as the tab worker does at commit.
fn on_its_thread(ctx: &mut Ctx) {
    ctx.move_page_to_thread(super::tests::script_thread())
        .unwrap_or_else(|_| unreachable!("a new thread takes the document half"));
}

/// Like [`page`], without the doctype, so the document is in quirks mode.
fn quirks_page(body_html: &str) -> Ctx {
    let mut ctx: Ctx = BrowsingContext::new(settings_store::default_config());
    ctx.set_rasterizer(Box::new(StubRasterizer), RasterStrategy::ParallelCached);
    ctx.set_viewport(Viewport {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    });
    let html = format!("<html><body style=\"margin:0;padding:20px\">{body_html}</body></html>");
    let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(&html);
    doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
    doc.url = Some(url::Url::parse("http://test.local/page.html").unwrap_or_else(|_| unreachable!()));
    ctx.set_document(Arc::new(doc), None);
    on_its_thread(&mut ctx);
    render(&mut ctx);
    ctx
}

/// Render, and wait for the frame.
fn render(ctx: &mut Ctx) {
    ctx.rebuild_pipeline_cache_if_needed();
    ctx.wait_page();
}

fn doc(ctx: &Ctx) -> Arc<EngineDocument<DefaultRenderConfig>> {
    ctx.peek(|page| page.document.clone())
        .unwrap_or_else(|| unreachable!("page() set a document"))
}

/// The interaction state as the next pass reads it.
fn ix(ctx: &Ctx) -> InteractionSnapshot {
    ctx.peek(DocumentState::interaction_snapshot)
}

/// The layer list the document half last laid out.
fn layer_list(ctx: &Ctx) -> Arc<LayerList> {
    ctx.peek(|page| page.active_layer_list().cloned())
        .unwrap_or_else(|| unreachable!("rendered"))
}

fn is_checked(ctx: &Ctx, node: NodeId) -> bool {
    ix(ctx).is_checked::<DefaultRenderConfig>(&doc(ctx), node)
}

fn by_id(ctx: &Ctx, id: &str) -> NodeId {
    doc(ctx)
        .node_by_named_id(id)
        .unwrap_or_else(|| panic!("no element with id {id}"))
}

/// Centre of the element's border box (viewport px; the test pages don't scroll).
fn center(ctx: &Ctx, node: NodeId) -> (f64, f64) {
    let ll = layer_list(ctx);
    let el = ll
        .layout_tree
        .arena
        .values()
        .filter(|el| el.dom_node_id == node && !matches!(el.context, ElementContext::SelectPopup(_)))
        .min_by_key(|el| el.id.as_u64())
        .unwrap_or_else(|| panic!("{node:?} has no layout box"));
    let b = el.box_model.border_box;
    (b.x + b.width / 2.0, b.y + b.height / 2.0)
}

fn border_box(ctx: &Ctx, node: NodeId) -> gosub_render_pipeline::common::geo::Rect {
    let ll = layer_list(ctx);
    ll.layout_tree
        .arena
        .values()
        .filter(|el| el.dom_node_id == node && !matches!(el.context, ElementContext::SelectPopup(_)))
        .min_by_key(|el| el.id.as_u64())
        .map(|el| el.box_model.border_box)
        .unwrap_or_else(|| panic!("{node:?} has no layout box"))
}

/// A left click at viewport `(x, y)`, through the input layer's steps one by one.
fn click_at(ctx: &mut Ctx, x: f64, y: f64) {
    ctx.update_hover(x, y);
    ctx.run_on_page(move |page| page.focus_at(x, y));
    ctx.run_on_page(move |page| page.activate_at(x, y));
    ctx.end_drag();
    render(ctx);
}

fn click(ctx: &mut Ctx, id: &str) {
    let (x, y) = center(ctx, by_id(ctx, id));
    click_at(ctx, x, y);
}

fn key(ctx: &mut Ctx, k: &str) {
    chord(ctx, k, false, false);
}

/// A key with Ctrl (`ctrl`) and/or Shift held.
fn chord(ctx: &mut Ctx, k: &str, ctrl: bool, shift: bool) {
    if k == "Tab" {
        ctx.run_on_page(move |page| page.focus_step(shift));
    } else if k == "ShiftTab" {
        ctx.run_on_page(|page| page.focus_step(true));
    } else {
        let k = k.to_owned();
        ctx.run_on_page(move |page| page.edit_key(&k, ctrl, false, shift));
    }
    render(ctx);
}

fn selection(ctx: &Ctx, id: &str) -> Option<(usize, usize)> {
    ix(ctx).control_edit_state(by_id(ctx, id)).and_then(|s| s.selection())
}

fn caret(ctx: &Ctx, id: &str) -> Option<usize> {
    ix(ctx).control_edit_state(by_id(ctx, id)).map(|s| s.caret)
}

fn type_text(ctx: &mut Ctx, text: &str) {
    for ch in text.chars() {
        key(ctx, &ch.to_string());
    }
}

fn value(ctx: &Ctx, id: &str) -> String {
    let d = doc(ctx);
    let node = by_id(ctx, id);
    ix(ctx)
        .control_edit_state(node)
        .map(|s| s.value.clone())
        .unwrap_or_else(|| crate::engine::edit::initial_value(&d, node))
}

fn focused_id(ctx: &Ctx) -> Option<String> {
    let d = doc(ctx);
    ctx.focused_node()
        .and_then(|n| d.attribute(n, "id").map(str::to_string))
}

// ── layout ────────────────────────────────────────────────────────────────────

/// A translated element - the knob of a CSS toggle switch, say - stays where its translation
/// puts it through the geometry-only relayout a hover triggers on the scene path. When translate
/// was a layout post-pass that relayout skipped it, and the knob snapped back on the first
/// pointer move after a load.
#[test]
fn translate_survives_a_geometry_only_relayout() {
    // The toggle-switch idiom: a `::before` knob translated along the pill. The hover rule is
    // what makes a pointer move damage at all; without one nothing is rebuilt.
    let mut ctx = page(
        r#"<style>
             a:hover { color: red }
             .pill { position: relative; display: inline-block; width: 46px; height: 26px; background: #ccc }
             .pill::before { content: ""; position: absolute; left: 3px; top: 3px; width: 20px; height: 20px;
                             background: #fff; transform: translateX(20px) }
           </style>
           <a id="link" href="/x">hover me</a>
           <span id="pill" class="pill"></span>"#,
    );
    // The GPU shells rebuild the scene for any damage, hover included.
    ctx.run_on_page(move |page| page.pipeline_cache = None);
    ctx.invalidate_render();
    ctx.rebuild_scene_cache_if_needed();
    let pill = by_id(&ctx, "pill");
    let knob_x = |ctx: &Ctx| {
        let ll = layer_list(ctx);
        ll.layout_tree
            .arena
            .values()
            .find(|el| pseudo_owner(el.dom_node_id) == Some(pill) && el.box_model.border_box.width == 20.0)
            .map(|el| ll.to_page(el.id, el.box_model.border_box).x)
            .unwrap_or_else(|| panic!("no knob box"))
    };
    let before = knob_x(&ctx);
    assert_eq!(
        before,
        border_box(&ctx, pill).x + 3.0 + 20.0,
        "translated on the first layout"
    );
    let (lx, ly) = center(&ctx, by_id(&ctx, "link"));
    ctx.update_hover(lx, ly);
    assert!(
        !ctx.peek(move |page| page.damage.is_none()),
        "hovering the link is damage"
    );
    ctx.rebuild_scene_cache_if_needed();
    assert_eq!(knob_x(&ctx), before, "the knob must not move on a hover relayout");
    ctx.update_hover(0.0, 0.0);
    ctx.rebuild_scene_cache_if_needed();
    assert_eq!(knob_x(&ctx), before, "nor on the next one");
}

// ── focus ─────────────────────────────────────────────────────────────────────

#[test]
fn tab_walks_focusables_in_order_and_wraps() {
    let mut ctx = page(
        r#"<input id="a" type="text">
           <button id="b">B</button>
           <a id="c" href="/x">link</a>
           <button id="d" tabindex="-1">skipped</button>
           <input id="e" type="checkbox">
           <input id="dis" type="text" disabled>"#,
    );
    let mut seen = Vec::new();
    for _ in 0..5 {
        key(&mut ctx, "Tab");
        seen.push(focused_id(&ctx).unwrap_or_default());
    }
    assert_eq!(
        seen,
        ["a", "b", "c", "e", "a"],
        "DOM order, tabindex=-1 and disabled skipped, wraps"
    );
    key(&mut ctx, "ShiftTab");
    assert_eq!(focused_id(&ctx).as_deref(), Some("e"), "Shift+Tab wraps backwards");
}

#[test]
fn positive_tabindex_comes_first() {
    let mut ctx = page(r#"<button id="x">x</button><button id="y" tabindex="1">y</button>"#);
    key(&mut ctx, "Tab");
    assert_eq!(focused_id(&ctx).as_deref(), Some("y"));
    key(&mut ctx, "Tab");
    assert_eq!(focused_id(&ctx).as_deref(), Some("x"));
}

#[test]
fn contenteditable_false_is_not_focusable() {
    let mut ctx = page(
        r#"<div id="on" contenteditable>on</div>
           <div id="empty" contenteditable="">empty</div>
           <div id="off" contenteditable="false">off</div>
           <div id="plain">plain</div>"#,
    );
    let mut seen = Vec::new();
    for _ in 0..3 {
        key(&mut ctx, "Tab");
        seen.push(focused_id(&ctx).unwrap_or_default());
    }
    assert_eq!(
        seen,
        ["on", "empty", "on"],
        "contenteditable=false opts out, like the empty and `true` values opt in"
    );
}

#[test]
fn click_focuses_and_clicking_elsewhere_blurs() {
    let mut ctx = page(r#"<input id="t" type="text"><p id="p" style="margin-top:60px">plain text</p>"#);
    click(&mut ctx, "t");
    assert_eq!(focused_id(&ctx).as_deref(), Some("t"));
    assert!(
        ix(&ctx).is_focus_visible(by_id(&ctx, "t")),
        "text fields show the ring on click"
    );
    click(&mut ctx, "p");
    assert_eq!(ctx.focused_node(), None);
}

#[test]
fn escape_keeps_the_focus() {
    let mut ctx = page(r#"<input id="t" type="text">"#);
    click(&mut ctx, "t");
    // as the tab worker sends it: through the key handling, not only the field's
    ctx.input(crate::fork_server::protocol::InputEvent::KeyDown {
        key: "Escape".to_owned(),
        modifiers: 0,
    });
    ctx.wait_page();
    assert_eq!(focused_id(&ctx).as_deref(), Some("t"));
}

/// Keys and clicks on a page without scripts lend the document to nobody: once a render
/// shares it, a loan is a copy of the whole document.
#[test]
fn input_without_scripts_lends_nothing() {
    use crate::engine::events::MouseButton;
    use crate::fork_server::protocol::InputEvent;
    let mut ctx = page(r#"<input id="t" type="text"> <input id="c" type="checkbox">"#);
    // counted on the thread the document half is on
    let lends = |ctx: &Ctx| ctx.peek(|_| super::document::LENDS.with(|lends| lends.get()));
    let before = lends(&ctx);
    let (x, y) = center(&ctx, by_id(&ctx, "t"));
    ctx.input(InputEvent::PointerDown {
        x,
        y,
        button: MouseButton::Left,
    });
    ctx.input(InputEvent::PointerUp {
        x,
        y,
        button: MouseButton::Left,
    });
    ctx.input(InputEvent::KeyDown {
        key: "a".to_owned(),
        modifiers: 0,
    });
    ctx.input(InputEvent::KeyUp {
        key: "a".to_owned(),
        modifiers: 0,
    });
    render(&mut ctx);
    let (x, y) = center(&ctx, by_id(&ctx, "c"));
    ctx.input(InputEvent::PointerDown {
        x,
        y,
        button: MouseButton::Left,
    });
    ctx.input(InputEvent::PointerUp {
        x,
        y,
        button: MouseButton::Left,
    });
    assert_eq!(value(&ctx, "t"), "a");
    assert!(is_checked(&ctx, by_id(&ctx, "c")));
    assert_eq!(lends(&ctx), before, "a page without scripts was lent to them");
}

#[test]
fn label_click_reaches_its_control() {
    let mut ctx = page(
        r#"<label id="l1"><input id="c1" type="checkbox"> by wrapping</label>
           <label id="l2" for="c2">by for</label> <input id="c2" type="checkbox">"#,
    );
    click(&mut ctx, "l1");
    assert!(is_checked(&ctx, by_id(&ctx, "c1")));
    assert_eq!(focused_id(&ctx).as_deref(), Some("c1"));
    click(&mut ctx, "l2");
    assert!(is_checked(&ctx, by_id(&ctx, "c2")));
}

// ── text entry ────────────────────────────────────────────────────────────────

#[test]
fn typing_edits_value_and_caret() {
    let mut ctx = page(r#"<input id="t" type="text" value="hi">"#);
    click(&mut ctx, "t");
    type_text(&mut ctx, "ab");
    assert_eq!(value(&ctx, "t"), "hiab");
    key(&mut ctx, "Backspace");
    key(&mut ctx, "ArrowLeft");
    type_text(&mut ctx, "X");
    assert_eq!(value(&ctx, "t"), "hiXa");
    key(&mut ctx, "Home");
    key(&mut ctx, "Delete");
    assert_eq!(value(&ctx, "t"), "iXa");
    key(&mut ctx, "End");
    type_text(&mut ctx, "!");
    assert_eq!(value(&ctx, "t"), "iXa!");
}

#[test]
fn number_field_refuses_letters() {
    let mut ctx = page(r#"<input id="n" type="number" value="4">"#);
    click(&mut ctx, "n");
    type_text(&mut ctx, "2a.5x-e");
    assert_eq!(value(&ctx, "n"), "42.5-e");
}

#[test]
fn textarea_takes_newlines_and_enter_in_input_submits() {
    let mut ctx = page(
        r#"<form action="/go"><textarea id="ta">one</textarea><input id="q" name="q" value="x"><button>ok</button></form>"#,
    );
    click(&mut ctx, "ta");
    key(&mut ctx, "Enter");
    type_text(&mut ctx, "two");
    assert_eq!(value(&ctx, "ta"), "one\ntwo");
    assert!(
        ctx.run_on_page(move |page| page.take_submission()).is_none(),
        "Enter in a textarea never submits"
    );
    click(&mut ctx, "q");
    key(&mut ctx, "Enter");
    let sub = ctx
        .run_on_page(move |page| page.take_submission())
        .unwrap_or_else(|| panic!("Enter in a text field submits"));
    assert_eq!(sub.url.as_str(), "http://test.local/go?q=x");
}

// ── checkboxes & radios ───────────────────────────────────────────────────────

#[test]
fn checkbox_toggles_and_radio_groups_are_exclusive() {
    let mut ctx = page(
        r#"<input id="c" type="checkbox" checked>
           <input id="r1" type="radio" name="g" checked><input id="r2" type="radio" name="g"><input id="r3" type="radio" name="g" disabled>"#,
    );
    click(&mut ctx, "c");
    assert!(!is_checked(&ctx, by_id(&ctx, "c")));
    key(&mut ctx, " ");
    assert!(is_checked(&ctx, by_id(&ctx, "c")), "Space toggles the focused checkbox");

    click(&mut ctx, "r2");
    assert!(is_checked(&ctx, by_id(&ctx, "r2")));
    assert!(!is_checked(&ctx, by_id(&ctx, "r1")));
    click(&mut ctx, "r2");
    assert!(
        is_checked(&ctx, by_id(&ctx, "r2")),
        "clicking a checked radio keeps it checked"
    );
    click(&mut ctx, "r3");
    assert!(!is_checked(&ctx, by_id(&ctx, "r3")), "disabled radio ignores clicks");
}

// ── select ────────────────────────────────────────────────────────────────────

const SELECT: &str = r#"<select id="s">
    <option id="o1">Apple</option>
    <optgroup label="Berries"><option id="o2" disabled>Blueberry</option><option id="o3" selected>Cherry</option></optgroup>
    <option id="o4">Date</option>
</select><p style="margin-top:400px">filler</p>"#;

fn selected(ctx: &Ctx, select: &str) -> Option<String> {
    let d = doc(ctx);
    ix(ctx)
        .selected_option::<DefaultRenderConfig>(&d, by_id(ctx, select))
        .and_then(|o| d.attribute(o, "id").map(str::to_string))
}

#[test]
fn select_opens_navigates_commits_and_escapes() {
    let mut ctx = page(SELECT);
    assert_eq!(selected(&ctx, "s").as_deref(), Some("o3"));

    click(&mut ctx, "s");
    let open = ix(&ctx)
        .open_select()
        .unwrap_or_else(|| panic!("click opens the dropdown"));
    // Popup rows: Apple(0) Berries(1) Blueberry(2) Cherry(3) Date(4); the choice is active.
    assert_eq!(open.active, Some(3));

    key(&mut ctx, "ArrowUp");
    assert_eq!(
        ix(&ctx).open_select().and_then(|o| o.active),
        Some(0),
        "skips the disabled option and the group label"
    );
    key(&mut ctx, "ArrowDown");
    key(&mut ctx, "ArrowDown");
    assert_eq!(ix(&ctx).open_select().and_then(|o| o.active), Some(4));
    assert_eq!(
        selected(&ctx, "s").as_deref(),
        Some("o3"),
        "arrows while open don't commit"
    );

    key(&mut ctx, "Escape");
    assert!(ix(&ctx).open_select().is_none());
    assert_eq!(selected(&ctx, "s").as_deref(), Some("o3"), "Escape changes nothing");

    key(&mut ctx, "Enter");
    assert!(ix(&ctx).open_select().is_some(), "Enter reopens");
    key(&mut ctx, "ArrowDown");
    key(&mut ctx, "Enter");
    assert!(ix(&ctx).open_select().is_none());
    assert_eq!(
        selected(&ctx, "s").as_deref(),
        Some("o4"),
        "Enter commits the active row"
    );
}

#[test]
fn select_closed_keys_change_selection_and_typeahead_matches() {
    let mut ctx = page(SELECT);
    click(&mut ctx, "s");
    key(&mut ctx, "Escape");
    key(&mut ctx, "Home");
    assert_eq!(selected(&ctx, "s").as_deref(), Some("o1"));
    key(&mut ctx, "End");
    assert_eq!(selected(&ctx, "s").as_deref(), Some("o4"));
    type_text(&mut ctx, "ch");
    assert_eq!(
        selected(&ctx, "s").as_deref(),
        Some("o3"),
        "type-ahead picks the first 'ch…'"
    );
}

#[test]
fn select_space_opens_and_commits() {
    let mut ctx = page(SELECT);
    click(&mut ctx, "s");
    key(&mut ctx, "Escape");
    assert!(ix(&ctx).open_select().is_none());

    key(&mut ctx, " ");
    assert!(ix(&ctx).open_select().is_some(), "Space opens a closed select");

    key(&mut ctx, "ArrowDown");
    key(&mut ctx, " ");
    assert!(ix(&ctx).open_select().is_none());
    assert_eq!(
        selected(&ctx, "s").as_deref(),
        Some("o4"),
        "Space commits the active row"
    );
}

#[test]
fn select_space_continues_an_active_typeahead_prefix() {
    let mut ctx = page(
        r#"<select id="s">
        <option id="o1">Cherry Pie</option>
        <option id="o2">Cherry Tart</option>
    </select>"#,
    );
    click(&mut ctx, "s");
    key(&mut ctx, "Escape");
    // "cherry t" must stay one prefix: the space extends it rather than committing.
    type_text(&mut ctx, "cherry t");
    assert_eq!(selected(&ctx, "s").as_deref(), Some("o2"));
    assert!(
        ix(&ctx).open_select().is_none(),
        "the space typed ahead, it did not open"
    );
}

#[test]
fn select_row_click_picks_and_outside_click_closes() {
    let mut ctx = page(SELECT);
    click(&mut ctx, "s");
    // Row 4 ("Date") sits below the popup's top padding at 4 × row_height.
    let (popup_box, row_h) = {
        let ll = layer_list(&ctx);
        let el = ll
            .layout_tree
            .get_node_by_id(ll.layout_tree.popup.unwrap_or_else(|| unreachable!("popup exists")))
            .unwrap_or_else(|| unreachable!());
        let ElementContext::SelectPopup(p) = &el.context else {
            unreachable!()
        };
        (el.box_model.content_box, p.row_height)
    };
    click_at(&mut ctx, popup_box.x + 20.0, popup_box.y + 4.0 * row_h + row_h / 2.0);
    assert!(ix(&ctx).open_select().is_none());
    assert_eq!(selected(&ctx, "s").as_deref(), Some("o4"));

    click(&mut ctx, "s");
    assert!(ix(&ctx).open_select().is_some());
    click_at(&mut ctx, 700.0, 500.0);
    assert!(ix(&ctx).open_select().is_none(), "click outside closes");
    assert_eq!(selected(&ctx, "s").as_deref(), Some("o4"), "…without changing");
}

/// Under a scaled parent the popup hangs below the select where it shows.
#[test]
fn a_scaled_selects_popup_hangs_below_it() {
    let mut ctx = page(&format!(
        r#"<div style="transform: scale(2); transform-origin: 0 0">{SELECT}</div>"#
    ));
    // The parent's top-left corner (20, 20) stays put; everything else is twice as far from it.
    let shown = |v: f64| 20.0 + 2.0 * (v - 20.0);
    let s = border_box(&ctx, by_id(&ctx, "s"));
    let (cx, cy) = center(&ctx, by_id(&ctx, "s"));
    click_at(&mut ctx, shown(cx), shown(cy));
    assert!(
        ix(&ctx).open_select().is_some(),
        "a click where the select shows opens it"
    );
    let popup = {
        let ll = layer_list(&ctx);
        ll.layout_tree
            .get_node_by_id(ll.layout_tree.popup.expect("popup exists"))
            .expect("popup laid out")
            .box_model
            .border_box
    };
    assert!((popup.x - shown(s.x)).abs() < 1.0, "{popup:?} under {s:?}");
    // The popup keeps a 2px gap below its select.
    assert!(
        (popup.y - (shown(s.y + s.height) + 2.0)).abs() < 1.0,
        "{popup:?} under {s:?}"
    );
}

/// Hovering a scaled link damages the area it shows in, not its layout box.
#[test]
fn hovering_a_scaled_link_damages_where_it_shows() {
    let mut ctx = page(
        r#"<style>a:hover { color: red }</style>
           <a id="l" href="/x" style="display: inline-block; width: 100px; height: 50px; transform: scale(2); transform-origin: 0 0">x</a>"#,
    );
    let b = border_box(&ctx, by_id(&ctx, "l"));
    let _ = ctx.update_hover(b.x + 150.0, b.y + 80.0);
    let damage = ctx.peek(|page| page.damage.clone());
    let shown = damage
        .rects()
        .iter()
        .any(|r| (r.width - 200.0).abs() < 1.0 && (r.height - 100.0).abs() < 1.0);
    assert!(shown, "{:?}", damage.rects());
}

/// The label a closed `select` shows.
fn select_label(ctx: &Ctx, select: &str) -> String {
    use gosub_render_pipeline::layouter::FormControl;
    let node = by_id(ctx, select);
    let ll = layer_list(ctx);
    ll.layout_tree
        .arena
        .values()
        .find_map(|el| match &el.context {
            ElementContext::FormControl(fc) if el.dom_node_id == node => match &fc.control {
                FormControl::Select { label, .. } => Some(label.clone()),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_else(|| panic!("{select} is not a select"))
}

/// Last `selected` wins; with none, the first option that is not disabled (also through a
/// disabled optgroup).
const DEFAULTS: &str = r#"<form action="/echo" method="post">
    <select id="last" name="last"><option id="l1" selected>One</option><option id="l2" selected>Two</option><option id="l3">Three</option></select>
    <select id="enabled" name="enabled"><option id="e1" disabled>One</option><optgroup disabled><option id="e2">Two</option></optgroup><option id="e3">Three</option><option id="e4">Four</option></select>
    <select id="none" name="none"><option id="n1" disabled>One</option></select>
    <button id="go">Go</button>
</form>"#;

#[test]
fn select_default_is_the_last_selected_else_the_first_enabled_option() {
    let mut ctx = page(DEFAULTS);
    assert_eq!(selected(&ctx, "last").as_deref(), Some("l2"));
    assert_eq!(selected(&ctx, "enabled").as_deref(), Some("e3"));
    assert_eq!(selected(&ctx, "none"), None, "every option is disabled");
    assert!(is_checked(&ctx, by_id(&ctx, "l2")));
    assert!(!is_checked(&ctx, by_id(&ctx, "l1")));
    assert!(is_checked(&ctx, by_id(&ctx, "e3")));

    assert_eq!(select_label(&ctx, "last"), "Two");
    assert_eq!(select_label(&ctx, "enabled"), "Three");

    click(&mut ctx, "go");
    let sub = ctx
        .run_on_page(move |page| page.take_submission())
        .unwrap_or_else(|| panic!("submit button submits"));
    assert_eq!(sub.body, Some(FormBody::UrlEncoded("last=Two&enabled=Three".into())));
}

#[test]
fn select_keys_and_popup_start_from_the_default_option() {
    let mut ctx = page(DEFAULTS);
    click(&mut ctx, "last");
    // Rows: One(0) Two(1) Three(2).
    assert_eq!(ix(&ctx).open_select().and_then(|o| o.active), Some(1));
    key(&mut ctx, "Escape");
    key(&mut ctx, "ArrowDown");
    assert_eq!(selected(&ctx, "last").as_deref(), Some("l3"));

    click(&mut ctx, "enabled");
    // Rows: One(0) group(1) Two(2) Three(3) Four(4).
    assert_eq!(ix(&ctx).open_select().and_then(|o| o.active), Some(3));
    key(&mut ctx, "Escape");
    key(&mut ctx, "ArrowDown");
    assert_eq!(selected(&ctx, "enabled").as_deref(), Some("e4"));
}

// ── range ─────────────────────────────────────────────────────────────────────

#[test]
fn range_keys_and_drag() {
    let mut ctx = page(r#"<input id="r" type="range" min="0" max="100" step="5" value="50">"#);
    click(&mut ctx, "r");
    key(&mut ctx, "ArrowRight");
    assert_eq!(value(&ctx, "r"), "55");
    key(&mut ctx, "End");
    assert_eq!(value(&ctx, "r"), "100");
    key(&mut ctx, "PageDown");
    assert_eq!(value(&ctx, "r"), "50");

    // Press on the left end and drag to the right end.
    let b = border_box(&ctx, by_id(&ctx, "r"));
    let y = b.y + b.height / 2.0;
    ctx.run_on_page(move |page| page.focus_at(b.x + 1.0, y));
    ctx.run_on_page(move |page| page.activate_at(b.x + 1.0, y));
    assert_eq!(value(&ctx, "r"), "0", "press jumps the thumb");
    ctx.run_on_page(move |page| page.drag_move(b.x + b.width - 1.0, y));
    ctx.end_drag();
    assert_eq!(value(&ctx, "r"), "100");
}

/// A fragment scrolls to where its target shows: scaled 3x about its centre, a 100px box at
/// y 120 starts at y 20.
#[test]
fn a_fragment_target_is_where_it_shows() {
    let mut ctx =
        page(r#"<div style="height: 100px"></div><div id="t" style="height: 100px; transform: scale(3)"></div>"#);
    let y = ctx.fragment_target_y("t").expect("target");
    assert!((y - 20.0).abs() < 1.0, "{y}");
}

/// Turned half round, the slider's left end shows on the right: a press there is the maximum.
#[test]
fn a_rotated_range_follows_the_pointer_where_it_shows() {
    let mut ctx = page(r#"<input id="r" type="range" min="0" max="100" value="50" style="transform: rotate(180deg)">"#);
    let b = border_box(&ctx, by_id(&ctx, "r"));
    let y = b.y + b.height / 2.0;
    ctx.run_on_page(move |page| page.focus_at(b.x + 1.0, y));
    ctx.run_on_page(move |page| page.activate_at(b.x + 1.0, y));
    assert_eq!(value(&ctx, "r"), "100", "press jumps the thumb");
    ctx.run_on_page(move |page| page.drag_move(b.x + b.width - 1.0, y));
    ctx.end_drag();
    assert_eq!(value(&ctx, "r"), "0");
}

#[test]
fn color_input_asks_the_embedder_and_takes_its_answers() {
    let mut ctx = page(
        r##"<input id="c" type="color" value="#0066CC"><label for="c" id="l">pick</label>
            <input id="d" type="color" disabled>"##,
    );
    assert!(ctx.run_on_page(move |page| page.take_picker_request()).is_none());

    // A click asks for the picker over the control, with its current colour.
    click(&mut ctx, "c");
    let req = ctx
        .run_on_page(move |page| page.take_picker_request())
        .expect("a click asks for the picker");
    assert_eq!(req.kind, crate::engine::events::PickerKind::Color);
    assert_eq!(req.value, "#0066cc", "the value is handed over sanitised");
    // over the control that asked
    let b = border_box(&ctx, by_id(&ctx, "c"));
    assert_eq!((req.anchor.x, req.anchor.y), (b.x, b.y));
    assert_eq!((req.anchor.width, req.anchor.height), (b.width, b.height));
    assert!(
        ctx.run_on_page(move |page| page.take_picker_request()).is_none(),
        "a request is handed over once"
    );

    // Answers arrive in any CSS notation and land as the simple colour the control holds.
    assert!(ctx.run_on_page(move |page| page.set_picker_value("rebeccapurple")));
    assert_eq!(value(&ctx, "c"), "#663399");
    assert!(ctx.run_on_page(move |page| page.set_picker_value("rgb(255, 0, 0)")));
    assert_eq!(value(&ctx, "c"), "#ff0000");
    assert!(
        !ctx.run_on_page(move |page| page.set_picker_value("#FF0000")),
        "the same colour again is not a change"
    );
    assert!(ctx.run_on_page(move |page| page.set_picker_value("not a colour")));
    assert_eq!(value(&ctx, "c"), "#000000", "unparsable sanitises to black");

    // Once the picker is closed, stray answers go nowhere.
    ctx.run_on_page(move |page| page.end_picker());
    assert!(!ctx.run_on_page(move |page| page.set_picker_value("#123456")));
    assert_eq!(value(&ctx, "c"), "#000000");

    // The keyboard opens it too, and a label click reaches the control.
    key(&mut ctx, "Enter");
    assert_eq!(
        ctx.run_on_page(move |page| page.take_picker_request())
            .map(|r| r.value)
            .as_deref(),
        Some("#000000")
    );
    key(&mut ctx, " ");
    assert!(ctx.run_on_page(move |page| page.take_picker_request()).is_some());
    click(&mut ctx, "l");
    assert_eq!(
        ctx.run_on_page(move |page| page.take_picker_request())
            .map(|r| (r.anchor.x, r.anchor.y)),
        Some((b.x, b.y))
    );

    // A disabled control asks for nothing.
    click(&mut ctx, "d");
    assert!(ctx.run_on_page(move |page| page.take_picker_request()).is_none());
}

#[test]
fn date_inputs_ask_for_a_picker_and_take_only_valid_answers() {
    use crate::engine::events::PickerKind;
    let mut ctx = page(
        r#"<input id="d" type="date" value="2026-09-15" min="2026-01-01" max="2026-12-31" step="7">
           <input id="t" type="time" value="10:35">
           <input id="dt" type="datetime-local">
           <input id="ro" type="date" readonly value="2026-01-01">"#,
    );
    click(&mut ctx, "d");
    let req = ctx
        .run_on_page(move |page| page.take_picker_request())
        .expect("a date input asks");
    assert_eq!(req.kind, PickerKind::Date);
    assert_eq!(req.value, "2026-09-15");
    assert_eq!(
        (req.min.as_deref(), req.max.as_deref(), req.step.as_deref()),
        (Some("2026-01-01"), Some("2026-12-31"), Some("7"))
    );
    assert!(ctx.run_on_page(move |page| page.set_picker_value("2026-10-01")));
    assert_eq!(value(&ctx, "d"), "2026-10-01");
    assert!(ctx.run_on_page(move |page| page.set_picker_value("2026-02-30")));
    assert_eq!(value(&ctx, "d"), "", "an impossible date clears the control");
    ctx.run_on_page(move |page| page.end_picker());

    click(&mut ctx, "t");
    let req = ctx
        .run_on_page(move |page| page.take_picker_request())
        .expect("a time input asks");
    assert_eq!(
        (req.kind, req.value.as_str(), req.min),
        (PickerKind::Time, "10:35", None)
    );
    assert!(ctx.run_on_page(move |page| page.set_picker_value("23:59:30")));
    assert_eq!(value(&ctx, "t"), "23:59:30");
    ctx.run_on_page(move |page| page.end_picker());

    // Empty until picked; a space between date and time is taken and normalised.
    click(&mut ctx, "dt");
    let req = ctx
        .run_on_page(move |page| page.take_picker_request())
        .expect("a datetime-local input asks");
    assert_eq!((req.kind, req.value.as_str()), (PickerKind::DateTimeLocal, ""));
    assert!(ctx.run_on_page(move |page| page.set_picker_value("2026-09-15 10:35")));
    assert_eq!(value(&ctx, "dt"), "2026-09-15T10:35");
    ctx.run_on_page(move |page| page.end_picker());

    // Readonly date inputs are not editable by picker either.
    click(&mut ctx, "ro");
    assert!(ctx.run_on_page(move |page| page.take_picker_request()).is_none());
    assert!(!ctx.run_on_page(move |page| page.set_picker_value("2026-05-05")));
}

#[test]
fn color_input_submits_what_the_picker_chose() {
    let mut ctx = page(
        r##"<form id="f" action="/go"><input name="c" id="c" type="color" value="#0066cc"><input id="s" type="submit"></form>"##,
    );
    click(&mut ctx, "c");
    ctx.run_on_page(move |page| page.take_picker_request());
    ctx.run_on_page(move |page| page.set_picker_value("Rebeccapurple"));
    ctx.run_on_page(move |page| page.end_picker());
    click(&mut ctx, "s");
    let sub = ctx.run_on_page(move |page| page.take_submission()).expect("submitted");
    assert_eq!(sub.url.query(), Some("c=%23663399"));
}

/// Gemini's query is the input itself, percent-encoded with `%20` for a space, and the
/// action's own query gives way to it.
#[cfg(feature = "gemini")]
#[test]
fn a_form_to_a_gemini_url_sends_its_input_as_the_query() {
    let mut ctx = page(r#"<form action="gemini://h.test/search?old"><input id="q" name="input"></form>"#);
    click(&mut ctx, "q");
    type_text(&mut ctx, "a b&ü");
    key(&mut ctx, "Enter");
    let sub = ctx
        .run_on_page(move |page| page.take_submission())
        .unwrap_or_else(|| panic!("Enter in the field submits"));
    assert_eq!(sub.url.as_str(), "gemini://h.test/search?a%20b%26%C3%BC");
}

// ── submit / reset ────────────────────────────────────────────────────────────

#[test]
fn submit_encodes_live_state_and_reset_restores_it() {
    let mut ctx = page(
        r#"<form id="f" action="/echo" method="post">
             <input id="t" name="t" value="a b">
             <input id="c" name="c" type="checkbox" value="on" checked>
             <input id="u" name="u" type="checkbox" value="on">
             <input name="r" type="radio" value="1" checked><input id="r2" name="r" type="radio" value="2">
             <select name="s"><option value="x">X</option><option value="y" selected>Y</option></select>
             <input name="h" type="hidden" value="h&v">
             <input name="dis" value="no" disabled>
             <button id="go" name="btn" value="go">Go</button>
             <button id="other" name="btn" value="other">Other</button>
             <button id="reset" type="reset">Reset</button>
           </form>"#,
    );
    click(&mut ctx, "t");
    type_text(&mut ctx, "c");
    click(&mut ctx, "c");
    click(&mut ctx, "r2");
    click(&mut ctx, "go");
    let sub = ctx
        .run_on_page(move |page| page.take_submission())
        .unwrap_or_else(|| panic!("submit button submits"));
    assert!(sub.post);
    assert_eq!(sub.url.as_str(), "http://test.local/echo");
    assert_eq!(
        sub.body,
        Some(FormBody::UrlEncoded("t=a+bc&r=2&s=y&h=h%26v&btn=go".into()))
    );

    click(&mut ctx, "reset");
    assert_eq!(value(&ctx, "t"), "a b");
    assert!(is_checked(&ctx, by_id(&ctx, "c")));
    assert!(!is_checked(&ctx, by_id(&ctx, "r2")));
    assert!(ctx.run_on_page(move |page| page.take_submission()).is_none());
}

#[test]
fn get_submit_replaces_the_query() {
    let mut ctx = page(r#"<form action="/s?old=1"><input name="q" value="v"><button id="b">go</button></form>"#);
    click(&mut ctx, "b");
    let sub = ctx
        .run_on_page(move |page| page.take_submission())
        .unwrap_or_else(|| panic!("submits"));
    assert!(!sub.post);
    assert_eq!(sub.url.as_str(), "http://test.local/s?q=v");
}

// ── textarea resize ───────────────────────────────────────────────────────────

#[test]
fn textarea_grip_drag_resizes() {
    let mut ctx = page(r#"<textarea id="ta" rows="3" cols="20">x</textarea>"#);
    let before = border_box(&ctx, by_id(&ctx, "ta"));
    let (gx, gy) = (before.x + before.width - 4.0, before.y + before.height - 4.0);
    ctx.run_on_page(move |page| page.focus_at(gx, gy));
    ctx.run_on_page(move |page| page.activate_at(gx, gy));
    ctx.run_on_page(move |page| page.drag_move(gx + 50.0, gy + 30.0));
    ctx.end_drag();
    render(&mut ctx);
    let after = border_box(&ctx, by_id(&ctx, "ta"));
    assert!(
        (after.width - (before.width + 50.0)).abs() < 1.0,
        "{before:?} -> {after:?}"
    );
    assert!(
        (after.height - (before.height + 30.0)).abs() < 1.0,
        "{before:?} -> {after:?}"
    );
}

/// Scaled up from its top-left corner, the grip shows at twice the offset, and a pointer move
/// is half as much in the textarea's own px.
#[test]
fn a_scaled_textarea_resizes_from_the_grip_where_it_shows() {
    let mut ctx =
        page(r#"<textarea id="ta" rows="3" cols="20" style="transform: scale(2); transform-origin: 0 0">x</textarea>"#);
    let before = border_box(&ctx, by_id(&ctx, "ta"));
    let (gx, gy) = (
        before.x + 2.0 * before.width - 4.0,
        before.y + 2.0 * before.height - 4.0,
    );
    ctx.run_on_page(move |page| page.focus_at(gx, gy));
    ctx.run_on_page(move |page| page.activate_at(gx, gy));
    ctx.run_on_page(move |page| page.drag_move(gx + 100.0, gy + 60.0));
    ctx.end_drag();
    render(&mut ctx);
    let after = border_box(&ctx, by_id(&ctx, "ta"));
    assert!(
        (after.width - (before.width + 50.0)).abs() < 1.0,
        "{before:?} -> {after:?}"
    );
    assert!(
        (after.height - (before.height + 30.0)).abs() < 1.0,
        "{before:?} -> {after:?}"
    );
}

// ── caret placement ───────────────────────────────────────────────────────────

/// Content box and font of a text control's layout element.
fn text_box(
    ctx: &Ctx,
    node: NodeId,
) -> (
    gosub_render_pipeline::common::geo::Rect,
    gosub_render_pipeline::common::font::FontInfo,
) {
    let ll = layer_list(ctx);
    let el = ll
        .layout_tree
        .arena
        .values()
        .find(|el| el.dom_node_id == node && matches!(el.context, ElementContext::FormControl(_)))
        .unwrap_or_else(|| panic!("{node:?} is not a form control"));
    let ElementContext::FormControl(fc) = &el.context else {
        unreachable!()
    };
    (el.box_model.content_box, fc.font_info.clone())
}

/// Turned half round, a text field shows its text mirrored: a click lands on the letter shown
/// under it.
#[test]
fn a_rotated_text_field_places_the_caret_where_the_text_shows() {
    use gosub_render_pipeline::painter::text_field;
    let mut ctx = page(r#"<input id="t" type="text" value="hello world" size="30" style="transform: rotate(180deg)">"#);
    let node = by_id(&ctx, "t");
    let b = border_box(&ctx, node);
    let (content, font) = text_box(&ctx, node);
    let x_after_hello = {
        let fs = ctx.peek(DocumentState::font_system);
        let w = text_field::width(&mut *fs.lock(), "hello", &font);
        content.x + text_field::inset_x(content.width) + w + 1.0
    };
    let (cx, cy) = (b.x + b.width / 2.0, b.y + b.height / 2.0);
    let y = content.y + content.height / 2.0;
    click_at(&mut ctx, 2.0 * cx - x_after_hello, 2.0 * cy - y);
    assert_eq!(ix(&ctx).control_edit_state(node).map(|s| s.caret), Some(5));
}

/// A fixed control does not scroll with the page: after a scroll, a click on a turned fixed text
/// field lands on the letter shown under it. With the scroll added the point slid along the
/// turned field.
#[test]
fn a_turned_fixed_text_field_takes_clicks_after_a_scroll() {
    let mut ctx = page(
        r#"<input id="t" type="text" value="hello world" size="30" style="position: fixed; top: 200px; left: 100px; transform: rotate(90deg)"><div style="height: 3000px"></div>"#,
    );
    let node = by_id(&ctx, "t");
    ctx.set_scroll(0.0, 700.0);
    render(&mut ctx);
    let b = border_box(&ctx, node);
    let (content, font) = text_box(&ctx, node);
    let x_after_hello = {
        let fs = ctx.peek(DocumentState::font_system);
        let w = text_field::width(&mut *fs.lock(), "hello", &font);
        content.x + text_field::inset_x(content.width) + w + 1.0
    };
    // A quarter turn about the centre: (x, y) shows at (cx - (y - cy), cy + (x - cx)).
    let (cx, cy) = (b.x + b.width / 2.0, b.y + b.height / 2.0);
    let y = content.y + content.height / 2.0;
    click_at(&mut ctx, cx - (y - cy), cy + (x_after_hello - cx));
    assert_eq!(ix(&ctx).control_edit_state(node).map(|s| s.caret), Some(5));
}

/// A fixed textarea's grip is where it shows after a scroll: a drag from halfway down its right
/// edge does not resize. With the scroll added that point was taken for the grip.
#[test]
fn a_fixed_textareas_grip_is_where_it_shows_after_a_scroll() {
    let mut ctx = page(
        r#"<textarea id="ta" rows="3" cols="20" style="position: fixed; top: 100px; left: 100px">x</textarea><div style="height: 3000px"></div>"#,
    );
    ctx.set_scroll(0.0, 700.0);
    render(&mut ctx);
    let drag = |ctx: &mut Ctx, (x, y): (f64, f64)| {
        ctx.run_on_page(move |page| page.focus_at(x, y));
        ctx.run_on_page(move |page| page.activate_at(x, y));
        ctx.run_on_page(move |page| page.drag_move(x + 50.0, y + 30.0));
        ctx.end_drag();
        render(ctx);
        border_box(ctx, by_id(ctx, "ta"))
    };
    let before = border_box(&ctx, by_id(&ctx, "ta"));
    let right_edge = (before.x + before.width - 4.0, before.y + before.height / 2.0);
    let after = drag(&mut ctx, right_edge);
    assert_eq!(after, before, "a drag from halfway down the right edge does not resize");
    let after = drag(
        &mut ctx,
        (before.x + before.width - 4.0, before.y + before.height - 4.0),
    );
    assert!(
        (after.width - (before.width + 50.0)).abs() < 1.0,
        "{before:?} -> {after:?}"
    );
}

/// Turned a quarter, a textarea's scrollbar lies across the page: dragging its thumb along it,
/// sideways on the screen, scrolls the rows.
#[test]
fn a_turned_textareas_thumb_follows_the_pointer_along_the_track() {
    let lines: Vec<String> = (1..=12).map(|i| format!("line {i}")).collect();
    let text = lines.join("\n");
    let mut ctx = page(&format!(
        r#"<textarea id="ta" rows="4" cols="20" style="transform: rotate(90deg)">{text}</textarea>"#
    ));
    let node = by_id(&ctx, "ta");
    let b = border_box(&ctx, node);
    let (content, font) = text_box(&ctx, node);
    let area = {
        let fs = ctx.peek(DocumentState::font_system);
        let mut fs = fs.lock();
        text_field::area_layout(&mut *fs, &text, &font, content)
    };
    let (Some(track), Some(thumb)) = (area.track, area.thumb(0)) else {
        panic!("12 rows in 4 have a scrollbar");
    };
    // A quarter turn about the centre: (x, y) shows at (cx - (y - cy), cy + (x - cx)).
    let (cx, cy) = (b.x + b.width / 2.0, b.y + b.height / 2.0);
    let (px, py) = (
        cx - (thumb.y + thumb.height / 2.0 - cy),
        cy + (thumb.x + thumb.width / 2.0 - cx),
    );
    ctx.run_on_page(move |page| page.focus_at(px, py));
    ctx.run_on_page(move |page| page.activate_at(px, py));
    // Down the track is leftwards on the screen.
    ctx.run_on_page(move |page| page.drag_move(px - track.height, py));
    ctx.end_drag();
    let scroll = ix(&ctx).control_edit_state(node).map(|s| s.scroll);
    assert_eq!(scroll, Some(area.rows.len() - area.rows_fit), "dragged to the end");
}

#[test]
fn click_places_the_caret_in_a_text_field() {
    use gosub_render_pipeline::painter::text_field;
    let mut ctx = page(r#"<input id="t" type="text" value="hello world" size="30">"#);
    let node = by_id(&ctx, "t");
    let (content, font) = text_box(&ctx, node);
    let x_after_hello = {
        let fs = ctx.peek(DocumentState::font_system);
        let w = text_field::width(&mut *fs.lock(), "hello", &font);
        content.x + text_field::inset_x(content.width) + w + 1.0
    };
    click_at(&mut ctx, x_after_hello, content.y + content.height / 2.0);
    assert_eq!(ix(&ctx).control_edit_state(node).map(|s| s.caret), Some(5));
    type_text(&mut ctx, "X");
    assert_eq!(value(&ctx, "t"), "helloX world");

    // Far right of the text → caret at the end; far left → at the start.
    click_at(
        &mut ctx,
        content.x + content.width - 1.0,
        content.y + content.height / 2.0,
    );
    type_text(&mut ctx, "!");
    assert_eq!(value(&ctx, "t"), "helloX world!");
    click_at(&mut ctx, content.x + 1.0, content.y + content.height / 2.0);
    type_text(&mut ctx, ">");
    assert_eq!(value(&ctx, "t"), ">helloX world!");
}

#[test]
fn click_places_the_caret_on_a_textarea_line() {
    let mut ctx = page(
        r#"<textarea id="ta" rows="4" cols="20">ab
cd
ef</textarea>"#,
    );
    let node = by_id(&ctx, "ta");
    let (content, font) = text_box(&ctx, node);
    let line_h = font.line_height_px().max(font.size);
    // Start of the second line.
    click_at(&mut ctx, content.x + 1.0, content.y + line_h * 1.5);
    type_text(&mut ctx, "Z");
    assert_eq!(value(&ctx, "ta"), "ab\nZcd\nef");
    // End of the third line.
    click_at(&mut ctx, content.x + content.width - 1.0, content.y + line_h * 2.5);
    type_text(&mut ctx, "!");
    assert_eq!(value(&ctx, "ta"), "ab\nZcd\nef!");
}

#[test]
fn click_places_the_caret_on_a_soft_wrapped_row() {
    let mut ctx = page(
        r#"<textarea id="ta" rows="5" cols="20">The quick brown fox jumps over the lazy dog and keeps on running</textarea>"#,
    );
    let node = by_id(&ctx, "ta");
    let (content, font) = text_box(&ctx, node);
    let line_h = font.line_height_px().max(font.size);
    let rows = {
        let fs = ctx.peek(DocumentState::font_system);
        let mut fs = fs.lock();
        let width = content.width - 2.0 * text_field::inset_x(content.width);
        text_field::layout_rows(
            &mut *fs,
            "The quick brown fox jumps over the lazy dog and keeps on running",
            &font,
            width,
        )
    };
    assert!(rows.len() >= 3, "the text must wrap into several rows: {rows:?}");
    // Click at the very start of the second visual row: the caret goes to that row's first char.
    click_at(&mut ctx, content.x + 1.0, content.y + line_h * 1.5);
    assert_eq!(ix(&ctx).control_edit_state(node).map(|s| s.caret), Some(rows[1].start));
    type_text(&mut ctx, "|");
    let v = value(&ctx, "ta");
    assert_eq!(&v[rows[1].start..=rows[1].start], "|");
}

// ── selection / clipboard / textarea navigation ───────────────────────────────

#[test]
fn shift_arrows_select_and_typing_replaces() {
    let mut ctx = page(r#"<input id="t" value="hello world">"#);
    click(&mut ctx, "t");
    key(&mut ctx, "End");
    chord(&mut ctx, "ArrowLeft", true, true); // Ctrl+Shift+Left: select "world"
    assert_eq!(selection(&ctx, "t"), Some((6, 11)));
    type_text(&mut ctx, "there");
    assert_eq!(value(&ctx, "t"), "hello there");
    assert_eq!(selection(&ctx, "t"), None);
    chord(&mut ctx, "a", true, false);
    assert_eq!(selection(&ctx, "t"), Some((0, 11)));
    key(&mut ctx, "Backspace");
    assert_eq!(value(&ctx, "t"), "");
    // Plain arrows collapse a selection to its edge instead of moving by one.
    type_text(&mut ctx, "abc");
    chord(&mut ctx, "Home", false, true);
    assert_eq!(selection(&ctx, "t"), Some((0, 3)));
    key(&mut ctx, "ArrowRight");
    assert_eq!((caret(&ctx, "t"), selection(&ctx, "t")), (Some(3), None));
}

#[test]
fn clipboard_goes_through_the_embedder() {
    let mut ctx = page(r#"<input id="t" value="copy me"><input id="p" type="password" value="secret">"#);
    click(&mut ctx, "t");
    chord(&mut ctx, "a", true, false);
    chord(&mut ctx, "c", true, false);
    assert_eq!(
        ctx.run_on_page(move |page| page.take_clipboard_write()).as_deref(),
        Some("copy me")
    );
    assert_eq!(ctx.run_on_page(move |page| page.take_clipboard_write()), None);
    chord(&mut ctx, "x", true, false);
    assert_eq!(
        ctx.run_on_page(move |page| page.take_clipboard_write()).as_deref(),
        Some("copy me")
    );
    assert_eq!(value(&ctx, "t"), "");
    chord(&mut ctx, "v", true, false);
    assert!(ctx.run_on_page(move |page| page.take_paste_request()));
    assert!(!ctx.run_on_page(move |page| page.take_paste_request()));
    // The embedder answers with the clipboard text; line breaks don't survive a single-line field.
    ctx.run_on_page(move |page| page.insert_text("pasted\nline"));
    assert_eq!(value(&ctx, "t"), "pastedline");
    // Password fields never hand out their text.
    click(&mut ctx, "p");
    chord(&mut ctx, "a", true, false);
    chord(&mut ctx, "c", true, false);
    assert_eq!(ctx.run_on_page(move |page| page.take_clipboard_write()), None);
}

#[test]
fn tab_into_a_text_field_selects_its_text() {
    let mut ctx = page(r#"<input id="a" value="first"><input id="b" value="second"><textarea id="c">body</textarea>"#);
    key(&mut ctx, "Tab");
    assert_eq!(selection(&ctx, "a"), Some((0, 5)));
    key(&mut ctx, "Tab");
    assert_eq!(selection(&ctx, "b"), Some((0, 6)));
    type_text(&mut ctx, "x");
    assert_eq!(value(&ctx, "b"), "x");
    // Textareas keep their caret (at the top) instead.
    key(&mut ctx, "Tab");
    assert_eq!(selection(&ctx, "c"), None);
    type_text(&mut ctx, ">");
    assert_eq!(value(&ctx, "c"), ">body");
}

#[test]
fn mouse_drag_and_double_click_select() {
    let mut ctx = page(r#"<input id="t" size="30" value="alpha beta gamma">"#);
    let node = by_id(&ctx, "t");
    let (content, font) = text_box(&ctx, node);
    let x_of = |ctx: &Ctx, chars: usize| {
        let fs = ctx.peek(DocumentState::font_system);
        let mut fs = fs.lock();
        let prefix: String = "alpha beta gamma".chars().take(chars).collect();
        content.x + text_field::inset_x(content.width) + text_field::width(&mut *fs, &prefix, &font)
    };
    let y = content.y + content.height / 2.0;
    // Press at "beta", drag to the end of "gamma".
    let (x0, x1) = (x_of(&ctx, 6), x_of(&ctx, 16));
    ctx.run_on_page(move |page| page.focus_at(x0, y));
    ctx.run_on_page(move |page| page.activate_at(x0, y));
    ctx.run_on_page(move |page| page.drag_move(x1 + 2.0, y));
    ctx.end_drag();
    assert_eq!(selection(&ctx, "t"), Some((6, 16)));
    // Two quick presses on "alpha" select the word.
    let xa = x_of(&ctx, 2);
    for _ in 0..2 {
        ctx.run_on_page(move |page| page.focus_at(xa, y));
        ctx.run_on_page(move |page| page.activate_at(xa, y));
        ctx.end_drag();
    }
    assert_eq!(selection(&ctx, "t"), Some((0, 5)));
}

#[test]
fn textarea_row_keys_and_scrolling() {
    let lines: Vec<String> = (1..=12).map(|i| format!("line {i}")).collect();
    let text = lines.join("\n");
    let mut ctx = page(&format!(r#"<textarea id="ta" rows="4" cols="20">{text}</textarea>"#));
    let node = by_id(&ctx, "ta");
    let (content, font) = text_box(&ctx, node);
    click_at(&mut ctx, content.x + 1.0, content.y + 1.0);
    assert_eq!(caret(&ctx, "ta"), Some(0));
    key(&mut ctx, "ArrowDown");
    key(&mut ctx, "ArrowDown");
    assert_eq!(caret(&ctx, "ta"), Some(text.find("line 3").unwrap_or(0)));
    key(&mut ctx, "End");
    assert_eq!(caret(&ctx, "ta"), Some(text.find("line 3").unwrap_or(0) + 6));
    chord(&mut ctx, "ArrowUp", false, true);
    assert_eq!(
        selection(&ctx, "ta"),
        Some((
            text.find("line 2").unwrap_or(0) + 6,
            text.find("line 3").unwrap_or(0) + 6
        ))
    );
    // Moving below the four visible rows scrolls the view to keep the caret inside.
    for _ in 0..5 {
        key(&mut ctx, "ArrowDown");
    }
    let scroll = ix(&ctx).control_edit_state(node).map(|s| s.scroll);
    assert_eq!(scroll, Some(3), "the caret is on row 6 (0-based); 4 rows fit");
    // The wheel scrolls independently of the caret; typing brings the caret back into view.
    let (cx, cy) = (content.x + 5.0, content.y + 5.0);
    ctx.update_hover(cx, cy);
    assert!(ctx.area_scroll(cx, cy, -200.0));
    assert_eq!(ix(&ctx).control_edit_state(node).map(|s| s.scroll), Some(0));
    type_text(&mut ctx, "!");
    assert_eq!(ix(&ctx).control_edit_state(node).map(|s| s.scroll), Some(3));
    // The scrollbar is there: the text block is narrower than the content box.
    let area = {
        let fs = ctx.peek(DocumentState::font_system);
        let mut fs = fs.lock();
        text_field::area_layout(&mut *fs, &value(&ctx, "ta"), &font, content)
    };
    assert!(area.track.is_some());
    assert!(area.text.width < content.width - 8.0);
}

#[test]
fn shift_up_across_a_soft_wrap_keeps_going() {
    let text = "line 1 the first\nline 2\nline 3\nline 4\nline 5 has a few more words so it wraps around\nline 6\nline 7\nline 8\nline 9\nline 10\nline 11\nline 12 the last";
    let mut ctx = page(&format!(r#"<textarea id="ta" rows="4" cols="40">{text}</textarea>"#));
    let node = by_id(&ctx, "ta");
    let (content, font) = text_box(&ctx, node);
    let rows = {
        let fs = ctx.peek(DocumentState::font_system);
        let mut fs = fs.lock();
        text_field::area_layout(&mut *fs, text, &font, content).rows
    };
    // Line 5 wraps once: rows 4 (soft) and 5 (hard), then "line 6" is row 6.
    assert!(!rows[4].hard_end && rows[5].hard_end && rows.len() == 13, "{rows:?}");
    let (cx, cy) = (content.x + 5.0, content.y + 5.0);
    ctx.update_hover(cx, cy);
    assert!(ctx.area_scroll(cx, cy, 200.0));
    assert_eq!(ix(&ctx).control_edit_state(node).map(|s| s.scroll), Some(5));
    // Third visible row is row 7 ("line 7"); click past its end.
    click_at(&mut ctx, content.x + 100.0, content.y + 2.5 * 18.0);
    assert_eq!(caret(&ctx, "ta"), Some(rows[7].end));
    key(&mut ctx, "ArrowUp");
    assert_eq!(caret(&ctx, "ta"), Some(rows[6].end));
    // Up onto the wrapped tail keeps the column (6 chars in on both rows); the anchor stays.
    chord(&mut ctx, "ArrowUp", false, true);
    assert_eq!(
        caret(&ctx, "ta"),
        Some(rows[5].start + 6.min(rows[5].end - rows[5].start))
    );
    chord(&mut ctx, "ArrowUp", false, true);
    assert_eq!(caret(&ctx, "ta"), Some(rows[4].start + 6));
    assert_eq!(ix(&ctx).control_edit_state(node).map(|s| s.scroll), Some(4));
    chord(&mut ctx, "End", false, true);
    // End of a soft-wrapped row is the wrap point.
    assert_eq!(caret(&ctx, "ta"), Some(rows[4].end));
    assert_eq!(selection(&ctx, "ta"), Some((rows[4].end, rows[6].end)));
}

#[test]
fn caret_after_a_space_sits_past_the_full_space() {
    let ctx = page(r#"<input id="t" size="30" value="hello   world">"#);
    let node = by_id(&ctx, "t");
    let (_, font) = text_box(&ctx, node);
    let fs = ctx.peek(DocumentState::font_system);
    let mut fs = fs.lock();
    let space = text_field::space_advance(&mut *fs, &font);
    assert!(space > font.size * 0.15, "a real space advance, got {space}");
    // Caret x after "hello " = width("hello") + one real space, not a 0.3em guess.
    let w5 = text_field::width(&mut *fs, "hello", &font);
    let x6 = text_field::x_in_row(&mut *fs, "hello   world", 6, &font);
    assert!((x6 - (w5 + space)).abs() < 0.5, "x6={x6} w5={w5} space={space}");
    // Each boundary inside the space run gets its own x, and clicks map back to it.
    let x7 = text_field::x_in_row(&mut *fs, "hello   world", 7, &font);
    assert!((x7 - x6 - space).abs() < 0.5);
    assert_eq!(text_field::index_at_x(&mut *fs, "hello   world", &font, x7 + 1.0), 7);
}

// ── cursor shape ──────────────────────────────────────────────────────────────

#[test]
fn cursor_kind_follows_whats_under_the_pointer() {
    use crate::engine::events::CursorShape as CursorKind;
    let lines: Vec<String> = (1..=9).map(|i| format!("row {i}")).collect();
    let mut ctx = page(&format!(
        r#"<input id="t" value="x"> <button id="b">Go</button> <a id="l" href="/x">link</a>
           <textarea id="ta" rows="3" cols="20">{}</textarea>
           <input id="d" disabled value="y">"#,
        lines.join("\n")
    ));
    // asked where the document is, as the tab worker's pointer move does
    let cursor_at = |ctx: &Ctx, x: f64, y: f64| ctx.peek(move |page| page.cursor_at(x, y));
    let probe = |ctx: &mut Ctx, id: &str| {
        let (x, y) = center(ctx, by_id(ctx, id));
        ctx.update_hover(x, y);
        cursor_at(ctx, x, y)
    };
    assert_eq!(probe(&mut ctx, "t"), CursorKind::Text);
    assert_eq!(probe(&mut ctx, "b"), CursorKind::Default);
    assert_eq!(probe(&mut ctx, "l"), CursorKind::Pointer);
    assert_eq!(probe(&mut ctx, "ta"), CursorKind::Text);
    // A disabled field doesn't invite typing.
    assert_eq!(probe(&mut ctx, "d"), CursorKind::Default);
    // The textarea's grip corner resizes; its scrollbar strip is not text.
    let ta = by_id(&ctx, "ta");
    let bb = border_box(&ctx, ta);
    let (gx, gy) = (bb.x + bb.width - 4.0, bb.y + bb.height - 4.0);
    ctx.update_hover(gx, gy);
    assert_eq!(cursor_at(&ctx, gx, gy), CursorKind::Resize);
    let (content, _) = text_box(&ctx, ta);
    let (sx, sy) = (content.x + content.width - 3.0, content.y + 3.0);
    ctx.update_hover(sx, sy);
    assert_eq!(cursor_at(&ctx, sx, sy), CursorKind::Default);
}

/// Flush the autofocus candidates, as the tab worker does after a frame, and wait for the
/// answer: whether focus moved.
fn autofocused(ctx: &mut Ctx) -> bool {
    ctx.take_page_notes();
    assert!(!ctx.flush_autofocus(), "answered with the reply");
    ctx.wait_page();
    ctx.take_page_notes().focus_moved
}

#[test]
fn autofocus_focuses_the_first_candidate_in_tree_order_once() {
    let mut ctx = page(r#"<input id="a"><input id="b" autofocus><input id="c" autofocus>"#);
    assert!(autofocused(&mut ctx), "nothing was autofocused");
    assert_eq!(ctx.focused_node(), Some(by_id(&ctx, "b")));
    // Processed: a later flush leaves focus where the user put it.
    let a = by_id(&ctx, "a");
    ctx.run_on_page(move |page| page.set_focus(Some(a), true));
    assert!(!autofocused(&mut ctx));
    assert_eq!(ctx.focused_node(), Some(a));
}

#[test]
fn autofocus_passes_over_a_candidate_that_cannot_take_focus() {
    let mut ctx = page(
        r#"<input id="a" autofocus disabled><p id="p" autofocus>text</p>
<input id="h" autofocus style="display:none"><input id="b" autofocus>"#,
    );
    assert!(autofocused(&mut ctx));
    assert_eq!(ctx.focused_node(), Some(by_id(&ctx, "b")));
}

#[test]
fn autofocus_yields_to_a_fragment_that_indicates_an_element() {
    let mut ctx = page_at(
        "http://test.local/page.html#there",
        r#"<input autofocus><p id="there">here</p>"#,
    );
    assert!(!autofocused(&mut ctx));
    assert_eq!(ctx.focused_node(), None);

    // A fragment that indicates nothing, or the top, leaves autofocus be.
    for url in ["http://test.local/page.html#nowhere", "http://test.local/page.html#top"] {
        let mut ctx = page_at(url, r#"<input id="i" autofocus>"#);
        assert!(autofocused(&mut ctx), "{url}");
        assert_eq!(ctx.focused_node(), Some(by_id(&ctx, "i")), "{url}");
    }
    // `<a name>` indicates too, and the fragment is matched decoded as well.
    let mut ctx = page_at(
        "http://test.local/page.html#two%20words",
        r#"<input autofocus><a name="two words">x</a>"#,
    );
    assert!(!autofocused(&mut ctx));
}

#[test]
fn autofocus_yields_to_focus_already_moved() {
    let mut ctx = page(r#"<input id="a"><input id="b" autofocus>"#);
    let a = by_id(&ctx, "a");
    ctx.run_on_page(move |page| page.set_focus(Some(a), true));
    assert!(!autofocused(&mut ctx));
    assert_eq!(ctx.focused_node(), Some(a));
}

/// The typed value of `node` in the snapshot the last pass painted with.
fn painted_value(ctx: &Ctx, node: NodeId) -> Option<String> {
    let ll = layer_list(ctx);
    ll.layout_tree
        .render_tree
        .doc
        .interaction()
        .control_edit_state(node)
        .map(|s| s.value.clone())
}

#[test]
fn typing_repaints_without_a_relayout_and_paints_what_was_typed() {
    let mut ctx = page(r#"<input id="t" value="ab">"#);
    click(&mut ctx, "t");
    let node = by_id(&ctx, "t");
    ctx.run_on_page(move |page| page.edit_key("c", false, false, false));
    assert_eq!(
        ctx.peek(move |page| page.damage.level()),
        DamageLevel::Paint,
        "typing is paint-only"
    );
    render(&mut ctx);
    assert_eq!(painted_value(&ctx, node).as_deref(), Some("abc"));
}

#[test]
fn the_gpu_scene_paints_what_was_typed() {
    let mut ctx = page(r#"<input id="t" value="ab">"#);
    ctx.run_on_page(move |page| page.pipeline_cache = None);
    ctx.invalidate_render();
    ctx.rebuild_scene_cache_if_needed();
    let (x, y) = center(&ctx, by_id(&ctx, "t"));
    ctx.run_on_page(move |page| page.focus_at(x, y));
    ctx.rebuild_scene_cache_if_needed();
    let node = by_id(&ctx, "t");
    ctx.run_on_page(move |page| page.edit_key("c", false, false, false));
    ctx.rebuild_scene_cache_if_needed();
    assert_eq!(painted_value(&ctx, node).as_deref(), Some("abc"));
}

#[test]
fn a_pass_forgets_the_state_of_a_deleted_control() {
    let mut ctx = page(r#"<input id="t" value="ab"><input type="checkbox" id="c">"#);
    click(&mut ctx, "c");
    click(&mut ctx, "t");
    type_text(&mut ctx, "c");
    let (t, c) = (by_id(&ctx, "t"), by_id(&ctx, "c"));
    assert!(
        ctx.peek(move |page| page.interaction.edits.contains_key(&t))
            && ctx.peek(move |page| page.interaction.checked.contains_key(&c))
    );

    // Nothing else may hold the document while it is edited in place.
    edit_document(&mut ctx, move |doc| {
        doc.delete_node_by_id(t);
        doc.delete_node_by_id(c);
    });
    render(&mut ctx);

    assert_eq!(
        ctx.peek(move |page| page.interaction.focus),
        None,
        "focus goes with its node"
    );
    assert!(ctx.peek(move |page| page.interaction.edits.is_empty()));
    assert!(ctx.peek(move |page| page.interaction.checked.is_empty()));
}

/// Edit the document in place, as script will; nothing else may hold it meanwhile.
fn edit_document(ctx: &mut Ctx, edit: impl FnOnce(&mut EngineDocument<DefaultRenderConfig>) + Send + 'static) {
    ctx.run_on_page(move |page| {
        page.document_adapter = None;
        page.pipeline_cache = None;
        page.scene_cache = None;
        page.retained_layout = None;
        edit(page.document.as_mut().and_then(Arc::get_mut).expect("sole owner"));
    });
    ctx.invalidate_render();
}

/// The HTML removing steps move focus to the viewport when the focused element, or an ancestor
/// of it, leaves the document: keys reach no control, and putting it back does not focus it.
#[test]
fn detaching_an_ancestor_of_the_focused_control_leaves_nothing_focused() {
    let mut ctx = page(r#"<div id="w"><p><input id="t" value="ab"></p></div>"#);
    click(&mut ctx, "t");
    type_text(&mut ctx, "c");
    let (w, t) = (by_id(&ctx, "w"), by_id(&ctx, "t"));
    let body = doc(&ctx).parent(w).expect("in the body");
    assert_eq!(focused_id(&ctx).as_deref(), Some("t"));

    edit_document(&mut ctx, move |doc| doc.detach(w));

    assert_eq!(ctx.focused_node(), None, "already before the next pass");
    key(&mut ctx, "d");
    assert_eq!(ctx.peek(move |page| page.interaction.focus), None);
    assert_eq!(ix(&ctx).control_edit_state(t).map(|s| s.value.as_str()), Some("abc"));

    edit_document(&mut ctx, move |doc| {
        doc.attach(w, body, None).expect("back in the body")
    });
    render(&mut ctx);
    assert_eq!(focused_id(&ctx), None);
    assert!(!ix(&ctx).is_focus_within(body));
}

#[test]
fn deleting_an_ancestor_of_the_focused_control_leaves_nothing_focused() {
    let mut ctx = page(r#"<div id="w"><p><input id="t" value="ab"></p></div>"#);
    click(&mut ctx, "t");
    let (w, t) = (by_id(&ctx, "w"), by_id(&ctx, "t"));

    edit_document(&mut ctx, move |doc| doc.remove(w));
    render(&mut ctx);

    assert!(doc(&ctx).contains(t), "the input outlives its ancestor");
    assert_eq!(ctx.peek(move |page| page.interaction.focus), None);
    assert_eq!(ctx.focused_node(), None);
}

#[test]
fn a_blur_while_the_focused_control_is_out_of_the_document_sticks() {
    let mut ctx = page(r#"<div id="w"><input id="t"></div>"#);
    click(&mut ctx, "t");
    let w = by_id(&ctx, "w");
    let body = doc(&ctx).parent(w).expect("in the body");

    edit_document(&mut ctx, move |doc| doc.detach(w));
    ctx.run_on_page(|page| page.set_focus(None, false));
    edit_document(&mut ctx, move |doc| {
        doc.attach(w, body, None).expect("back in the body")
    });

    assert_eq!(focused_id(&ctx), None);
}

#[test]
fn a_window_blur_while_the_open_select_is_out_of_the_document_sticks() {
    let mut ctx = page(r#"<div id="w"><select id="s"><option>a</option><option>b</option></select></div>"#);
    click(&mut ctx, "s");
    assert!(ix(&ctx).open_select().is_some(), "the click opened it");
    let w = by_id(&ctx, "w");
    let body = doc(&ctx).parent(w).expect("in the body");

    edit_document(&mut ctx, move |doc| doc.detach(w));
    ctx.run_on_page(|page| input::with_input(page, |input, host| input.blur(host)));
    edit_document(&mut ctx, move |doc| {
        doc.attach(w, body, None).expect("back in the body")
    });

    assert!(ix(&ctx).open_select().is_none());
    assert_eq!(focused_id(&ctx), None);
}

#[test]
fn detaching_the_open_select_closes_its_dropdown() {
    let mut ctx = page(r#"<div id="w"><select id="s"><option>a</option><option>b</option></select></div>"#);
    click(&mut ctx, "s");
    assert!(ix(&ctx).open_select().is_some(), "the click opened it");
    let w = by_id(&ctx, "w");

    edit_document(&mut ctx, move |doc| doc.detach(w));

    assert!(ix(&ctx).open_select().is_none());
    render(&mut ctx);
    assert!(ctx.peek(move |page| page.interaction.open_select.is_none()));
}

// ── constraint validation ─────────────────────────────────────────────────────

/// Activate `button` and return what came of it: the URL submitted to, or the id of the control
/// validation stopped at with its message.
fn submit_via(ctx: &mut Ctx, button: &str) -> Result<String, (String, String)> {
    click(ctx, button);
    outcome(ctx)
}

fn outcome(ctx: &mut Ctx) -> Result<String, (String, String)> {
    let report = ctx.run_on_page(move |page| page.take_invalid_report());
    let sub = ctx.run_on_page(move |page| page.take_submission());
    match (report, sub) {
        (Some(r), None) => {
            let id = doc(ctx).attribute(r.node, "id").unwrap_or_default().to_string();
            Err((id, r.message))
        }
        (None, Some(sub)) => Ok(sub.url.to_string()),
        (r, s) => panic!("expected a report or a submission, got {r:?} and {s:?}"),
    }
}

/// `field_html` (with `id="f"`) in a form with a submit button: what submitting it gives.
fn validate(field_html: &str) -> Result<String, (String, String)> {
    let mut ctx = page(&format!(
        r#"<form action="/go">{field_html}<button id="go">go</button></form>"#
    ));
    submit_via(&mut ctx, "go")
}

fn invalid(message: &str) -> Result<String, (String, String)> {
    Err(("f".to_string(), message.to_string()))
}

#[test]
fn a_required_field_stops_the_submit_and_takes_the_focus() {
    let mut ctx = page(
        r#"<form action="/go"><input id="a" name="a"><input id="f" name="f" required><button id="go">go</button></form>"#,
    );
    assert_eq!(submit_via(&mut ctx, "go"), invalid("Please fill out this field."));
    assert_eq!(focused_id(&ctx).as_deref(), Some("f"));
    // Filled in, the same click submits.
    type_text(&mut ctx, "x");
    assert_eq!(
        submit_via(&mut ctx, "go"),
        Ok("http://test.local/go?a=&f=x".to_string())
    );
}

/// The report holds the control's box on the page, whatever the scroll: the worker scrolls it
/// into view and turns it into viewport px.
#[test]
fn the_report_points_at_the_control_on_the_page() {
    let mut ctx = page(
        r#"<div style="height:300px"></div><form action="/go"><input id="f" required><button id="go">go</button></form><div style="height:2000px"></div>"#,
    );
    let field = border_box(&ctx, by_id(&ctx, "f"));
    click(&mut ctx, "go");
    let report = ctx
        .run_on_page(move |page| page.take_invalid_report())
        .unwrap_or_else(|| panic!("a report"));
    assert_eq!(report.anchor, Some((field, TileAnchor::Scroll)));
    ctx.set_scroll(0.0, 100.0);
    render(&mut ctx);
    let (x, y) = center(&ctx, by_id(&ctx, "go"));
    click_at(&mut ctx, x, y - 100.0);
    let report = ctx
        .run_on_page(move |page| page.take_invalid_report())
        .unwrap_or_else(|| panic!("a report"));
    assert_eq!(report.anchor, Some((field, TileAnchor::Scroll)));
}

/// A fixed control's box is in viewport px whatever the scroll, and says so.
#[test]
fn a_fixed_controls_report_is_in_viewport_px() {
    let mut ctx = page(
        r#"<form action="/go"><input id="f" required style="position:fixed;top:500px;left:20px"><button id="go">go</button></form><div style="height:3000px"></div>"#,
    );
    let field = border_box(&ctx, by_id(&ctx, "f"));
    ctx.set_scroll(0.0, 700.0);
    render(&mut ctx);
    // Its box is its place in the viewport, so a click there reaches it.
    let (x, y) = center(&ctx, by_id(&ctx, "f"));
    click_at(&mut ctx, x, y);
    assert_eq!(focused_id(&ctx).as_deref(), Some("f"));
    key(&mut ctx, "Enter");
    let report = ctx
        .run_on_page(move |page| page.take_invalid_report())
        .unwrap_or_else(|| panic!("a report"));
    assert_eq!(report.anchor, Some((field, TileAnchor::Fixed)));
    assert_eq!((field.x, field.y), (20.0, 500.0));
}

/// A control that is not rendered still stops the submit; there is no box to point at and
/// nothing takes the focus, so keys do not go to a control no one can see.
#[test]
fn an_unrendered_invalid_control_stops_the_submit_without_a_box() {
    let mut ctx = page(
        r#"<form action="/go"><input id="q"><input id="f" required style="display:none"><button id="go">go</button></form>"#,
    );
    click(&mut ctx, "q");
    key(&mut ctx, "Enter");
    let report = ctx
        .run_on_page(move |page| page.take_invalid_report())
        .unwrap_or_else(|| panic!("a report"));
    assert_eq!(report.anchor, None);
    assert!(ctx.run_on_page(move |page| page.take_submission()).is_none());
    assert_eq!(focused_id(&ctx).as_deref(), Some("q"));
}

/// An unrendered invalid control before a rendered one: the report and the focus go to the
/// one the user can see.
#[test]
fn the_report_skips_an_invalid_control_that_is_not_rendered() {
    let mut ctx = page(
        r#"<form action="/go"><input id="h" required style="display:none"><input id="f" type="email" value="x"><button id="go">go</button></form>"#,
    );
    let field = border_box(&ctx, by_id(&ctx, "f"));
    click(&mut ctx, "go");
    let report = ctx
        .run_on_page(move |page| page.take_invalid_report())
        .unwrap_or_else(|| panic!("a report"));
    assert_eq!(report.anchor, Some((field, TileAnchor::Scroll)));
    assert_eq!(report.message, "Please enter an email address.");
    assert_eq!(focused_id(&ctx).as_deref(), Some("f"));
}

#[test]
fn enter_in_another_field_is_held_to_the_constraints_too() {
    let mut ctx =
        page(r#"<form action="/go"><input id="q" name="q"><input id="f" required><button>go</button></form>"#);
    click(&mut ctx, "q");
    key(&mut ctx, "Enter");
    assert_eq!(outcome(&mut ctx), invalid("Please fill out this field."));
    assert_eq!(focused_id(&ctx).as_deref(), Some("f"));
}

#[test]
fn each_kind_of_missing_value_has_its_message() {
    assert_eq!(
        validate(r#"<textarea id="f" required></textarea>"#),
        invalid("Please fill out this field.")
    );
    assert_eq!(
        validate(r#"<input id="f" type="checkbox" required>"#),
        invalid("Please check this box if you want to proceed.")
    );
    assert!(validate(r#"<input id="f" type="checkbox" required checked>"#).is_ok());
    assert_eq!(
        validate(r#"<select id="f" required><option value="">Pick one</option><option>a</option></select>"#),
        invalid("Please select an item in the list.")
    );
    assert!(validate(
        r#"<select id="f" required><option value="">Pick one</option><option selected>a</option></select>"#
    )
    .is_ok());
    // An empty first option inside an optgroup, or in a multi-row list, is no placeholder.
    assert!(validate(r#"<select id="f" required size="3"><option value="" selected>-</option></select>"#).is_ok());
    // A list box selects nothing by itself.
    assert_eq!(
        validate(r#"<select id="f" required size="3"><option>a</option></select>"#),
        invalid("Please select an item in the list.")
    );
    assert!(
        validate(r#"<select id="f" required><optgroup label="g"><option value="">-</option></optgroup></select>"#)
            .is_ok()
    );
    // The placeholder is the first option in the list, which here is in the optgroup: the
    // empty option after it is a choice like any other.
    assert!(validate(
        r#"<select id="f" required><optgroup label="g"><option value="">-</option></optgroup><option value="" selected>none</option></select>"#
    )
    .is_ok());
    // size="0" is a display size of 0, not 1 (HTML 4.10.7): nothing is selected by default and
    // there is no placeholder, so a picked empty option counts. A size the rules read as 1 is 1.
    assert_eq!(
        validate(r#"<select id="f" required size="0"><option value="">-</option><option>a</option></select>"#),
        invalid("Please select an item in the list.")
    );
    assert!(validate(
        r#"<select id="f" required size="0"><option value="" selected>-</option><option>a</option></select>"#
    )
    .is_ok());
    assert_eq!(
        validate(r#"<select id="f" required size=" 1px"><option value="">-</option><option>a</option></select>"#),
        invalid("Please select an item in the list.")
    );
    // A size past any integer type is still a size, and a large one: a list, so no placeholder.
    assert!(validate(
        r#"<select id="f" required size="99999999999999999999"><option value="" selected>-</option><option>a</option></select>"#
    )
    .is_ok());
}

#[test]
fn a_radio_group_is_missing_until_one_of_it_is_checked() {
    let mut ctx = page(
        r#"<form action="/go"><input type="radio" name="r" id="f" value="1"><input type="radio" name="r" id="b" value="2" required><input type="radio" name="other" id="c"><button id="go">go</button></form>"#,
    );
    // `required` on any member makes the group required; the first member is reported.
    assert_eq!(
        submit_via(&mut ctx, "go"),
        invalid("Please select one of these options.")
    );
    click(&mut ctx, "b");
    assert_eq!(submit_via(&mut ctx, "go"), Ok("http://test.local/go?r=2".to_string()));
    // Any member checked will do, the first as well.
    click(&mut ctx, "f");
    assert_eq!(submit_via(&mut ctx, "go"), Ok("http://test.local/go?r=1".to_string()));
}

#[test]
fn email_and_url_values_are_checked_for_their_syntax() {
    let cases = [
        (r#"<input id="f" type="email" value="a@b">"#, true),
        (r#"<input id="f" type="email" value=" a@b.example ">"#, true),
        (r#"<input id="f" type="email" value="ab">"#, false),
        (r#"<input id="f" type="email" value="a@-b">"#, false),
        (r#"<input id="f" type="email" multiple value="a@b, c@d">"#, true),
        (r#"<input id="f" type="email" multiple value="a@b, cd">"#, false),
        (r#"<input id="f" type="email" value="">"#, true),
        (r#"<input id="f" type="url" value="https://x.example/">"#, true),
        (r#"<input id="f" type="url" value="x.example">"#, false),
    ];
    for (html, ok) in cases {
        let got = validate(html);
        assert_eq!(got.is_ok(), ok, "{html}: {got:?}");
    }
    assert_eq!(
        validate(r#"<input id="f" type="email" value="ab">"#),
        invalid("Please enter an email address.")
    );
    assert_eq!(
        validate(r#"<input id="f" type="url" value="x">"#),
        invalid("Please enter a URL.")
    );
}

#[test]
fn a_pattern_must_match_the_whole_value() {
    assert!(validate(r#"<input id="f" pattern="[0-9]{3}" value="123">"#).is_ok());
    assert_eq!(
        validate(r#"<input id="f" pattern="[0-9]{3}" value="1234">"#),
        invalid("Please match the requested format.")
    );
    assert_eq!(
        validate(r#"<input id="f" pattern="[0-9]{3}" value="12a" title="Three digits">"#),
        invalid("Please match the requested format: Three digits")
    );
    // An empty value never mismatches; a pattern that does not compile is no constraint.
    assert!(validate(r#"<input id="f" pattern="[0-9]{3}">"#).is_ok());
    assert!(validate(r#"<input id="f" pattern="(" value="x">"#).is_ok());
    // Compiled on its own first: `a)|(b` only compiles inside the anchors.
    assert!(validate(r#"<input id="f" pattern="a)|(b" value="x">"#).is_ok());
    // As in JavaScript, \d and \w are ASCII, also inside brackets.
    for (pattern, value) in [
        (r"\d{3}", "\u{663}\u{664}\u{665}"),
        (r"[\w]+", "\u{e9}"),
        (r"\w+", "\u{e9}"),
    ] {
        assert_eq!(
            validate(&format!(r#"<input id="f" pattern="{pattern}" value="{value}">"#)),
            invalid("Please match the requested format."),
            "{pattern}"
        );
    }
    assert!(validate(r#"<input id="f" pattern="\D\W\d" value="a 1">"#).is_ok());
    assert!(validate(r#"<input id="f" pattern="\\d" value="\d">"#).is_ok());
    // `pattern` does not apply to a textarea.
    assert!(validate(r#"<textarea id="f" pattern="x">y</textarea>"#).is_ok());
}

#[test]
fn lengths_count_only_once_the_user_edited_the_value() {
    // The page's own value is not held to the lengths.
    assert!(validate(r#"<input id="f" minlength="3" value="ab">"#).is_ok());
    assert!(validate(r#"<input id="f" maxlength="1" value="ab">"#).is_ok());
    let mut ctx =
        page(r#"<form action="/go"><input id="f" minlength="3" maxlength="5"><button id="go">go</button></form>"#);
    click(&mut ctx, "f");
    type_text(&mut ctx, "ab");
    assert_eq!(
        submit_via(&mut ctx, "go"),
        invalid("Please use at least 3 characters (you are currently using 2 characters).")
    );
    type_text(&mut ctx, "cdef");
    assert_eq!(
        submit_via(&mut ctx, "go"),
        invalid("Please use no more than 5 characters (you are currently using 6 characters).")
    );
}

/// The lengths are parsed as non-negative integers (HTML 2.3.4.2): leading whitespace and `+`
/// are skipped and the digits end at the first non-digit.
#[test]
fn lengths_are_parsed_as_non_negative_integers() {
    let mut ctx =
        page(r#"<form action="/go"><input id="f" minlength=" +3" maxlength="5px"><button id="go">go</button></form>"#);
    click(&mut ctx, "f");
    type_text(&mut ctx, "ab");
    assert_eq!(
        submit_via(&mut ctx, "go"),
        invalid("Please use at least 3 characters (you are currently using 2 characters).")
    );
    type_text(&mut ctx, "cdef");
    assert_eq!(
        submit_via(&mut ctx, "go"),
        invalid("Please use no more than 5 characters (you are currently using 6 characters).")
    );
}

/// Only ASCII whitespace is trimmed from an e-mail address; a no-break space is part of it.
#[test]
fn an_email_is_trimmed_of_ascii_whitespace_only() {
    assert!(validate("<input id=\"f\" type=\"email\" value=\" a@b.c\t\">").is_ok());
    assert_eq!(
        validate("<input id=\"f\" type=\"email\" value=\"\u{a0}a@b.c\">"),
        invalid("Please enter an email address.")
    );
}

/// Clicking into a field places the caret; it does not make the page's value the user's.
/// Typing does, even when the result is the page's value again.
#[test]
fn a_click_alone_is_no_edit() {
    for field in [
        r#"<input id="f" minlength="5" value="ab">"#,
        r#"<input id="f" maxlength="1" value="abc">"#,
        r#"<input id="f" type="number" value="abc">"#,
    ] {
        let mut ctx = page(&format!(
            r#"<form action="/go">{field}<button id="go">go</button></form>"#
        ));
        click(&mut ctx, "f");
        assert!(submit_via(&mut ctx, "go").is_ok(), "{field}");
    }
    let mut ctx =
        page(r#"<form action="/go"><input id="f" minlength="5" value="ab"><button id="go">go</button></form>"#);
    click(&mut ctx, "f");
    type_text(&mut ctx, "c");
    key(&mut ctx, "Backspace");
    assert_eq!(
        submit_via(&mut ctx, "go"),
        invalid("Please use at least 5 characters (you are currently using 2 characters).")
    );
}

#[test]
fn a_number_is_held_to_its_bounds_and_step() {
    let cases = [
        (
            r#"<input id="f" type="number" min="2" value="1">"#,
            Some("Value must be greater than or equal to 2."),
        ),
        (
            r#"<input id="f" type="number" max="2.5" value="3">"#,
            Some("Value must be less than or equal to 2.5."),
        ),
        (
            r#"<input id="f" type="number" min="0" value="1.5">"#,
            Some("Please enter a valid value. The two nearest valid values are 1 and 2."),
        ),
        // Without `min`, the step counts from the markup value.
        (r#"<input id="f" type="number" value="1.5">"#, None),
        (r#"<input id="f" type="number" step="any" value="1.5">"#, None),
        (r#"<input id="f" type="number" step="ANY" value="1.5">"#, None),
        // Only the bare keyword is "any"; " any" is a step that does not parse, so 1.
        (
            r#"<input id="f" type="number" min="0" step=" any" value="1.5">"#,
            Some("Please enter a valid value. The two nearest valid values are 1 and 2."),
        ),
        (r#"<input id="f" type="number" step="0.5" value="1.5">"#, None),
        // The step counts from `min`.
        (
            r#"<input id="f" type="number" min="1" step="2" value="4">"#,
            Some("Please enter a valid value. The two nearest valid values are 3 and 5."),
        ),
        (
            r#"<input id="f" type="number" min="1" max="4" step="2" value="4">"#,
            Some("Please enter a valid value. The nearest valid value is 3."),
        ),
        (r#"<input id="f" type="number" step="0.1" value="0.3">"#, None),
        (
            r#"<input id="f" type="number" required>"#,
            Some("Please fill out this field."),
        ),
        // A page's bad value sanitises to empty, and so does one too large for a double.
        (r#"<input id="f" type="number" value="1e">"#, None),
        (r#"<input id="f" type="number" value="1e999" max="1">"#, None),
        // Attributes are read leniently: whitespace, a `+`, trailing junk.
        (
            r#"<input id="f" type="number" min=" +2" value="1">"#,
            Some("Value must be greater than or equal to 2."),
        ),
        (
            r#"<input id="f" type="number" max="5px" value="6">"#,
            Some("Value must be less than or equal to 5."),
        ),
        (r#"<input id="f" type="number" step=" 0.5" value="1.5">"#, None),
        // Small steps keep their digits; large values stay on their step.
        (
            r#"<input id="f" type="number" step="0.0000001" min="0" value="0.00000015">"#,
            Some("Please enter a valid value. The two nearest valid values are 0.0000001 and 0.0000002."),
        ),
        (
            r#"<input id="f" type="number" step="0.1" min="0" value="0.35">"#,
            Some("Please enter a valid value. The two nearest valid values are 0.3 and 0.4."),
        ),
        (
            r#"<input id="f" type="number" step="0.01" min="0" value="10000000.03">"#,
            None,
        ),
        // Far from the base, half a step is still off it.
        (
            r#"<input id="f" type="number" min="0" value="1000000000000000.5">"#,
            Some("Please enter a valid value. The two nearest valid values are 1000000000000000 and 1000000000000001."),
        ),
        // A quarter step too, while a whole step at that size is on it.
        (
            r#"<input id="f" type="number" min="0" value="1000000000000000.25">"#,
            Some("Please enter a valid value. The two nearest valid values are 1000000000000000 and 1000000000000001."),
        ),
        (r#"<input id="f" type="number" min="0" value="1000000000000001">"#, None),
        // A decimal step at that size: the count comes out a quarter off, by rounding alone.
        (
            r#"<input id="f" type="number" min="0" step="0.1" value="200000000000000.2">"#,
            None,
        ),
        // The difference to 1 is 2^53 + 1, which a double rounds to 2^53: still a whole step.
        (
            r#"<input id="f" type="number" min="-9007199254740992" step="1" value="1">"#,
            None,
        ),
        (
            r#"<input id="f" type="number" min="-9007199254740992" step="1" value="0">"#,
            None,
        ),
        (
            r#"<input id="f" type="number" min="-9007199254740992" step="1" value="0.5">"#,
            Some("Please enter a valid value. The two nearest valid values are 0 and 1."),
        ),
        // Ten million steps of a 0.1 that is no double: its rounding adds up to more than the
        // value's own.
        (
            r#"<input id="f" type="number" min="-1000000" step="0.1" value="0.1">"#,
            None,
        ),
        // A quarter past a step value, there too: both operands are their decimals exactly, so
        // no rounding covers it.
        (
            r#"<input id="f" type="number" min="-9007199254740992" step="1" value="1.25">"#,
            Some("Please enter a valid value. The two nearest valid values are 1 and 2."),
        ),
        // Here it rounds up past the value, to 2^53 + 2: the neighbours are still the ones
        // around it.
        (
            r#"<input id="f" type="number" min="-9007199254740992" step="1" value="1.5">"#,
            Some("Please enter a valid value. The two nearest valid values are 1 and 2."),
        ),
        // A base so large that its own rounding is half a step: 0.25 is still off the step
        // values 0 and 0.5.
        (
            r#"<input id="f" type="number" min="-1125899906842624" step="0.5" value="0.25">"#,
            Some("Please enter a valid value. The two nearest valid values are 0 and 0.5."),
        ),
        // A bound with a `.` straight before its exponent (HTML 2.3.4.3).
        (r#"<input id="f" type="number" max="1.e1" value="5">"#, None),
        (
            r#"<input id="f" type="number" min="5.e3" value="10">"#,
            Some("Value must be greater than or equal to 5000."),
        ),
        // Shown values are ones that pass: a bound as it is, a step value rounded only while it
        // stays the same step.
        (
            r#"<input id="f" type="number" min="1.0000000000004" step="any" value="1">"#,
            Some("Value must be greater than or equal to 1.0000000000004."),
        ),
        (
            r#"<input id="f" type="number" min="1" step="0.0000000000001" value="1.00000000000005">"#,
            Some("Please enter a valid value. The two nearest valid values are 1 and 1.0000000000001."),
        ),
        // Off by less than a billionth of a step is still off.
        (
            r#"<input id="f" type="number" min="0" value="1.0000000001">"#,
            Some("Please enter a valid value. The two nearest valid values are 1 and 2."),
        ),
        // Rounded, the bound itself would be below the bound.
        (
            r#"<input id="f" type="number" min="1.0000000000000002" value="1.5">"#,
            Some("Please enter a valid value. The two nearest valid values are 1.0000000000000002 and 2."),
        ),
        // A step count too large for a double is no mismatch.
        (
            r#"<input id="f" type="number" min="-1e308" step="1e308" value="1e308">"#,
            None,
        ),
        (r#"<input id="f" type="number" min="0" step="1e-320" value="5">"#, None),
    ];
    for (html, want) in cases {
        let got = validate(html);
        assert_eq!(
            got,
            want.map_or_else(|| Ok("http://test.local/go".to_string()), invalid),
            "{html}"
        );
    }
}

/// The difference overflows, the count does not: 1.9 steps, between 0 and 1e308.
#[test]
fn a_step_mismatch_near_the_largest_double_names_both_neighbours() {
    assert_eq!(
        validate(r#"<input id="f" type="number" min="-1e308" step="1e308" value="9e307">"#),
        invalid(&format!(
            "Please enter a valid value. The two nearest valid values are 0 and {}.",
            1e308_f64
        ))
    );
}

#[test]
fn a_number_the_user_mistyped_is_bad_input() {
    let mut ctx = page(r#"<form action="/go"><input id="f" type="number" required><button id="go">go</button></form>"#);
    click(&mut ctx, "f");
    type_text(&mut ctx, "1e");
    assert_eq!(submit_via(&mut ctx, "go"), invalid("Please enter a number."));
    let mut ctx = page(r#"<form action="/go"><input id="f" type="number"><button id="go">go</button></form>"#);
    click(&mut ctx, "f");
    type_text(&mut ctx, "1e999");
    assert_eq!(submit_via(&mut ctx, "go"), invalid("Please enter a number."));
}

#[test]
fn dates_are_held_to_their_bounds() {
    assert_eq!(
        validate(r#"<input id="f" type="date" min="2024-02-01" value="2024-01-31">"#),
        invalid("Value must be 2024-02-01 or later.")
    );
    assert_eq!(
        validate(r#"<input id="f" type="month" max="2024-02" value="2024-03">"#),
        invalid("Value must be 2024-02 or earlier.")
    );
    assert_eq!(
        validate(r#"<input id="f" type="time" min="09:00" value="08:59">"#),
        invalid("Value must be 09:00 or later.")
    );
    assert!(validate(r#"<input id="f" type="date" min="2024-02-01" value="2024-02-01">"#).is_ok());
    assert_eq!(
        validate(r#"<input id="f" type="date" required>"#),
        invalid("Please fill out this field.")
    );
    // A bound that is not a date is no bound.
    assert!(validate(r#"<input id="f" type="date" min="soon" value="2024-01-01">"#).is_ok());
    // Moments, not strings: seconds or none, and years past 9999.
    for ok in [
        r#"<input id="f" type="time" min="09:00:00" value="09:00">"#,
        r#"<input id="f" type="time" max="09:00" value="09:00:00">"#,
        r#"<input id="f" type="datetime-local" min="2024-01-01T10:00:00" value="2024-01-01T10:00">"#,
        r#"<input id="f" type="date" min="2024-01-01" value="10000-01-01">"#,
        // A night shift: the range runs past midnight.
        r#"<input id="f" type="time" min="22:00" max="06:00" value="23:00">"#,
        r#"<input id="f" type="time" min="22:00" max="06:00" value="05:00">"#,
    ] {
        assert!(validate(ok).is_ok(), "{ok}");
    }
    assert_eq!(
        validate(r#"<input id="f" type="time" min="22:00" max="06:00" value="12:00">"#),
        invalid("Value must be 22:00 or later, or 06:00 or earlier.")
    );
    assert_eq!(
        validate(r#"<input id="f" type="time" min="09:00:30" value="09:00">"#),
        invalid("Value must be 09:00:30 or later.")
    );
}

#[test]
fn novalidate_and_formnovalidate_skip_the_constraints() {
    let mut ctx = page(r#"<form action="/go" novalidate><input id="f" required><button id="go">go</button></form>"#);
    assert_eq!(submit_via(&mut ctx, "go"), Ok("http://test.local/go".to_string()));
    let mut ctx = page(
        r#"<form action="/go"><input id="f" required><button id="go">go</button><button id="draft" formnovalidate>save</button></form>"#,
    );
    assert_eq!(submit_via(&mut ctx, "draft"), Ok("http://test.local/go".to_string()));
    assert_eq!(submit_via(&mut ctx, "go"), invalid("Please fill out this field."));
}

#[test]
fn barred_controls_are_not_validated() {
    for html in [
        r#"<input id="f" required disabled>"#,
        r#"<input id="f" required readonly>"#,
        r#"<input id="f" type="hidden" required>"#,
        r#"<textarea id="f" required readonly></textarea>"#,
        r#"<datalist><input id="f" required></datalist>"#,
        r#"<input id="f" type="range" required>"#,
        r#"<template><input id="f" required></template>"#,
        r#"<fieldset disabled><div><input id="f" required></div></fieldset>"#,
        r#"<fieldset disabled><legend>a</legend><legend><input id="f" required></legend></fieldset>"#,
    ] {
        assert!(validate(html).is_ok(), "{html}");
    }
    // The first legend of a disabled fieldset is not disabled by it.
    assert_eq!(
        validate(r#"<fieldset disabled><legend><input id="f" required></legend></fieldset>"#),
        invalid("Please fill out this field.")
    );
}

/// A form validates the controls it owns: one inside it that names another form is that
/// form's, and one outside it that names it is its own.
#[test]
fn a_form_validates_the_controls_it_owns() {
    let mut ctx = page(
        r#"<form id="o"></form><form id="fm" action="/go"><input id="f" form="o" required><button id="go">go</button></form>"#,
    );
    assert_eq!(submit_via(&mut ctx, "go"), Ok("http://test.local/go".to_string()));
    let mut ctx =
        page(r#"<input id="f" form="fm" required><form id="fm" action="/go"><button id="go">go</button></form>"#);
    assert_eq!(submit_via(&mut ctx, "go"), invalid("Please fill out this field."));
}

#[test]
fn the_first_invalid_control_in_tree_order_is_reported() {
    let mut ctx = page(
        r#"<form action="/go"><div><input id="first" type="email" value="x"></div><input id="second" required><button id="go">go</button></form>"#,
    );
    assert_eq!(
        submit_via(&mut ctx, "go"),
        Err(("first".to_string(), "Please enter an email address.".to_string()))
    );
}

/// An `<input type="textarea">` is a text field of an unknown type, held to its `pattern`, and
/// the user can type into it to put that right.
#[test]
fn an_input_of_type_textarea_is_a_text_field() {
    assert_eq!(
        validate(r#"<input id="f" type="textarea" pattern="[0-9]+" value="x">"#),
        invalid("Please match the requested format.")
    );
    let mut ctx = page(
        r#"<form action="/go"><input id="f" name="f" type="textarea" pattern="[0-9]+"><button id="go">go</button></form>"#,
    );
    click(&mut ctx, "f");
    type_text(&mut ctx, "12");
    assert_eq!(submit_via(&mut ctx, "go"), Ok("http://test.local/go?f=12".to_string()));
}

#[test]
fn dates_are_held_to_their_step() {
    let cases = [
        (
            r#"<input id="f" type="date" min="2024-01-01" step="2" value="2024-01-02">"#,
            Some("Please enter a valid value. The two nearest valid values are 2024-01-01 and 2024-01-03."),
        ),
        (
            r#"<input id="f" type="date" min="2024-01-01" step="2" value="2024-01-03">"#,
            None,
        ),
        // Without `min`, the step counts from the markup value.
        (r#"<input id="f" type="date" step="2" value="2024-01-02">"#, None),
        // A step that overflows in milliseconds: the base is still on it, the next day is not.
        (
            r#"<input id="f" type="date" min="2024-01-01" step="1e308" value="2024-01-01">"#,
            None,
        ),
        (
            r#"<input id="f" type="date" min="2024-01-01" step="1e308" value="2024-01-02">"#,
            Some("Please enter a valid value. The nearest valid value is 2024-01-01."),
        ),
        // A time steps a minute by default; `step` is in seconds.
        (
            r#"<input id="f" type="time" min="10:00" value="10:35:07">"#,
            Some("Please enter a valid value. The two nearest valid values are 10:35 and 10:36."),
        ),
        (
            r#"<input id="f" type="time" min="10:00" step="1" value="10:35:07">"#,
            None,
        ),
        (
            r#"<input id="f" type="time" min="10:00" step="any" value="10:35:07.5">"#,
            None,
        ),
        (
            r#"<input id="f" type="time" min="10:00" step="0.5" value="10:35:07.25">"#,
            Some("Please enter a valid value. The two nearest valid values are 10:35:07 and 10:35:07.500."),
        ),
        (
            r#"<input id="f" type="month" min="2024-01" step="3" value="2024-03">"#,
            Some("Please enter a valid value. The two nearest valid values are 2024-01 and 2024-04."),
        ),
        (
            r#"<input id="f" type="month" min="2024-11" step="2" value="2025-02">"#,
            Some("Please enter a valid value. The two nearest valid values are 2025-01 and 2025-03."),
        ),
        // 2020 has a week 53.
        (
            r#"<input id="f" type="week" min="2020-W53" step="2" value="2021-W01">"#,
            Some("Please enter a valid value. The two nearest valid values are 2020-W53 and 2021-W02."),
        ),
        (
            r#"<input id="f" type="week" min="2026-W01" max="2026-W02" step="2" value="2026-W02">"#,
            Some("Please enter a valid value. The nearest valid value is 2026-W01."),
        ),
        (
            r#"<input id="f" type="datetime-local" min="2024-02-28T00:00" step="3600" value="2024-02-29T10:30">"#,
            Some("Please enter a valid value. The two nearest valid values are 2024-02-29T10:00 and 2024-02-29T11:00."),
        ),
        // Only values the control can hold are named: no 24:00, nothing between days, weeks or
        // months.
        (
            r#"<input id="f" type="time" min="22:00" step="3600" value="23:30">"#,
            Some("Please enter a valid value. The nearest valid value is 23:00."),
        ),
        (
            r#"<input id="f" type="date" min="2024-01-01" step="1.5" value="2024-01-02">"#,
            Some("Please enter a valid value. The nearest valid value is 2024-01-01."),
        ),
        (
            r#"<input id="f" type="date" min="2024-01-01" step="2.5" value="2024-01-03">"#,
            Some("Please enter a valid value. The nearest valid value is 2024-01-01."),
        ),
        (
            r#"<input id="f" type="week" min="2024-W01" step="1.5" value="2024-W02">"#,
            Some("Please enter a valid value. The nearest valid value is 2024-W01."),
        ),
        (
            r#"<input id="f" type="month" min="2024-01" step="1.5" value="2024-02">"#,
            Some("Please enter a valid value. The nearest valid value is 2024-01."),
        ),
        (
            r#"<input id="f" type="date" min="2024-01-01" step="0.4" value="2024-01-02">"#,
            Some("Please enter a valid value."),
        ),
        // A range past midnight still has its step.
        (
            r#"<input id="f" type="time" min="22:00" max="02:00" step="3600" value="23:30">"#,
            Some("Please enter a valid value. The nearest valid value is 23:00."),
        ),
        (
            r#"<input id="f" type="time" min="22:00" max="02:00" step="3600" value="01:00">"#,
            None,
        ),
    ];
    for (html, want) in cases {
        let got = validate(html);
        assert_eq!(
            got,
            want.map_or_else(|| Ok("http://test.local/go".to_string()), invalid),
            "{html}"
        );
    }
}

/// A bound has to be a valid date string as written: unlike a value, it is not trimmed.
#[test]
fn a_date_bound_with_whitespace_is_no_bound() {
    assert!(validate(r#"<input id="f" type="date" min=" 2024-02-01" value="2024-01-31">"#).is_ok());
    assert!(validate(r#"<input id="f" type="time" max="09:00 " value="10:00">"#).is_ok());
    // Nor is a time with a `.` and no fraction a bound.
    assert!(validate(r#"<input id="f" type="time" min="09:00:30." value="09:00">"#).is_ok());
}

/// Only the latest submit counts: one that validation stopped leaves no submission behind, and
/// one that goes leaves no report.
#[test]
fn a_submit_replaces_what_an_earlier_one_left() {
    let mut ctx = page(
        r#"<form action="/go"><input id="f" name="f" required><button id="go">go</button><button id="draft" formnovalidate>save</button></form>"#,
    );
    click(&mut ctx, "go");
    click(&mut ctx, "f");
    type_text(&mut ctx, "x");
    assert_eq!(submit_via(&mut ctx, "go"), Ok("http://test.local/go?f=x".to_string()));
    let mut ctx = page(
        r#"<form action="/go"><input id="f" name="f" required><button id="go">go</button><button id="draft" formnovalidate>save</button></form>"#,
    );
    click(&mut ctx, "draft");
    assert_eq!(submit_via(&mut ctx, "go"), invalid("Please fill out this field."));
}

/// Enter submits through the form's first submit button in tree order, also one outside it that
/// names it with `form=`; one inside it that names another form is not its.
#[test]
fn enter_submits_through_a_button_the_form_owns() {
    let mut ctx = page(
        r#"<form id="fm" action="/go"><input id="f" name="f" required></form><button id="out" form="fm" formnovalidate formaction="/draft">save</button>"#,
    );
    click(&mut ctx, "f");
    key(&mut ctx, "Enter");
    assert_eq!(outcome(&mut ctx), Ok("http://test.local/draft?f=".to_string()));
    let mut ctx = page(
        r#"<form id="o"></form><form id="fm" action="/go"><input id="f" name="f" required><button id="other" form="o" formnovalidate>save</button></form>"#,
    );
    click(&mut ctx, "f");
    key(&mut ctx, "Enter");
    assert_eq!(outcome(&mut ctx), invalid("Please fill out this field."));
}

/// With no `min` and no markup value, a date steps from 1970-01-01 and a week from 1970-W01.
#[test]
fn a_picked_date_steps_from_the_default_base() {
    for (ty, picked, want) in [
        ("date", "1970-01-02", Some("1970-01-01 and 1970-01-03")),
        ("date", "1970-01-03", None),
        ("week", "1970-W02", Some("1970-W01 and 1970-W03")),
        ("week", "1970-W03", None),
    ] {
        let mut ctx = page(&format!(
            r#"<form action="/go"><input id="f" type="{ty}" step="2"><button id="go">go</button></form>"#
        ));
        click(&mut ctx, "f");
        assert!(ctx.run_on_page(move |page| page.set_picker_value(picked)));
        ctx.run_on_page(move |page| page.end_picker());
        let want = want.map_or_else(
            || Ok("http://test.local/go".to_string()),
            |values| {
                invalid(&format!(
                    "Please enter a valid value. The two nearest valid values are {values}."
                ))
            },
        );
        assert_eq!(submit_via(&mut ctx, "go"), want, "{ty} {picked}");
    }
}

/// The default button is the form's first submit button even when it is disabled, and then
/// Enter does nothing: neither a later button nor a disabled outside one submits.
#[test]
fn a_disabled_default_button_stops_enter() {
    for html in [
        r#"<form id="fm" action="/go"><input id="f" name="f"><input type="text" name="g"><button disabled formaction="/a">a</button><button formaction="/b">b</button></form>"#,
        r#"<fieldset disabled><button form="fm" formnovalidate formaction="/draft">save</button></fieldset><form id="fm" action="/go"><input id="f" name="f" required></form>"#,
    ] {
        let mut ctx = page(html);
        click(&mut ctx, "f");
        key(&mut ctx, "Enter");
        assert!(ctx.run_on_page(move |page| page.take_submission()).is_none(), "{html}");
        assert!(
            ctx.run_on_page(move |page| page.take_invalid_report()).is_none(),
            "{html}"
        );
    }
}

/// A `visibility: hidden` control has a box but takes no focus: the report goes to the next
/// invalid control the user can see.
#[test]
fn the_report_skips_an_invalid_control_that_is_hidden() {
    let mut ctx = page(
        r#"<form action="/go"><input id="h" required style="visibility:hidden"><input id="f" required><button id="go">go</button></form>"#,
    );
    assert_eq!(submit_via(&mut ctx, "go"), invalid("Please fill out this field."));
    assert_eq!(focused_id(&ctx).as_deref(), Some("f"));
}

/// The focus effect carries the focused control's border box where it shows: in viewport px,
/// with the place of its layer on the page, here moved by a transform.
#[test]
fn the_focus_bounds_are_where_the_control_shows() {
    use crate::fork_server::protocol::{Effect, InputEvent};
    let mut ctx = page(
        r#"<div style="margin:0;transform:translateY(40px)"><input id="f" style="display:block;margin:0;width:100px;height:20px"></div>"#,
    );
    let effects = ctx.run_on_page(move |page| {
        page.input(InputEvent::KeyDown {
            key: "Tab".into(),
            modifiers: 0,
        })
    });
    let bounds = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Focus { bounds, .. } => *bounds,
            _ => None,
        })
        .expect("the focus moved, with bounds");
    let b = border_box(&ctx, by_id(&ctx, "f"));
    assert_eq!(
        (bounds.x, bounds.y, bounds.width, bounds.height),
        (b.x, b.y + 40.0, b.width, b.height)
    );
}

/// Submit the form in `html` through the button with id `go` and return the request body.
fn posted_body(html: &str) -> Option<FormBody> {
    let mut ctx = page(html);
    click(&mut ctx, "go");
    ctx.run_on_page(move |page| page.take_submission())
        .unwrap_or_else(|| panic!("no submission"))
        .body
}

fn entries(pairs: &[(&str, &str)]) -> Option<FormBody> {
    Some(FormBody::Multipart(
        pairs.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect(),
    ))
}

/// `enctype="multipart/form-data"` keeps the data set as entries, in tree order, for the sender
/// to encode; a file input is still left out.
#[test]
fn a_multipart_form_posts_its_entries() {
    let body = posted_body(
        r#"<form action="/up" method="post" enctype="multipart/form-data">
             <input name="t" value="a b">
             <input name="c" type="checkbox" checked>
             <select name="s"><option>x</option><option selected>y</option></select>
             <textarea name="ta">line</textarea>
             <input name="f" type="file">
             <button id="go" name="btn" value="go">Go</button>
           </form>"#,
    );
    assert_eq!(
        body,
        entries(&[("t", "a b"), ("c", "on"), ("s", "y"), ("ta", "line"), ("btn", "go")])
    );
}

/// The enctype keyword is matched ASCII case-insensitively; a value that is no keyword is
/// urlencoded, and so is a form without one.
#[test]
fn the_enctype_picks_the_encoding() {
    let form = |enctype: &str| {
        posted_body(&format!(
            r#"<form action="/up" method="post" {enctype}><input name="a" value="1"><button id="go">go</button></form>"#
        ))
    };
    assert_eq!(form(r#"enctype="MULTIPART/Form-Data""#), entries(&[("a", "1")]));
    for urlencoded in [
        "",
        r#"enctype="multipart/mixed""#,
        r#"enctype="application/x-www-form-urlencoded""#,
    ] {
        assert_eq!(
            form(urlencoded),
            Some(FormBody::UrlEncoded("a=1".into())),
            "{urlencoded}"
        );
    }
}

/// The submitter's `formenctype` wins over the form's `enctype`, either way.
#[test]
fn formenctype_overrides_the_forms_enctype() {
    assert_eq!(
        posted_body(
            r#"<form action="/up" method="post"><input name="a" value="1"><button id="go" formenctype="multipart/form-data">go</button></form>"#
        ),
        entries(&[("a", "1")])
    );
    assert_eq!(
        posted_body(
            r#"<form action="/up" method="post" enctype="multipart/form-data"><input name="a" value="1"><button id="go" formenctype="application/x-www-form-urlencoded">go</button></form>"#
        ),
        Some(FormBody::UrlEncoded("a=1".into()))
    );
    // A formenctype that is there but names no encoding is urlencoded, not the form's.
    for value in ["bogus", ""] {
        assert_eq!(
            posted_body(&format!(
                r#"<form action="/up" method="post" enctype="multipart/form-data"><input name="a" value="1"><button id="go" formenctype="{value}">go</button></form>"#
            )),
            Some(FormBody::UrlEncoded("a=1".into())),
            "formenctype={value:?}"
        );
    }
}

/// A GET puts the data in the URL whatever the enctype.
#[test]
fn a_get_ignores_the_enctype() {
    let mut ctx = page(
        r#"<form action="/s" enctype="multipart/form-data"><input name="q" value="x y"><button id="go">go</button></form>"#,
    );
    click(&mut ctx, "go");
    let sub = ctx
        .run_on_page(move |page| page.take_submission())
        .unwrap_or_else(|| panic!("no submission"));
    assert_eq!((sub.url.as_str(), sub.body), ("http://test.local/s?q=x+y", None));
}

// ── events in, effects out ───────────────────────────────────────────────────

use crate::fork_server::protocol::{Effect, InputEvent};

/// What the tab worker sends for a key press, and what the page asked for after it.
fn press_key(ctx: &mut Ctx, key: &str, modifiers: crate::engine::events::Modifiers) -> Vec<Effect> {
    ctx.input(InputEvent::KeyDown {
        key: key.into(),
        modifiers: modifiers.bits(),
    });
    render(ctx);
    effects(ctx)
}

/// A left press at the centre of `id`, after the pointer moved there, as the tab worker sends
/// it; what came back.
fn press(ctx: &mut Ctx, id: &str) -> (Option<InputTaken>, Vec<Effect>) {
    let (x, y) = center(ctx, by_id(ctx, id));
    ctx.update_hover(x, y);
    let taken = ctx.input(InputEvent::PointerDown {
        x,
        y,
        button: crate::engine::events::MouseButton::Left,
    });
    ctx.input(InputEvent::PointerUp {
        x,
        y,
        button: crate::engine::events::MouseButton::Left,
    });
    render(ctx);
    (taken, effects(ctx))
}

/// What the events sent so far asked of the tab, once the document half has answered them.
fn effects(ctx: &mut Ctx) -> Vec<Effect> {
    ctx.wait_page();
    ctx.take_input_effects().into_iter().map(|(_, effect)| effect).collect()
}

fn navigations(effects: &[Effect]) -> Vec<(String, bool)> {
    effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Navigate { url, post, .. } => Some((url.clone(), *post)),
            _ => None,
        })
        .collect()
}

/// A press on a checkbox toggles it where the document is, and says the focus moved.
#[test]
fn a_press_toggles_here_and_reports_the_focus() {
    let mut ctx = page(r#"<input type="checkbox" id="c" style="width:40px;height:40px">"#);
    let (taken, effects) = press(&mut ctx, "c");
    assert_eq!(taken, Some(InputTaken::Posted));
    assert!(is_checked(&ctx, by_id(&ctx, "c")));
    assert!(
        effects.iter().any(|effect| matches!(
            effect,
            Effect::Focus {
                focused: true,
                editable: false,
                bounds: Some(_)
            }
        )),
        "{effects:?}"
    );
    assert!(navigations(&effects).is_empty());
}

/// A press on a link asks the tab to follow it, as written: the tab resolves it against the
/// page it navigates from.
#[test]
fn a_press_on_a_link_asks_to_follow_it() {
    let mut ctx = page(r#"<a id="l" href="/next" style="display:block;width:80px;height:30px">next</a>"#);
    let (_, effects) = press(&mut ctx, "l");
    assert_eq!(navigations(&effects), [("/next".to_string(), false)]);
}

/// Enter in a form's text field submits it: a navigation the tab judges and follows.
#[test]
fn enter_submits_as_a_navigation() {
    use crate::engine::events::Modifiers;
    let mut ctx = page(r#"<form action="/search"><input id="q" name="q"></form>"#);
    press(&mut ctx, "q");
    ctx.input(InputEvent::Text { text: "hi".into() });
    let effects = press_key(&mut ctx, "Enter", Modifiers::empty());
    let navigations = navigations(&effects);
    assert_eq!(navigations.len(), 1, "{effects:?}");
    assert!(navigations[0].0.ends_with("/search?q=hi"), "{navigations:?}");
}

/// A page-scrolling key comes back to scroll the page only when nothing on it took the key and
/// nothing editable is focused.
#[test]
fn a_scroll_key_the_page_does_not_take_comes_back() {
    use crate::engine::events::Modifiers;
    let not_taken = |effects: &[Effect]| effects.iter().any(|e| matches!(e, Effect::KeyNotTaken));
    let mut ctx = page(
        r#"<input type="checkbox" id="c" style="width:40px;height:40px">
           <textarea id="t" rows="3"></textarea>"#,
    );
    assert!(not_taken(&press_key(&mut ctx, "ArrowDown", Modifiers::empty())));
    assert!(not_taken(&press_key(&mut ctx, " ", Modifiers::SHIFT)));
    assert!(!not_taken(&press_key(&mut ctx, "a", Modifiers::empty())));
    // Space toggles a focused checkbox; an arrow on it scrolls.
    press(&mut ctx, "c");
    assert!(!not_taken(&press_key(&mut ctx, " ", Modifiers::empty())));
    assert!(!is_checked(&ctx, by_id(&ctx, "c")));
    assert!(not_taken(&press_key(&mut ctx, "ArrowDown", Modifiers::empty())));
    // A textarea keeps its keys.
    press(&mut ctx, "t");
    assert!(!not_taken(&press_key(&mut ctx, "ArrowDown", Modifiers::empty())));
    assert!(!not_taken(&press_key(&mut ctx, "End", Modifiers::empty())));
}

/// Copy and paste chords in a text field come back as clipboard effects, each with the chord
/// that asked for it.
#[test]
fn clipboard_chords_come_back_with_their_chord() {
    use crate::engine::events::Modifiers;
    let mut ctx = page(r#"<input id="q" value="abc">"#);
    press(&mut ctx, "q");
    press_key(&mut ctx, "a", Modifiers::CONTROL);
    ctx.input(InputEvent::KeyDown {
        key: "c".into(),
        modifiers: Modifiers::CONTROL.bits(),
    });
    ctx.wait_page();
    let copied = ctx.take_input_effects();
    assert!(
        copied
            .iter()
            .any(|(provenance, effect)| provenance.chord == ClipboardChord::Copy
                && matches!(effect, Effect::ClipboardWrite { text } if text == "abc")),
        "{copied:?}"
    );
    let pasted = press_key(&mut ctx, "v", Modifiers::CONTROL);
    assert!(pasted.iter().any(|e| matches!(e, Effect::PasteRequested)), "{pasted:?}");
}

/// A tab with no document parsed here has nothing to take input with.
#[test]
fn no_document_here_takes_no_input() {
    let mut ctx: Ctx = BrowsingContext::new(settings_store::default_config());
    assert_eq!(ctx.input(InputEvent::Text { text: "x".into() }), None);
    assert!(ctx.take_input_effects().is_empty());
}

/// Every effect the document half answers an event with is one the tab believes from that
/// event: nothing it says is refused and logged as a page gone wrong.
#[test]
fn every_effect_is_believed_from_its_event() {
    use crate::engine::events::{Modifiers, MouseButton};
    let mut ctx = page(
        r#"<input type="checkbox" id="c" style="width:40px;height:40px">
           <input id="q" value="abc"><input type="color" id="k">"#,
    );
    let (x, y) = center(&ctx, by_id(&ctx, "c"));
    let key = |key: &str, modifiers: Modifiers| InputEvent::KeyDown {
        key: key.into(),
        modifiers: modifiers.bits(),
    };
    let (kx, ky) = center(&ctx, by_id(&ctx, "k"));
    let events = [
        InputEvent::PointerMove { x, y },
        InputEvent::PointerDown {
            x,
            y,
            button: MouseButton::Left,
        },
        InputEvent::PointerUp {
            x,
            y,
            button: MouseButton::Left,
        },
        InputEvent::Wheel { x, y, delta_y: 120.0 },
        key("ArrowDown", Modifiers::empty()),
        key("Tab", Modifiers::empty()),
        InputEvent::Text { text: "x".into() },
        key("a", Modifiers::CONTROL),
        key("c", Modifiers::CONTROL),
        key("v", Modifiers::CONTROL),
        InputEvent::KeyUp {
            key: "v".into(),
            modifiers: 0,
        },
        InputEvent::PointerDown {
            x: kx,
            y: ky,
            button: MouseButton::Left,
        },
        InputEvent::PickerChanged {
            value: "#ff0000".into(),
        },
        InputEvent::PickerClosed,
        InputEvent::Blur,
    ];
    let url = url::Url::parse("http://test.local/page.html").unwrap_or_else(|_| unreachable!());
    let mut seen = std::collections::BTreeSet::new();
    for event in events {
        let name = format!("{event:?}");
        ctx.input(event);
        render(&mut ctx);
        for (provenance, effect) in ctx.take_input_effects() {
            let kind = format!("{effect:?}");
            seen.insert(kind.split([' ', '{']).next().unwrap_or_default().to_owned());
            let judged = crate::engine::tab::remote_effects::action_for(effect.clone(), provenance, Some(&url), None);
            assert!(judged.is_ok(), "{name}: {effect:?} refused: {judged:?}");
        }
    }
    // Each kind the events ask for came back, so none of them passes by being left out.
    for kind in [
        "Focus",
        "Cursor",
        "KeyNotTaken",
        "ClipboardWrite",
        "PasteRequested",
        "Picker",
    ] {
        assert!(seen.contains(kind), "no {kind} in {seen:?}");
    }
}

/// A press that focuses and asks for a picker says the focus moved first, as the press moved
/// it before it activated the control.
#[test]
fn the_focus_comes_before_what_the_press_asked_for() {
    let mut ctx = page(r#"<input type="color" id="k" style="width:40px;height:40px">"#);
    let (_, effects) = press(&mut ctx, "k");
    assert!(
        matches!(effects.first(), Some(Effect::Focus { focused: true, .. })),
        "{effects:?}"
    );
    assert!(
        effects.iter().any(|e| matches!(e, Effect::Picker { .. })),
        "{effects:?}"
    );
}

/// An event says whether it changed the page, not whether something was pending before it: a
/// move over nothing on a page with a frame owed changes nothing.
#[test]
fn an_event_reports_its_own_change() {
    let mut ctx = page(r#"<input type="checkbox" id="c" style="width:40px;height:40px">"#);
    ctx.run_on_page(move |page| page.invalidate_render());
    assert!(!changed_by(&mut ctx, InputEvent::PointerMove { x: 700.0, y: 500.0 }));
    render(&mut ctx);
    let (x, y) = center(&ctx, by_id(&ctx, "c"));
    assert!(changed_by(
        &mut ctx,
        InputEvent::PointerDown {
            x,
            y,
            button: crate::engine::events::MouseButton::Left,
        }
    ));
}

/// Send `event` as the tab worker does and wait for the answer: whether the event changed the
/// page, which the document half says with a repaint.
fn changed_by(ctx: &mut Ctx, event: InputEvent) -> bool {
    ctx.take_page_notes();
    assert_eq!(ctx.input(event), Some(InputTaken::Posted));
    ctx.wait_page();
    ctx.take_page_notes().dirty
}

/// A press that changes the page says so also with a whole new render owed already.
#[test]
fn a_change_is_reported_with_a_rebuild_owed() {
    let mut ctx = page(r#"<input type="checkbox" id="c" style="width:40px;height:40px">"#);
    let (x, y) = center(&ctx, by_id(&ctx, "c"));
    ctx.run_on_page(move |page| page.damage.rebuild());
    assert!(changed_by(
        &mut ctx,
        InputEvent::PointerDown {
            x,
            y,
            button: crate::engine::events::MouseButton::Left,
        }
    ));
    assert!(is_checked(&ctx, by_id(&ctx, "c")));
}

/// A range slider dragged through events: the press holds the pointer, a move takes the value
/// along, the release lets go.
#[test]
fn a_drag_through_events_holds_and_releases_the_pointer() {
    use crate::engine::events::MouseButton;
    let mut ctx = page(r#"<input type="range" id="r" min="0" max="100" value="50" style="width:200px">"#);
    let b = border_box(&ctx, by_id(&ctx, "r"));
    let y = b.y + b.height / 2.0;
    let capture = |effects: &[Effect]| {
        effects.iter().find_map(|e| match e {
            Effect::Capture { pointer } => Some(*pointer),
            _ => None,
        })
    };
    ctx.update_hover(b.x + b.width / 2.0, y);
    ctx.input(InputEvent::PointerDown {
        x: b.x + b.width / 2.0,
        y,
        button: MouseButton::Left,
    });
    assert_eq!(capture(&effects(&mut ctx)), Some(true));
    ctx.input(InputEvent::PointerMove {
        x: b.x + b.width - 1.0,
        y,
    });
    render(&mut ctx);
    assert_eq!(value(&ctx, "r"), "100");
    ctx.input(InputEvent::PointerUp {
        x: b.x + b.width - 1.0,
        y,
        button: MouseButton::Left,
    });
    assert_eq!(capture(&effects(&mut ctx)), Some(false));
}

/// The window losing focus blurs the page: the focus goes and the tab hears of it.
#[test]
fn blur_drops_the_focus() {
    let mut ctx = page(r#"<input id="q">"#);
    press(&mut ctx, "q");
    assert_eq!(focused_id(&ctx).as_deref(), Some("q"));
    ctx.input(InputEvent::Blur);
    let effects = effects(&mut ctx);
    assert_eq!(focused_id(&ctx), None);
    assert!(
        matches!(effects.first(), Some(Effect::Focus { focused: false, .. })),
        "{effects:?}"
    );
}

// ── hit regions ──────────────────────────────────────────────────────────────

/// A page with a box of every kind a hit test treats apart: rotated, clipped, fixed, sticky,
/// hidden, generated content, a collapsed-border table, plain text and a tall page to scroll.
const HIT_KINDS: &str = r#"<style>
  #r { display: inline-block; width: 120px; height: 40px; transform: rotate(30deg); background: red }
  #c { width: 100px; height: 40px; overflow: hidden } #c div { width: 300px; height: 80px }
  #f { position: fixed; left: 600px; top: 10px; width: 80px; height: 30px }
  #s { position: sticky; top: 0; height: 20px }
  #h { visibility: hidden; width: 200px; height: 30px }
  #p::before { content: "before"; display: inline-block; width: 60px }
  table { border-collapse: collapse } td { border: 4px solid black; width: 50px; height: 20px }
</style>
<div id="s">sticky</div>
<a id="r" href="/rotated">rot</a>
<div id="c"><div><a href="/clipped">clipped link</a></div></div>
<a id="f" href="/fixed">fixed</a>
<div id="h"><a href="/hidden">hidden</a></div>
<a id="p" href="/pseudo">p</a>
<table><tr><td>1</td><td><input id="i"></td></tr></table>
<p id="t">plain text <img id="m" src="/m.png" width="20" height="20"></p>
<div style="height: 2000px"></div>"#;

/// The regions hit what the layer list hits, point for point, scrolled or not.
#[test]
fn the_regions_hit_what_the_layer_list_hits() {
    let mut ctx = page(HIT_KINDS);
    for scroll in [0.0, 37.0, 300.0] {
        ctx.set_scroll(0.0, scroll);
        render(&mut ctx);
        let regions = ctx.peek(DocumentState::hit_regions).expect("laid out");
        let layer_list = layer_list(&ctx);
        let mut hits = 0;
        for y in (0..600).step_by(3) {
            for x in (0..800).step_by(5) {
                let (x, y) = (f64::from(x), f64::from(y));
                let want = layer_list.find_element_at(x, y, 0.0, scroll);
                let got = regions.at(x, y, (0.0, scroll)).map(|r| r.target.element);
                assert_eq!(got, want, "({x}, {y}) at scroll {scroll}");
                hits += usize::from(want.is_some());
            }
        }
        assert!(hits > 100, "the scan hit something: {hits}");
    }
}

/// A context menu's hit test answers from the regions as the DOM walk did: a rotated link, a
/// fixed one, text, an image, a field; a hidden box and the clipped part of one are not hit.
#[test]
fn a_hit_test_reads_the_regions() {
    let mut ctx = page(HIT_KINDS);
    render(&mut ctx);
    let base = url::Url::parse("http://test.local/page.html").ok();
    let at = |ctx: &Ctx, id: &str| {
        let (x, y) = center(ctx, by_id(ctx, id));
        ctx.hit_test(x, y, base.as_ref())
    };
    let rotated = at(&ctx, "r");
    assert_eq!(rotated.link_url.as_deref(), Some("http://test.local/rotated"));
    let t = border_box(&ctx, by_id(&ctx, "t"));
    let text = ctx.hit_test(t.x + 5.0, t.y + t.height / 2.0, base.as_ref());
    assert_eq!(text.text.as_deref(), Some("plain text"));
    let fixed = at(&ctx, "f");
    assert_eq!(fixed.link_url.as_deref(), Some("http://test.local/fixed"));
    assert!(at(&ctx, "i").is_editable);
    assert_eq!(at(&ctx, "m").image_url.as_deref(), Some("http://test.local/m.png"));
    // Inside the hidden box's area only what is under it can be hit.
    assert_eq!(at(&ctx, "h").link_url, None);
    // Past the clip, the clipped link is not there.
    let c = border_box(&ctx, by_id(&ctx, "c"));
    let past = ctx.hit_test(c.x + c.width + 50.0, c.y + 10.0, base.as_ref());
    assert_eq!(past.link_url, None);
}

/// The hover hits through the regions: a generated box hovers its element and shows its link.
#[test]
fn a_hover_on_generated_content_hovers_its_element() {
    let mut ctx = page(HIT_KINDS);
    render(&mut ctx);
    let p = by_id(&ctx, "p");
    let b = border_box(&ctx, p);
    let (_, _, link) = ctx.update_hover(b.x + 5.0, b.y + b.height / 2.0);
    assert_eq!(link.as_deref(), Some("/pseudo"));
    assert_eq!(ctx.peek(move |page| page.hover_leaf), Some(p));
}

/// Move the pointer to `(x, y)` as [`BrowsingContext::update_hover`] does and wait for the
/// document half's answer: whether the page needs a repaint, whether the link changed, the link.
fn hover(ctx: &mut Ctx, x: f64, y: f64) -> (bool, bool, Option<String>) {
    ctx.take_page_notes();
    let (_, url_changed, link) = ctx.update_hover(x, y);
    ctx.wait_page();
    (ctx.take_page_notes().dirty, url_changed, link)
}

/// In quirks mode `.FOO:hover` and `#T:hover` match an element whose class is `foo` or whose id
/// is `t`, so hovering it restyles it; in no-quirks mode they match nothing, and the hover leaves
/// it alone.
#[test]
fn a_hover_rule_that_differs_in_case_restyles_in_quirks_mode() {
    for (rule, attributes) in [(".FOO:hover", "id=t class='x foo'"), ("#T:hover", "id=t")] {
        let body = format!("<style>{rule} {{ color: red }}</style><div {attributes}>hover me</div>");
        let mut ctx = quirks_page(&body);
        let (x, y) = center(&ctx, by_id(&ctx, "t"));
        let (repaint, _, _) = hover(&mut ctx, x, y);
        assert!(repaint, "{rule} restyles in quirks mode");

        let mut ctx = page(&body);
        let (x, y) = center(&ctx, by_id(&ctx, "t"));
        let (repaint, _, _) = hover(&mut ctx, x, y);
        assert!(!repaint, "{rule} matches nothing in no-quirks mode");
    }
}

/// The tab half answers hover and hit tests from the frame it was handed: with the document
/// half's render gone, a link, its referrer policy, the cursor over text and a field, and a
/// context menu's hit test are what that frame shows.
#[test]
fn the_hover_and_hit_tests_are_answered_from_the_frame() {
    let mut ctx = page(
        r#"<a id="l" href="/l" referrerpolicy="no-referrer" style="display:block;height:30px">link</a>
           <p id="t" style="height:30px">plain text</p>
           <input id="i">"#,
    );
    render(&mut ctx);
    let base = url::Url::parse("http://test.local/page.html").ok();
    let link = center(&ctx, by_id(&ctx, "l"));
    let t = border_box(&ctx, by_id(&ctx, "t"));
    let text = (t.x + 5.0, t.y + t.height / 2.0);
    let field = center(&ctx, by_id(&ctx, "i"));
    ctx.run_on_page(move |page| page.pipeline_cache = None);
    ctx.run_on_page(move |page| page.scene_cache = None);

    let (_, url_changed, url) = ctx.update_hover(link.0, link.1);
    assert!(url_changed);
    assert_eq!(url.as_deref(), Some("/l"));
    assert_eq!(
        ctx.hover_link(),
        Some(("/l".to_string(), Some(gosub_sonar::ReferrerPolicy::NoReferrer)))
    );
    assert_eq!(ctx.hover_cursor(), CursorShape::Pointer);
    assert_eq!(
        ctx.peek(|page| page.hover_link_url.clone()).as_deref(),
        Some("/l"),
        "the input layer's link"
    );
    ctx.update_hover(text.0, text.1);
    assert_eq!(ctx.hover_cursor(), CursorShape::Text);
    assert_eq!(ctx.hover_link(), None);
    ctx.update_hover(field.0, field.1);
    assert_eq!(ctx.hover_cursor(), CursorShape::Text);

    assert_eq!(
        ctx.hit_test(link.0, link.1, base.as_ref()).link_url.as_deref(),
        Some("http://test.local/l")
    );
    assert_eq!(
        ctx.hit_test(text.0, text.1, base.as_ref()).text.as_deref(),
        Some("plain text")
    );
    assert!(ctx.hit_test(field.0, field.1, base.as_ref()).is_editable);
}

/// What a hover does: text no `:hover` rule targets records no damage, the same point twice
/// does nothing, a link a rule targets is a paint-only repaint, a scroll under a still pointer
/// hits again, and the pointer leaving the page takes link and cursor with it.
#[test]
fn a_hover_repaints_only_what_a_hover_rule_targets() {
    let mut ctx = page(
        r#"<style>#h:hover { color: red }</style>
           <a id="h" href="/h" style="display:block;height:40px">h</a>
           <div id="n" style="height:40px">n</div>
           <div style="height:2000px"></div>"#,
    );
    render(&mut ctx);
    let n = center(&ctx, by_id(&ctx, "n"));
    let h = center(&ctx, by_id(&ctx, "h"));
    assert_eq!(hover(&mut ctx, n.0, n.1), (false, false, None));
    assert!(ctx.peek(move |page| page.damage.is_none()), "no :hover rule on #n");
    assert_eq!(ctx.hover_cursor(), CursorShape::Default);
    assert_eq!(hover(&mut ctx, n.0, n.1), (false, false, None));
    assert_eq!(hover(&mut ctx, h.0, h.1), (true, true, Some("/h".to_string())));
    assert_eq!(ctx.peek(move |page| page.damage.level()), DamageLevel::Paint);
    render(&mut ctx);
    ctx.set_scroll(0.0, n.1 - h.1);
    assert_eq!(hover(&mut ctx, h.0, h.1), (true, true, None));
    ctx.set_scroll(0.0, 0.0);
    render(&mut ctx);
    assert_eq!(hover(&mut ctx, h.0, h.1), (true, true, Some("/h".to_string())));
    render(&mut ctx);
    assert_eq!(hover(&mut ctx, -5.0, -5.0), (true, true, None));
    assert_eq!(ctx.hover_link(), None);
    assert_eq!(ctx.hover_cursor(), CursorShape::Default);
}

/// Regions are made once per layout, not per hit test, and a hover's paint-only repaint keeps
/// them.
#[test]
fn the_regions_are_kept_until_the_next_layout() {
    let mut ctx = page(&format!("<style>a:hover {{ color: red }}</style>{HIT_KINDS}"));
    render(&mut ctx);
    let first = ctx.peek(DocumentState::hit_regions).expect("laid out").list;
    let again = ctx.peek(DocumentState::hit_regions).expect("laid out").list;
    assert!(Arc::ptr_eq(&first, &again));
    let (x, y) = center(&ctx, by_id(&ctx, "p"));
    let (repaint, _, _) = hover(&mut ctx, x, y);
    assert!(repaint, "the hover restyles the link");
    render(&mut ctx);
    let hovered = ctx.peek(DocumentState::hit_regions).expect("laid out").list;
    assert!(Arc::ptr_eq(&first, &hovered), "a repaint, the same regions");
    ctx.set_viewport(Viewport {
        x: 0,
        y: 0,
        width: 700,
        height: 600,
    });
    render(&mut ctx);
    let after = ctx.peek(DocumentState::hit_regions).expect("laid out").list;
    assert!(!Arc::ptr_eq(&first, &after), "a new layout, new regions");
}

/// A box a hover hides is not hit once the repaint has drawn it hidden: the point falls through
/// to the box under it, for a context menu and for the hover.
#[test]
fn a_box_a_hover_hides_is_not_hit() {
    let mut ctx = page(
        r#"<style>#m:hover { visibility: hidden }</style>
           <div style="position:relative;width:200px;height:50px">
             <a id="under" href="/under" style="display:block;width:200px;height:50px">u</a>
             <a id="m" href="/over" style="position:absolute;left:0;top:0;display:block;width:200px;height:50px">m</a></div>"#,
    );
    let base = url::Url::parse("http://test.local/page.html").ok();
    let (x, y) = center(&ctx, by_id(&ctx, "m"));
    assert_eq!(
        ctx.hit_test(x, y, base.as_ref()).link_url.as_deref(),
        Some("http://test.local/over")
    );
    ctx.update_hover(x, y);
    render(&mut ctx);
    assert_eq!(
        ctx.hit_test(x, y, base.as_ref()).link_url.as_deref(),
        Some("http://test.local/under")
    );
    let (x, y) = (x + 1.0, y);
    let (_, _, link) = ctx.update_hover(x, y);
    assert_eq!(link.as_deref(), Some("/under"));
}

/// Whatever a hover hides or shows on the same layer list - the box itself, through a parent's
/// inherited `visibility`, through a custom property, a generated box, a box under the pointer
/// or elsewhere - the regions hit what the layer list hits after the repaint.
#[test]
fn the_regions_follow_a_hover_that_hides_or_shows() {
    let mut ctx = page(
        r#"<style>
             a, div { display: block; width: 300px; height: 20px }
             #own:hover { visibility: hidden }
             #parent:hover { visibility: hidden }
             #var { --v: visible } #var:hover { --v: hidden } #var a { visibility: var(--v) }
             #gen::before { content: "g"; display: inline-block; width: 40px } #gen:hover::before { visibility: hidden }
             #far:hover ~ #shown a { visibility: visible } #shown a { visibility: hidden }
           </style>
           <a id="own" href="/own">own</a>
           <div id="parent"><a href="/child">child</a></div>
           <div id="var"><a href="/var">var</a></div>
           <a id="gen" href="/gen">gen</a>
           <a id="far" href="/far">far</a>
           <div id="shown"><a href="/shown">shown</a></div>"#,
    );
    render(&mut ctx);
    for id in ["own", "parent", "var", "gen", "far"] {
        let (x, y) = center(&ctx, by_id(&ctx, id));
        ctx.update_hover(x, y);
        render(&mut ctx);
        assert_regions_hit_what_the_list_hits(&ctx, (400, 200), id);
    }
}

/// Scan the top left `width` x `height` of the page: the regions hit what the layer list hits.
fn assert_regions_hit_what_the_list_hits(ctx: &Ctx, (width, height): (u16, u16), hovering: &str) {
    let regions = ctx.peek(DocumentState::hit_regions).expect("laid out");
    let layer_list = layer_list(ctx);
    for y in (0..height).step_by(2) {
        for x in (0..width).step_by(7) {
            let (x, y) = (f64::from(x), f64::from(y));
            let want = layer_list.find_element_at(x, y, 0.0, 0.0);
            let got = regions.at(x, y, (0.0, 0.0)).map(|r| r.target.element);
            assert_eq!(got, want, "({x}, {y}) hovering #{hovering}");
        }
    }
}

/// A hover that restyles more nodes than the adapter lists one by one (a custom property over
/// thousands of links): every region's visibility is read again, on the same layer list.
#[test]
fn the_regions_follow_a_hover_that_restyles_thousands_of_nodes() {
    let links: String = (0..1500).map(|i| format!("<a href=\"/{i}\">{i}</a> ")).collect();
    let mut ctx = page(&format!(
        r#"<style>
             #w {{ --v: visible }} #w:hover {{ --v: hidden }} #w a {{ visibility: var(--v) }}
             #h {{ display: block; height: 20px }}
           </style>
           <div id="h">h</div><div id="w">{links}</div>"#
    ));
    render(&mut ctx);
    let first = layer_list(&ctx);
    let (x, y) = center(&ctx, by_id(&ctx, "w"));
    ctx.update_hover(x, y);
    render(&mut ctx);
    let after = layer_list(&ctx);
    assert!(Arc::ptr_eq(&first, &after), "a paint-only repaint keeps the layer list");
    assert_regions_hit_what_the_list_hits(&ctx, (800, 80), "w");
}

/// A hover that hides a box with anonymous table boxes in it: the anonymous boxes' styles go
/// with it, and their regions follow (the border spacing is where only they are hit).
#[test]
fn the_regions_follow_a_hover_over_anonymous_table_boxes() {
    let mut ctx = page(
        r#"<style>
             #q { width: 300px; height: 20px; border-spacing: 10px }
             #q:hover { visibility: hidden }
             #q span { display: table-cell }
           </style>
           <div id="q"><span>a</span><span>b</span></div>"#,
    );
    render(&mut ctx);
    let (x, y) = center(&ctx, by_id(&ctx, "q"));
    ctx.update_hover(x, y);
    render(&mut ctx);
    assert_regions_hit_what_the_list_hits(&ctx, (400, 200), "q");
}

/// A hover that hides a node laid out into several boxes (an inline element broken over
/// lines): each of its regions follows.
#[test]
fn the_regions_follow_a_hover_that_hides_a_node_with_several_boxes() {
    let mut ctx = page(r#"<style>#s:hover { visibility: hidden }</style><span id="s">before<br>next line</span>"#);
    let (x, y) = center(&ctx, by_id(&ctx, "s"));
    ctx.update_hover(x, y);
    render(&mut ctx);
    assert_regions_hit_what_the_list_hits(&ctx, (400, 200), "s");
}

/// Before the first render there is no frame: a hit test hits nothing and a hover hovers
/// nothing.
#[test]
fn nothing_is_hit_before_the_first_render() {
    let mut ctx = unrendered_page_at(
        "http://test.local/page.html",
        r#"<a href="/l" style="display:block;height:600px">l</a>"#,
    );
    let base = url::Url::parse("http://test.local/page.html").ok();
    let hit = ctx.hit_test(30.0, 30.0, base.as_ref());
    assert_eq!(hit.link_url, None);
    assert_eq!(hit.text, None);
    assert_eq!(ctx.update_hover(30.0, 30.0), (false, false, None));
    assert_eq!(ctx.hover_link(), None);
    render(&mut ctx);
    assert_eq!(
        ctx.hit_test(30.0, 30.0, base.as_ref()).link_url.as_deref(),
        Some("http://test.local/l"),
        "the same point after the render"
    );
}

// ── what the tab half answers without the document half ─────────────────────

/// Focus, editability, the layout viewport and whether the page needs a render come from what
/// the document half said of itself in the last answer applied: a change shows only once the
/// answer that brings it is.
#[test]
fn the_tab_half_answers_from_what_the_document_half_said_last() {
    let mut ctx = page(r#"<input id="f">"#);
    click(&mut ctx, "f");
    let field = by_id(&ctx, "f");
    assert_eq!(ctx.focused_node(), Some(field));
    assert!(ctx.focused_editable());
    assert!(!ctx.page_needs_render());
    assert_eq!(ctx.viewport().width, 800);

    ctx.page_do(move |page| page.set_focus(None, false));
    ctx.page_do(move |page| page.set_viewport(Viewport::new(0, 0, 640, 480)));
    assert_eq!(ctx.focused_node(), Some(field), "not answered yet");
    assert!(ctx.focused_editable());
    assert!(!ctx.page_needs_render());
    assert_eq!(ctx.viewport().width, 800);

    ctx.wait_page();
    assert_eq!(ctx.focused_node(), None);
    assert!(!ctx.focused_editable());
    assert!(ctx.page_needs_render());
    assert_eq!(ctx.viewport().width, 640);
}

/// A textarea resize is in progress for the tab half from the press on its grip until the
/// drag ends.
#[test]
fn a_textarea_resize_is_seen_from_the_press_to_the_end_of_the_drag() {
    let mut ctx = page(r#"<textarea id="ta" rows="3" cols="20">x</textarea>"#);
    let b = border_box(&ctx, by_id(&ctx, "ta"));
    let (gx, gy) = (b.x + b.width - 4.0, b.y + b.height - 4.0);
    assert!(!ctx.is_resizing());
    ctx.run_on_page(move |page| page.activate_at(gx, gy));
    assert!(ctx.is_resizing());
    ctx.end_drag();
    ctx.wait_page();
    assert!(!ctx.is_resizing());
}

/// A wheel goes to the document half only over a box the last frame says may take it: an
/// overflowing textarea takes it, one with room to spare does not, and over anything else the
/// document half is not asked at all (here it is scrolled, behind the tab half's back, to where
/// the overflowing textarea would be under the point).
#[test]
fn a_wheel_is_offered_to_the_page_only_over_a_box_that_may_take_it() {
    let lines: Vec<String> = (1..=12).map(|i| format!("line {i}")).collect();
    let mut ctx = page(&format!(
        r#"<p id="p" style="height:100px;margin:0">text</p>
           <textarea id="ta" rows="4" cols="20">{}</textarea>
           <textarea id="short" rows="4" cols="20">one</textarea>
           <div style="height:2000px"></div>"#,
        lines.join("\n")
    ));
    let ta = by_id(&ctx, "ta");
    let scroll = |ctx: &Ctx| ix(ctx).control_edit_state(ta).map(|s| s.scroll);
    let (tx, ty) = center(&ctx, ta);
    assert!(ctx.area_scroll(tx, ty, 120.0), "an overflowing textarea");
    let taken = scroll(&ctx);
    assert_eq!(taken, Some(3));

    let (sx, sy) = center(&ctx, by_id(&ctx, "short"));
    assert!(!ctx.area_scroll(sx, sy, 120.0), "a textarea with room to spare");

    // In the paragraph, straight above the textarea.
    let (px, py) = (tx, center(&ctx, by_id(&ctx, "p")).1);
    ctx.run_on_page(move |page| page.set_scroll(0.0, ty - py));
    assert!(!ctx.area_scroll(px, py, -120.0));
    assert!(!ctx.popup_scroll(px, py, -120.0));
    assert_eq!(scroll(&ctx), taken, "the document half was not asked");
}

/// A wheel over an open dropdown's list scrolls the list.
#[test]
fn a_wheel_over_an_open_dropdown_goes_to_it() {
    let mut ctx = page(SELECT);
    click(&mut ctx, "s");
    let popup = {
        let ll = layer_list(&ctx);
        let popup = ll
            .layout_tree
            .popup
            .unwrap_or_else(|| unreachable!("the dropdown is open"));
        ll.layout_tree
            .get_node_by_id(popup)
            .map(|el| el.box_model.content_box)
            .unwrap_or_else(|| unreachable!())
    };
    let (x, y) = (popup.x + 20.0, popup.y + popup.height / 2.0);
    assert!(ctx.popup_scroll(x, y, 120.0));
    assert!(!ctx.area_scroll(x, y, 120.0));
}

/// The document half on its thread: input, a wheel turn and hover are posted, and their answer
/// comes with the reply, as notes for the tab worker and input effects.
mod on_thread {
    use super::*;
    use crate::engine::context::tests::{ask, settle};

    fn turn(delta_y: f32) -> PageWheel {
        PageWheel {
            delta_x: 0.0,
            delta_y,
            precise: false,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn typing_comes_back_with_the_reply() {
        let mut ctx = page(r#"<input id="i" style="width:200px">"#);
        click(&mut ctx, "i");
        let node = by_id(&ctx, "i");
        let _ = ctx.take_page_notes();

        let taken = ctx.input(InputEvent::Text { text: "ab".into() });
        assert_eq!(taken, Some(InputTaken::Posted));
        assert_eq!(ctx.take_page_notes(), PageNotes::default(), "nothing back yet");
        settle(&mut ctx).await;
        let notes = ctx.take_page_notes();
        assert!(notes.dirty && notes.render_now, "{notes:?}");
        let value = ask(&mut ctx, move |page| {
            page.interaction_snapshot()
                .control_edit_state(node)
                .map(|s| s.value.clone())
        })
        .await;
        assert_eq!(value.as_deref(), Some("ab"));
    }

    /// A form a page's script submits with the document half on its thread: the request
    /// comes back with the reply, as a navigation the pointer did not ask for.
    #[tokio::test(flavor = "current_thread")]
    async fn a_form_a_script_submits_on_the_thread_navigates_with_the_reply() {
        let mut ctx = page(r#"<form id="f" action="/sent" method="post"><input name="q" value="x"></form>"#);
        let form = by_id(&ctx, "f");

        ctx.submit_form(form, None);
        assert!(ctx.take_input_effects().is_empty(), "nothing back yet");
        settle(&mut ctx).await;
        let effects = ctx.take_input_effects();
        assert!(effects.iter().all(|(provenance, _)| !provenance.pointer));
        let effects: Vec<_> = effects.into_iter().map(|(_, effect)| effect).collect();
        assert_eq!(navigations(&effects), [("http://test.local/sent".to_owned(), true)]);
    }

    /// `a_press_toggles_here_and_reports_the_focus`, step by step: the effects and the facts
    /// come with the reply, not before.
    #[tokio::test(flavor = "current_thread")]
    async fn a_press_toggles_there_and_reports_the_focus_with_the_reply() {
        let mut ctx = page(r#"<input type="checkbox" id="c" style="width:40px;height:40px">"#);
        let node = by_id(&ctx, "c");
        let (x, y) = center(&ctx, node);

        ctx.update_hover(x, y);
        let button = || crate::engine::events::MouseButton::Left;
        let down = ctx.input(InputEvent::PointerDown { x, y, button: button() });
        assert_eq!(down, Some(InputTaken::Posted));
        ctx.input(InputEvent::PointerUp { x, y, button: button() });
        assert!(ctx.take_input_effects().is_empty(), "the effects come with the reply");
        settle(&mut ctx).await;

        let effects = effects(&mut ctx);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::Focus { focused: true, .. })),
            "{effects:?}"
        );
        assert_eq!(ctx.focused_node(), Some(node), "from the facts");
        let checked = ask(&mut ctx, move |page| {
            let doc = page.document.clone().unwrap_or_else(|| unreachable!());
            page.interaction_snapshot()
                .is_checked::<DefaultRenderConfig>(&doc, node)
        })
        .await;
        assert!(checked);
    }

    /// A wheel turn over a textarea is posted: one it takes scrolls it there, one it does not
    /// take comes back for the page to scroll by. Over anything else nothing is posted.
    #[tokio::test(flavor = "current_thread")]
    async fn a_wheel_turn_the_page_does_not_take_comes_back() {
        let lines: Vec<String> = (1..=12).map(|i| format!("line {i}")).collect();
        let mut ctx = page(&format!(
            r#"<p id="p" style="height:100px;margin:0">text</p>
               <textarea id="ta" rows="4" cols="20">{}</textarea>
               <textarea id="short" rows="4" cols="20">one</textarea>
               <div style="height:2000px"></div>"#,
            lines.join("\n")
        ));
        let ta = by_id(&ctx, "ta");
        let (tx, ty) = center(&ctx, ta);
        let (sx, sy) = center(&ctx, by_id(&ctx, "short"));
        let (px, py) = center(&ctx, by_id(&ctx, "p"));
        let _ = ctx.take_page_notes();

        assert_eq!(ctx.page_wheel(tx, ty, turn(120.0)), Some(InputTaken::Posted));
        settle(&mut ctx).await;
        let notes = ctx.take_page_notes();
        assert!(notes.dirty && notes.render_now, "taken there, drawn now: {notes:?}");
        assert!(notes.wheel.is_empty());
        let scroll = ask(&mut ctx, move |page| {
            page.interaction_snapshot().control_edit_state(ta).map(|s| s.scroll)
        })
        .await;
        assert_eq!(scroll, Some(3));

        assert_eq!(ctx.page_wheel(sx, sy, turn(120.0)), Some(InputTaken::Posted));
        settle(&mut ctx).await;
        assert_eq!(
            ctx.take_page_notes().wheel,
            [turn(120.0)],
            "a textarea with room to spare"
        );

        assert_eq!(ctx.page_wheel(px, py, turn(120.0)), None, "over the paragraph");
        assert!(!ctx.page_replies_due(), "nothing posted");
    }

    /// A pointer move that resizes a textarea lays the page out again: the reply asks for the
    /// render at the next tick, not now, as the tab worker paces one answered here, and its frame
    /// is drawn at the tick too. The release changes nothing there (as with a closed picker): it
    /// notes nothing, and the tab worker marks it dirty at the call, as here.
    #[tokio::test(flavor = "current_thread")]
    async fn a_resize_on_the_thread_is_paced_by_the_tick() {
        let mut ctx = page(r#"<textarea id="ta" rows="3" cols="20">x</textarea>"#);
        let b = border_box(&ctx, by_id(&ctx, "ta"));
        let (gx, gy) = (b.x + b.width - 4.0, b.y + b.height - 4.0);
        let button = || crate::engine::events::MouseButton::Left;

        ctx.update_hover(gx, gy);
        ctx.input(InputEvent::PointerDown {
            x: gx,
            y: gy,
            button: button(),
        });
        settle(&mut ctx).await;
        assert!(ctx.is_resizing());
        let _ = ctx.take_page_notes();

        ctx.input(InputEvent::PointerMove {
            x: gx + 50.0,
            y: gy + 30.0,
        });
        settle(&mut ctx).await;
        let notes = ctx.take_page_notes();
        assert!(notes.dirty && !notes.render_now, "{notes:?}");

        // the frame of that move lands while the resize goes on: drawn at the tick too
        let epoch = ctx.scene_epoch();
        ctx.rebuild_pipeline_cache_if_needed();
        settle(&mut ctx).await;
        assert_eq!(ctx.scene_epoch(), epoch + 1, "a new frame");
        let notes = ctx.take_page_notes();
        assert!(notes.dirty && !notes.render_now, "{notes:?}");

        ctx.input(InputEvent::PointerUp {
            x: gx + 50.0,
            y: gy + 30.0,
            button: button(),
        });
        settle(&mut ctx).await;
        assert!(!ctx.is_resizing());
        assert_eq!(ctx.take_page_notes(), PageNotes::default());
    }

    /// A hover a `:hover` rule repaints for: the repaint is asked for with the reply.
    #[tokio::test(flavor = "current_thread")]
    async fn a_hover_repaint_comes_back_with_the_reply() {
        let mut ctx = page(
            r#"<style>#h:hover { color: red }</style>
            <p id="h" style="width:200px;height:40px">hover me</p>"#,
        );
        let (x, y) = center(&ctx, by_id(&ctx, "h"));
        let _ = ctx.take_page_notes();
        assert!(!ctx.update_hover(x, y).0, "not yet");
        settle(&mut ctx).await;
        let notes = ctx.take_page_notes();
        assert!(notes.dirty && notes.render_now, "{notes:?}");
    }

    /// Autofocus is flushed on the thread; the move comes back with the reply, and a flush
    /// with no candidate left is not posted.
    #[tokio::test(flavor = "current_thread")]
    async fn autofocus_on_the_thread_comes_back_with_the_reply() {
        let mut ctx = page(r#"<input id="a" autofocus>"#);
        let node = by_id(&ctx, "a");

        assert!(!ctx.flush_autofocus(), "not yet");
        settle(&mut ctx).await;
        assert!(ctx.take_page_notes().focus_moved);
        assert_eq!(ctx.focused_node(), Some(node));

        assert!(!ctx.flush_autofocus());
        assert!(!ctx.page_replies_due(), "nothing left to flush: not posted");
    }

    /// A flush while one is out is not posted: the one out answers for both.
    #[tokio::test(flavor = "current_thread")]
    async fn autofocus_on_the_thread_is_flushed_once_at_a_time() {
        let mut ctx = page(r#"<input id="a" autofocus>"#);

        assert!(!ctx.flush_autofocus());
        let posts = ctx.page_seq();
        assert!(!ctx.flush_autofocus());
        assert_eq!(ctx.page_seq(), posts, "one out");
        settle(&mut ctx).await;
        assert!(ctx.take_page_notes().focus_moved);
    }

    /// A flush out for a document that is replaced does not hold up the next one's: it is
    /// flushed on its own thread, and its focus comes back.
    #[tokio::test(flavor = "current_thread")]
    async fn autofocus_of_the_next_document_is_flushed_while_the_last_ones_is_out() {
        let mut ctx = page(r#"<input id="a" autofocus>"#);
        assert!(!ctx.flush_autofocus());
        assert!(ctx.page_replies_due(), "out, not answered");

        let next = page(r#"<input id="b" autofocus>"#);
        let node = by_id(&next, "b");
        ctx.set_document(doc(&next), None);
        on_its_thread(&mut ctx);
        ctx.rebuild_pipeline_cache_if_needed();
        let before = ctx.page_seq();
        assert!(!ctx.flush_autofocus());
        assert_eq!(ctx.page_seq(), before + 1, "posted");
        settle(&mut ctx).await;
        assert!(ctx.take_page_notes().focus_moved);
        assert_eq!(ctx.focused_node(), Some(node));
    }

    /// A hover repaint answered while a textarea is resized is drawn at the tick, as the moves
    /// of the resize are.
    #[tokio::test(flavor = "current_thread")]
    async fn a_hover_repaint_during_a_resize_is_paced_by_the_tick() {
        let mut ctx = page(
            r#"<style>#h:hover { color: red }</style><textarea id="ta" rows="3" cols="20">x</textarea>
            <p id="h" style="width:200px;height:40px">hover me</p>"#,
        );
        let b = border_box(&ctx, by_id(&ctx, "ta"));
        let (gx, gy) = (b.x + b.width - 4.0, b.y + b.height - 4.0);
        let (hx, hy) = center(&ctx, by_id(&ctx, "h"));
        ctx.update_hover(gx, gy);
        ctx.input(InputEvent::PointerDown {
            x: gx,
            y: gy,
            button: crate::engine::events::MouseButton::Left,
        });
        settle(&mut ctx).await;
        assert!(ctx.is_resizing());
        let _ = ctx.take_page_notes();

        ctx.update_hover(hx, hy);
        settle(&mut ctx).await;
        let notes = ctx.take_page_notes();
        assert!(notes.dirty && !notes.render_now, "{notes:?}");
    }

    /// An image that lands for the document half on its thread: the tab half takes the store's
    /// flag and wakes the frame loop at once, as here, and the layout it owes is noted there.
    #[tokio::test(flavor = "current_thread")]
    async fn an_image_landing_for_the_document_half_on_its_thread_wakes_at_once() {
        let mut ctx = unrendered_page_at(
            "http://test.local/page.html",
            r#"<img src="http://127.0.0.1:1/x.png" style="width:20px;height:20px">"#,
        );
        ctx.rebuild_pipeline_cache_if_needed();
        settle(&mut ctx).await;
        assert!(!ctx.page_needs_render(), "rendered");
        let _ = ctx.take_page_notes();

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !ctx.poll_media_completed() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        settle(&mut ctx).await;
        assert!(ctx.page_needs_render(), "the page owes a layout");
        assert!(ctx.take_page_notes().dirty, "and the tab worker renders it");
        // owed already: an answer that leaves it owed does not ask again
        ctx.end_drag();
        settle(&mut ctx).await;
        assert_eq!(ctx.take_page_notes(), PageNotes::default());
    }

    /// A replaced document takes nothing its predecessor's answers asked for.
    #[tokio::test(flavor = "current_thread")]
    async fn notes_of_a_page_that_went_are_dropped() {
        const HOVER: &str = r#"<style>#h:hover { color: red }</style>
            <p id="h" style="width:200px;height:40px">hover me</p>"#;
        let mut ctx = page(HOVER);
        let (x, y) = center(&ctx, by_id(&ctx, "h"));
        ctx.update_hover(x, y);
        settle(&mut ctx).await;

        let doc = gosub_html5::html_compile::<DefaultRenderConfig>("<!DOCTYPE html><p>next</p>");
        ctx.set_document(Arc::new(doc), None);
        assert_eq!(ctx.take_page_notes(), PageNotes::default());
    }
}
