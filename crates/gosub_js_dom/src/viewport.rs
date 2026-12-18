//! What the window says of its viewport (CSSOM View 4, 6): `innerWidth` and `innerHeight`,
//! `outerWidth` and `outerHeight`, `scrollX` and `scrollY` with their `pageXOffset` and
//! `pageYOffset` aliases, `devicePixelRatio`, `screen` and `visualViewport`.
//!
//! Each read asks the layout the host lent for the call ([`gosub_interface::script::LayoutQuery`]),
//! so a value follows a resize or a scroll. A window has no frame around its viewport here, so
//! the outer size is the inner one, and the visual viewport is the layout viewport: no pinch
//! zoom. A realm with no layout lent reads a viewport of nothing.

use gosub_js::{Args, JsResult, Runtime, Scope};

use crate::realm::query_layout;
use crate::window::shim;

/// Puts the viewport members, `screen` and `visualViewport` on `global`. After `EventTarget`.
pub(crate) fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, global: R::Object<'s>) -> JsResult<()> {
    let viewport = s.new_function("viewport", 0, viewport::<R>)?;
    shim::<R>(s, VIEWPORT, &[global.into(), viewport.into()]).map(drop)
}

/// The viewport as an array: width, height, scroll x, scroll y, device pixel ratio, screen
/// width and screen height.
fn viewport<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let viewport = query_layout::<R, _>(s, |layout, _| layout.viewport())?;
    let values = [
        viewport.width,
        viewport.height,
        viewport.scroll_x,
        viewport.scroll_y,
        viewport.device_pixel_ratio,
        viewport.screen_width,
        viewport.screen_height,
    ];
    let values: Vec<R::Value<'s>> = values.into_iter().map(|value| s.number(value)).collect();
    Ok(s.new_array(&values)?.into())
}

const VIEWPORT: &str = r#"(function (window, viewport) {
    'use strict';
    const EventTarget_ = window.EventTarget;
    function illegal() { throw new TypeError('Illegal constructor'); }
    function at(index) { return viewport()[index]; }

    // `[Replaceable]` readonly attributes: an assignment puts a data property in their place
    function replaceable(name, get) {
        Object.defineProperty(window, name, {
            get: get,
            set: function (value) {
                Object.defineProperty(window, name, { value: value, writable: true, enumerable: true, configurable: true });
            },
            enumerable: true,
            configurable: true,
        });
    }
    replaceable('innerWidth', function () { return at(0); });
    replaceable('innerHeight', function () { return at(1); });
    replaceable('outerWidth', function () { return at(0); });
    replaceable('outerHeight', function () { return at(1); });
    replaceable('scrollX', function () { return at(2); });
    replaceable('scrollY', function () { return at(3); });
    replaceable('pageXOffset', function () { return at(2); });
    replaceable('pageYOffset', function () { return at(3); });
    replaceable('devicePixelRatio', function () { return at(4); });
    replaceable('screenX', function () { return 0; });
    replaceable('screenY', function () { return 0; });
    replaceable('screenLeft', function () { return 0; });
    replaceable('screenTop', function () { return 0; });

    function getter(proto, name, get) {
        Object.defineProperty(proto, name, { get: get, enumerable: true, configurable: true });
    }

    // `screen`: the whole screen is available to the page, in 24-bit colour
    function Screen() { illegal(); }
    const screen = Object.create(Screen.prototype);
    getter(Screen.prototype, 'width', function () { return at(5); });
    getter(Screen.prototype, 'height', function () { return at(6); });
    getter(Screen.prototype, 'availWidth', function () { return at(5); });
    getter(Screen.prototype, 'availHeight', function () { return at(6); });
    getter(Screen.prototype, 'availLeft', function () { return 0; });
    getter(Screen.prototype, 'availTop', function () { return 0; });
    getter(Screen.prototype, 'colorDepth', function () { return 24; });
    getter(Screen.prototype, 'pixelDepth', function () { return 24; });
    Object.defineProperty(Screen.prototype, Symbol.toStringTag, { value: 'Screen', configurable: true });
    replaceable('screen', function () { return screen; });

    // `visualViewport`: the layout viewport, unzoomed; an event target, though it fires nothing
    function VisualViewport() { illegal(); }
    Object.setPrototypeOf(VisualViewport.prototype, EventTarget_.prototype);
    Object.setPrototypeOf(VisualViewport, EventTarget_);
    const visual = new EventTarget_();
    Object.setPrototypeOf(visual, VisualViewport.prototype);
    getter(VisualViewport.prototype, 'width', function () { return at(0); });
    getter(VisualViewport.prototype, 'height', function () { return at(1); });
    getter(VisualViewport.prototype, 'offsetLeft', function () { return 0; });
    getter(VisualViewport.prototype, 'offsetTop', function () { return 0; });
    getter(VisualViewport.prototype, 'pageLeft', function () { return at(2); });
    getter(VisualViewport.prototype, 'pageTop', function () { return at(3); });
    getter(VisualViewport.prototype, 'scale', function () { return 1; });
    Object.defineProperty(VisualViewport.prototype, Symbol.toStringTag, { value: 'VisualViewport', configurable: true });
    replaceable('visualViewport', function () { return visual; });

    for (const [name, value] of [['Screen', Screen], ['VisualViewport', VisualViewport]]) {
        Object.defineProperty(value.prototype, 'constructor', { value: value, writable: true, configurable: true });
        Object.defineProperty(window, name, { value: value, writable: true, configurable: true });
    }
})"#;
