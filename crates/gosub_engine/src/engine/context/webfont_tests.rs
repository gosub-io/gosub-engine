//! Web fonts kept back at load, their media conditions not holding: the context registers them
//! when a resize makes them apply, before the frame that lays text out in them.

use super::*;
use crate::engine::resource_pipeline::webfonts::DeferredFonts;
use crate::engine::settings_store;
use crate::html::DefaultRenderConfig;
use gosub_css3::system::Css3System;
use parking_lot::Mutex;

type Ctx = BrowsingContext<DefaultRenderConfig>;

fn viewport(width: u32) -> Viewport {
    Viewport {
        x: 0,
        y: 0,
        width,
        height: 600,
    }
}

/// A context showing a page with a face under `(min-width: 700px)` that its load kept back,
/// at `width`, and the families registered since. With `ready` the face's bytes are in, or
/// else still on their way.
fn page_at(width: u32, ready: bool) -> (Ctx, Arc<Mutex<Vec<String>>>) {
    let (mut ctx, registered) = page_here(width, ready);
    // after the fonts, as the tab worker moves it
    ctx.move_page_to_thread(super::tests::script_thread())
        .unwrap_or_else(|_| unreachable!("a new thread takes the document half"));
    (ctx, registered)
}

/// [`page_at`] with the document half left on the tab, as a commit without a thread of its own
/// leaves it.
fn page_here(width: u32, ready: bool) -> (Ctx, Arc<Mutex<Vec<String>>>) {
    let mut ctx: Ctx = BrowsingContext::new(settings_store::default_config());
    ctx.set_viewport(viewport(width));
    let html = "<!DOCTYPE html><html><head><style>\
        @media (min-width: 700px) { @font-face { font-family: Wide; src: url(https://fonts.test/w.ttf); } }\
        p { font-family: Wide, sans-serif; }</style></head><body><p>text</p></body></html>";
    let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
    doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
    doc.url = Some(Url::parse("http://test.local/page.html").unwrap_or_else(|_| unreachable!()));
    ctx.set_document(Arc::new(doc), None);

    let registered = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&registered);
    ctx.set_deferred_fonts(DeferredFonts::for_test(
        &[("Wide", "https://fonts.test/w.ttf")],
        ready,
        Box::new(move |_, family| {
            seen.lock().push(family.to_string());
            Ok(())
        }),
    ));
    (ctx, registered)
}

/// Render, and wait for the frame: the faces it applies are registered on the document half's
/// thread.
fn render(ctx: &mut Ctx) {
    ctx.rebuild_pipeline_cache_if_needed();
    ctx.wait_page();
}

#[test]
fn a_deferred_face_is_registered_when_a_resize_brings_it_in() {
    let (mut ctx, registered) = page_at(500, true);
    render(&mut ctx);
    assert!(registered.lock().is_empty(), "a 500px page does not take the face");

    ctx.set_viewport(viewport(900));
    render(&mut ctx);
    assert_eq!(*registered.lock(), ["Wide"], "registered for the frame at 900px");

    ctx.set_viewport(viewport(1000));
    render(&mut ctx);
    assert_eq!(registered.lock().len(), 1, "once");
}

/// The load decides under the viewport it saw when the navigation started; the page may be
/// shown at another. A face kept back then but applying at the real viewport is registered for
/// the first frame, with no resize to prompt it.
#[test]
fn a_face_kept_back_at_load_is_registered_for_the_first_frame_if_it_applies() {
    let (mut ctx, registered) = page_at(900, true);
    render(&mut ctx);
    assert_eq!(*registered.lock(), ["Wide"]);
}

/// A face that lands after the frame that wanted it, with the document half on the tab: the
/// landing wakes the render loop at once and the page is laid out again in it.
#[test]
fn a_face_that_lands_after_the_frame_that_wanted_it_is_registered_on_landing() {
    let (mut ctx, registered) = page_here(900, false);
    ctx.rebuild_pipeline_cache_if_needed();
    assert!(registered.lock().is_empty(), "not in yet");
    assert!(!ctx.poll_deferred_fonts(), "nothing landed");

    ctx.page_mut().deferred_fonts.land_for_test();
    assert!(ctx.poll_deferred_fonts(), "the landing wakes the frame loop");
    assert_eq!(*registered.lock(), ["Wide"]);
    assert!(!ctx.page().damage.is_none(), "and the page is to be laid out again");
    assert!(!ctx.poll_deferred_fonts(), "once");
}

/// A face that lands while its condition does not hold waits for a resize, as it would have
/// had it come in with the document.
#[test]
fn a_face_that_lands_while_it_does_not_apply_waits() {
    let (mut ctx, registered) = page_at(500, false);
    render(&mut ctx);
    ctx.run_on_page(|page| page.deferred_fonts.land_for_test());
    let _ = ctx.take_page_notes();
    assert!(!ctx.poll_deferred_fonts());
    ctx.wait_page();
    assert!(!ctx.take_page_notes().dirty, "nothing to lay out again for");
    assert!(registered.lock().is_empty());

    ctx.set_viewport(viewport(900));
    render(&mut ctx);
    assert_eq!(*registered.lock(), ["Wide"]);
}

/// The load does not wait for a face it kept back, so its bytes can land after the frame that
/// wanted them. The landing is taken by the tab half, the face registered by the document half
/// on its thread, and the reply wakes the render loop to lay the page out again in it.
#[tokio::test(flavor = "current_thread")]
async fn a_face_landing_for_the_document_half_on_its_thread_comes_back_with_the_reply() {
    use crate::engine::context::tests::{ask, settle};
    let (mut ctx, registered) = page_at(900, false);
    render(&mut ctx);
    // the frame's own note, so the one asserted below is the landing's
    let _ = ctx.take_page_notes();
    assert!(!ctx.poll_deferred_fonts(), "nothing landed");
    assert!(!ctx.page_replies_due(), "nothing posted");

    ask(&mut ctx, |page| page.deferred_fonts.land_for_test()).await;
    assert!(!ctx.poll_deferred_fonts(), "the answer comes with the reply");
    settle(&mut ctx).await;
    assert!(ctx.take_page_notes().dirty, "the landing wakes the frame loop");
    assert_eq!(*registered.lock(), ["Wide"]);
    assert!(ctx.page_needs_render(), "and the page is to be laid out again");
    assert!(!ctx.poll_deferred_fonts(), "once");
    assert!(!ctx.page_replies_due());
}

/// A face landing for the document half on its thread while a render is owed already: the reply
/// still wakes the frame loop, though the page needed a render before it.
#[tokio::test(flavor = "current_thread")]
async fn a_face_landing_on_the_thread_while_a_render_is_owed_wakes_the_frame_loop() {
    use crate::engine::context::tests::{ask, settle};
    let (mut ctx, registered) = page_at(900, false);
    render(&mut ctx);
    ask(&mut ctx, |page| page.damage.rebuild()).await;
    assert!(ctx.page_needs_render());
    ctx.take_page_notes();

    ask(&mut ctx, |page| page.deferred_fonts.land_for_test()).await;
    assert!(!ctx.take_page_notes().dirty, "nothing new yet");
    assert!(!ctx.poll_deferred_fonts(), "the answer comes with the reply");
    settle(&mut ctx).await;
    assert!(ctx.take_page_notes().dirty, "the landing wakes the frame loop");
    assert_eq!(*registered.lock(), ["Wide"]);
}
