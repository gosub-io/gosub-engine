//! `element.style` and `element.dataset` on V8, driven from scripts over a parsed document.

// panics are how a test helper fails
#![allow(clippy::panic)]

use std::cell::RefCell;
use std::rc::Rc;

use gosub_css3::system::Css3System;
use gosub_html5::document::builder::DocumentBuilderImpl;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::parser::Html5Parser;
use gosub_interface::config::ModuleConfiguration;
use gosub_js::{Caught, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_dom::DocHandle;
use gosub_js_v8::V8;
use gosub_shared::byte_stream::{ByteStream, Encoding};

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

fn parse(html: &str) -> DocHandle {
    let mut stream = ByteStream::from_str(html, Encoding::UTF8);
    let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
    if let Err(e) = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, None) {
        panic!("parse failed: {e}");
    }
    Rc::new(RefCell::new(doc))
}

/// Each script is true on a realm with `html` as its document.
fn check(html: &str, scripts: &[&str]) {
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
    let origin = ScriptOrigin {
        url: "test.js".to_owned(),
        ..Default::default()
    };
    realm.enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, doc)).is_err() {
            panic!("install failed");
        }
        for script in scripts {
            match s.try_catch(|s| s.evaluate(script, &origin)) {
                Ok(value) => assert!(s.to_boolean(value), "{script}"),
                Err(Caught::Exception { message, .. }) => panic!("{script}: {message}"),
                Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
            }
        }
    });
}

/// Whether `script` throws a `DOMException` named `name`.
fn throws(script: &str, name: &str) -> String {
    format!("(() => {{ try {{ {script}; return false; }} catch (e) {{ return e instanceof DOMException && e.name === '{name}'; }} }})()")
}

#[test]
fn style_reads_the_declarations_of_the_style_attribute() {
    check(
        "<body><p id=p style='color: red;WIDTH:10px'>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style instanceof CSSStyleDeclaration",
            "p.style === p.style",
            "p.style.color === 'red' && p.style.getPropertyValue('width') === '10px'",
            "p.style.length === 2 && p.style.item(1) === 'width' && p.style.item(2) === ''",
            "p.style.cssText === 'color: red; width: 10px;'",
            "p.style.display === '' && document.body.style.length === 0",
        ],
    );
}

#[test]
fn setting_a_property_writes_the_style_attribute() {
    check(
        "<body><p id=p style='color: red'>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.display = 'none'; \
             p.getAttribute('style') === 'color: red; display: none;'",
            "p.style.color = 'blue'; p.getAttribute('style') === 'color: blue; display: none;'",
            "p.style.setProperty('font-size', '12px'); p.style.fontSize === '12px' && p.style['font-size'] === '12px'",
            "p.style.backgroundColor = 'green'; p.style.getPropertyValue('background-color') === 'green'",
            "p.style.cssFloat = 'left'; p.style.getPropertyValue('float') === 'left'",
            "p.style.setProperty('--My-Var', '1'); p.style.getPropertyValue('--My-Var') === '1'",
        ],
    );
}

#[test]
fn removing_a_property_or_setting_it_empty_takes_it_out() {
    check(
        "<body><p id=p style='color: red; display: none'>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.removeProperty('color') === 'red'",
            "p.style.removeProperty('color') === '' && p.getAttribute('style') === 'display: none;'",
            "p.style.display = ''; p.style.length === 0 && p.getAttribute('style') === ''",
            "p.style.width = 'auto'; p.style.width = null; p.style.width === ''",
        ],
    );
}

#[test]
fn css_text_and_assigning_style_replace_the_block() {
    check(
        "<body><p id=p style='color: red'>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.cssText = 'width: 1px; bad; height:2px'; \
             p.style.cssText === 'width: 1px; height: 2px;' && p.style.color === ''",
            "const before = p.style; p.style = 'color: blue'; \
             p.style === before && p.getAttribute('style') === 'color: blue;'",
        ],
    );
}

#[test]
fn a_priority_is_kept_and_a_bad_one_or_a_second_declaration_is_refused() {
    check(
        "<body><p id=p>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.setProperty('color', 'red', 'important'); \
             p.style.getPropertyPriority('color') === 'important' && p.style.cssText === 'color: red !important;'",
            "p.style.setProperty('width', '1px', 'urgent'); p.style.width === ''",
            "p.style.setProperty('width', '1px; height: 2px'); p.style.width === '' && p.style.height === ''",
            "p.style.width = '1px !important'; p.style.width === ''",
        ],
    );
}

#[test]
fn dataset_reads_the_data_attributes_under_camel_case_names() {
    check(
        "<html data-framework=javascript><body><p id=p data-foo-bar=1 data-id=7 title=t>x</p></body></html>",
        &[
            "document.querySelector('[data-framework]').dataset.framework === 'javascript'",
            "const d = document.getElementById('p').dataset; d instanceof DOMStringMap && d === document.getElementById('p').dataset",
            "d.fooBar === '1' && d.id === '7' && d.title === undefined",
            "JSON.stringify(Object.keys(d)) === '[\"fooBar\",\"id\"]'",
            "'fooBar' in d && !('foo' in d)",
        ],
    );
}

#[test]
fn dataset_writes_and_deletes_data_attributes() {
    check(
        "<body><p id=p data-gone=1>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.dataset.newValue = 5; p.getAttribute('data-new-value') === '5'",
            "delete p.dataset.gone; !p.hasAttribute('data-gone')",
            &throws("p.dataset['foo-bar'] = 'x'", "SyntaxError"),
        ],
    );
}

#[test]
fn setting_a_property_written_twice_takes_effect() {
    check(
        "<body><div id=d style='display: -webkit-box; display: flex; color: red'>x</div></body>",
        &[
            "const d = document.getElementById('d'); d.style.display === 'flex' && d.style.length === 2",
            "d.style.display = 'none'; d.style.display === 'none' && d.getAttribute('style') === 'display: none; color: red;'",
        ],
    );
}

#[test]
fn longhands_and_prefixed_names_reach_the_attribute() {
    check(
        "<body><p id=p>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.borderBottomColor = 'red'; \
             p.style.transitionDuration = '1s'; p.style.webkitTransform = 'none'; \
             p.getAttribute('style') === 'border-bottom-color: red; transition-duration: 1s; transform: none;'",
            "!Object.prototype.hasOwnProperty.call(p.style, 'borderBottomColor')",
        ],
    );
}

#[test]
fn a_value_that_leaves_a_string_or_bracket_open_is_refused() {
    check(
        "<body><p id=p style='width: 1px'>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.color = '\"abc'; p.style.color = 'rgb(1, 2'; \
             p.style.color = 'red\\\\'; p.getAttribute('style') === 'width: 1px'",
        ],
    );
}

#[test]
fn an_important_declaration_wins_over_a_later_plain_one() {
    check(
        "<body><p id=p style='color: red !important; color: blue; --x: a/**/b'>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.color === 'red' && p.style.getPropertyPriority('color') === 'important'",
            "p.style.width = '1px'; p.getAttribute('style') === 'color: red !important; --x: a b; width: 1px;'",
        ],
    );
}

/// The rule count of each of the document's sheets, in cascade order, after each script.
fn sheets_after(html: &str, scripts: &[&str]) -> Vec<Vec<usize>> {
    V8::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: Vec::new(),
    });
    let mut realm = match <V8 as Runtime>::Realm::new(&RealmOptions::default()) {
        Ok(realm) => realm,
        Err(err) => panic!("no realm: {err}"),
    };
    let mut stream = ByteStream::from_str(html, Encoding::UTF8);
    let mut parsed = DocumentBuilderImpl::new_document::<Config>(None);
    if let Err(e) = Html5Parser::<Config>::parse_document(&mut stream, &mut parsed, None) {
        panic!("parse failed: {e}");
    }
    let doc = Rc::new(RefCell::new(parsed));
    let origin = ScriptOrigin {
        url: "test.js".to_owned(),
        ..Default::default()
    };
    let counts = |doc: &Rc<RefCell<DocumentImpl<Config>>>| -> Vec<usize> {
        doc.borrow().stylesheets.iter().map(|sheet| sheet.rules.len()).collect()
    };
    let mut seen = vec![counts(&doc)];
    let handle: DocHandle = Rc::clone(&doc) as DocHandle;
    realm.enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, handle)).is_err() {
            panic!("install failed");
        }
        for script in scripts {
            match s.try_catch(|s| s.evaluate(script, &origin)) {
                Ok(value) => assert!(s.to_boolean(value), "{script}"),
                Err(Caught::Exception { message, .. }) => panic!("{script}: {message}"),
                Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
            }
            seen.push(counts(&doc));
        }
    });
    seen
}

/// HTML 4.2.6: a `<style>` a script adds, changes or removes changes the document's sheets,
/// in the tree order of their elements.
#[test]
fn a_style_element_a_script_changes_changes_the_sheets() {
    let seen = sheets_after(
        "<head><style id=a>a{}</style><style id=c>a{} b{} c{}</style></head><body></body>",
        &[
            // between the two: its sheet goes between theirs
            "const b = document.createElement('style'); b.textContent = 'a{} b{}'; \
             document.head.insertBefore(b, document.getElementById('c')); true",
            "b.textContent = 'a{} b{} c{} d{}'; true",
            "b.firstChild.data = 'x{}'; true",
            "b.appendChild(document.createTextNode('y{}')); true",
            "document.getElementById('a').remove(); true",
            "document.body.innerHTML = '<p>x</p><style>q{} r{} s{} t{} u{}</style>'; true",
            "document.body.textContent = ''; true",
            // a style made but not inserted styles nothing
            "const d = document.createElement('style'); d.textContent = 'z{}'; true",
        ],
    );
    assert_eq!(
        seen,
        [
            vec![1, 3],
            vec![1, 2, 3],
            vec![1, 4, 3],
            vec![1, 1, 3],
            vec![1, 2, 3],
            vec![2, 3],
            vec![2, 3, 5],
            vec![2, 3],
            vec![2, 3],
        ]
    );
}

#[test]
fn the_hidden_attribute_reflects() {
    check(
        "<body><p id=p hidden>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.hidden === true",
            "p.hidden = false; !p.hasAttribute('hidden') && p.hidden === false",
            "p.hidden = true; p.getAttribute('hidden') === ''",
        ],
    );
}

#[test]
fn a_value_the_grammar_does_not_match_is_refused() {
    check(
        "<body><p id=p style='width: 1px'>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.width = 'red'; p.style.width === '1px'",
            "p.style.setProperty('color', 'solid'); p.style.color === ''",
            "p.style.setProperty('no-such-property', '1'); p.style.getPropertyValue('no-such-property') === ''",
            "p.style.setProperty('width', '1px} *{color: red'); p.style.width === '1px'",
            "p.getAttribute('style') === 'width: 1px'",
        ],
    );
}

#[test]
fn a_value_is_stored_as_gosub_css3_serializes_it() {
    check(
        "<body><p id=p>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.width = '1E2px'; p.style.width === '100px'",
            "p.style.color = '#f00'; p.style.color === 'rgb(255, 0, 0)'",
            "p.style.display = 'NONE'; p.style.display === 'none'",
            "p.style.setProperty('--Custom', ' a  b '); p.style.getPropertyValue('--Custom') === 'a  b'",
            "p.getAttribute('style') === 'width: 100px; color: rgb(255, 0, 0); display: none; --Custom: a  b;'",
            // a var() reference is checked once it is substituted, not here
            "p.style.color = 'var(--x)'; p.style.color === 'var(--x)'",
            "p.style.width = 'calc(var(--w) * 2)'; p.style.width === 'calc(var(--w) * 2)'",
        ],
    );
}

#[test]
fn a_whole_number_is_stored_as_it_was_set() {
    check(
        "<body><p id=p>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.zIndex = '+2147483647'; p.style.zIndex === '2147483647'",
            "p.style.setProperty('order', '+16777217'); p.style.order === '16777217'",
            "p.style.cssText = 'z-index: +999999999; width: 16777217.0px'; \
           p.getAttribute('style') === 'z-index: 999999999; width: 16777217px;'",
        ],
    );
}

#[test]
fn a_value_written_with_an_escape_is_kept_as_written() {
    // gosub_css3 serializes an identifier without its escapes: stored that way, `a\;color\:red`
    // would be a second declaration in the attribute
    check(
        "<body><p id=p>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.color = 'blue'; \
           p.style.animationName = 'a\\\\;color\\\\:red'; p.style.color === 'blue'",
            "p.style.animationName === 'a\\\\;color\\\\:red'",
            "p.style.setProperty('font-family', 'a\\\\,b', 'important'); p.style.fontFamily === 'a\\\\,b'",
            "p.style.cssText = 'animation-name: a\\\\\"b; color: red; width: 1px'; \
           p.style.length === 3 && p.style.color === 'red'",
            // a shorthand with an escape is not split into longhands that would lose it
            "p.style.animation = 'x\\\\;color\\\\:green 1s'; p.style.animationDuration = '2s'; \
           p.style.color === 'red' && p.style.animationDuration === '2s'",
            // an escape inside a string is gosub_css3's to write back
            "p.style.hyphenateCharacter = '\"\\\\2d\"'; p.style.hyphenateCharacter === '\"-\"'",
            // nor is a number past f64's range written as `inf`
            "p.style.left = '1e400px'; p.style.left === '1e400px'",
        ],
    );
}

#[test]
fn clearing_a_shorthand_that_gave_way_to_its_longhands_removes_them() {
    check(
        "<body><p id=a>x</p><p id=b>x</p><p id=c>x</p><p id=d>x</p></body>",
        &[
            "const a = document.getElementById('a'); a.style.margin = '1px'; a.style.marginTop = '2px'; \
           a.style.margin = ''; a.getAttribute('style') === ''",
            "const b = document.getElementById('b'); b.style.border = '1px solid red'; \
           b.style.borderTopColor = 'blue'; b.style.removeProperty('border') === '' && b.style.length === 0",
            "const c = document.getElementById('c'); c.style.overflow = 'hidden'; c.style.overflowY = 'auto'; \
           c.style.setProperty('overflow', ''); c.style.length === 0",
            "const d = document.getElementById('d'); d.style.padding = '5px'; d.style.removeProperty('padding-left'); \
           d.style.setProperty('padding', ''); d.style.length === 0",
            // a longhand outside the shorthand stays
            "a.style.width = '1px'; a.style.margin = '1px'; a.style.marginLeft = '0px'; \
           a.style.removeProperty('margin'); a.getAttribute('style') === 'width: 1px;'",
        ],
    );
}

#[test]
fn css_text_drops_the_declarations_the_grammar_does_not_match() {
    check(
        "<body><p id=p>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.cssText = 'width: red; height: 2PX; color: #0f0'; \
           p.style.cssText === 'height: 2px; color: rgb(0, 255, 0);'",
        ],
    );
}

#[test]
fn every_property_gosub_css3_knows_has_a_named_attribute() {
    check(
        "<body><p id=p>x</p></body>",
        &[
            "const p = document.getElementById('p'); 'accentColor' in p.style && 'accent-color' in p.style",
            "p.style.accentColor = 'red'; p.getAttribute('style') === 'accent-color: red;'",
            "p.style['accent-color'] = 'blue'; p.style.accentColor === 'blue'",
            "!Object.prototype.hasOwnProperty.call(p.style, 'accent-color')",
            "p.style.webkitLineClamp = '2'; p.style.getPropertyValue('-webkit-line-clamp') === '2'",
            // a legacy name alias sets the unprefixed property
            "p.style.cssText = ''; p.style.webkitAppearance = 'none'; p.style.webkitUserSelect = 'none'; \
             p.getAttribute('style') === 'appearance: none; user-select: none;'",
        ],
    );
}

#[test]
fn a_shorthand_sets_its_longhands() {
    check(
        "<body><p id=p>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.gap = '1px 2px'; \
             p.style.gap === '1px 2px' && p.style.rowGap === '1px' && p.style.columnGap === '2px'",
            "p.style.length === 2 && p.style.item(0) === 'row-gap' && p.style.item(1) === 'column-gap'",
            "p.style.rowGap = '3px'; p.getAttribute('style') === 'row-gap: 3px; column-gap: 2px;'",
            "p.style.gap = '4px'; p.getAttribute('style') === 'gap: 4px;'",
            "p.style.removeProperty('column-gap') === '4px' && p.getAttribute('style') === 'row-gap: 4px;'",
            "p.style.gap = '5px'; p.style.removeProperty('gap') === '5px' && p.style.length === 0",
        ],
    );
}

#[test]
fn css_supports_asks_what_an_at_supports_rule_asks() {
    check(
        "<body></body>",
        &[
            "typeof CSS === 'object' && !Object.keys(globalThis).includes('CSS')",
            "CSS.supports('display', 'grid') && CSS.supports('DISPLAY', 'grid') && !CSS.supports('width', 'red')",
            "CSS.supports('(display: grid)') && CSS.supports('display: grid') && !CSS.supports('(width: red)')",
            "CSS.supports('(width: 1px) and (not (width: red))') && !CSS.supports('width: red')",
            "!CSS.supports('width', '1px) or (color: red') && CSS.supports('--x', 'anything') && CSS.supports('--x', '')",
            "!CSS.supports('width', '1px; color: zzz') && !CSS.supports('width', '1px !important')",
            "!CSS.supports('width', '1px;') && !CSS.supports('--x', 'a;')",
            "!CSS.supports('width', '1px}') && !CSS.supports(' width', '1px') && !CSS.supports('no-such', '1px')",
            "Object.prototype.toString.call(CSS) === '[object CSS]'",
            "(() => { try { CSS.supports(); return false; } catch (e) { return e instanceof TypeError; } })()",
        ],
    );
}

#[test]
fn css_escape_serializes_an_identifier() {
    check(
        "<body></body>",
        &[
            "CSS.escape('a-b_c') === 'a-b_c' && CSS.escape('1a') === '\\\\31 a' && CSS.escape('-') === '\\\\-'",
            "CSS.escape('a b#c') === 'a\\\\ b\\\\#c' && CSS.escape('\\0') === '\\uFFFD' && CSS.escape(12) === '\\\\31 2'",
        ],
    );
}

#[test]
fn a_longhand_set_after_its_shorthand_in_the_block_replaces_the_one_there() {
    check(
        "<body><p id=p style='margin: 0; margin-top: 5px'>x</p><p id=q>y</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.marginTop = '9px'; p.style.marginTop === '9px'",
            "p.getAttribute('style').split('margin-top').length === 2 && p.style.marginLeft === '0px'",
            "const q = document.getElementById('q'); q.setAttribute('style', 'border: 1px solid red; border-top-color: blue'); \
             q.style.borderTopColor = 'green'; q.style.borderTopColor === 'green' && q.style.borderLeftColor === 'red'",
            "q.style.cssText = 'margin-top: 5px; margin: 1px'; q.style.marginTop === '1px' && q.style.length === 4",
            "q.style.marginTop = '9px'; q.style.marginTop === '9px' && q.style.marginBottom === '1px' \
             && q.getAttribute('style').split('margin-top').length === 2",
        ],
    );
}

#[test]
fn a_shorthand_gives_way_to_its_longhands_with_its_priority() {
    check(
        "<body><p id=p>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.setProperty('border', '1px solid red', 'important'); \
             p.style.getPropertyPriority('border-top-color') === 'important' && p.style.length === 12",
            "p.style.borderTopColor = 'blue'; p.style.borderTopColor === 'blue' \
             && p.style.getPropertyPriority('border-top-color') === '' && p.style.borderRightColor === 'red' \
             && p.style.getPropertyValue('border') === ''",
            "p.style = 'width: red; height: 1PX'; p.getAttribute('style') === 'height: 1px;'",
        ],
    );
}

/// A shorthand with a `var()` in it has no longhand values until the variable is substituted, so
/// it stays as written when a longhand under it changes: split, it would store the initial
/// values of the longhands instead.
#[test]
fn a_shorthand_with_a_var_reference_is_not_split() {
    check(
        "<body><p id=p>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.flex = 'var(--f)'; p.style.flexGrow === ''",
            "p.style.flexGrow = '2'; p.getAttribute('style') === 'flex: var(--f); flex-grow: 2;'",
            "p.style.flexGrow === '2' && p.style.flexShrink === ''",
            "p.style.removeProperty('flex-grow') === '2' && p.getAttribute('style') === 'flex: var(--f);'",
            "p.style = 'margin: 1px var(--m)'; p.style.marginTop = '3px'; \
             p.getAttribute('style') === 'margin: 1px var(--m); margin-top: 3px;'",
            "p.style = ''; p.style.setProperty('border', 'var(--b)', 'important'); p.style.borderTopColor = 'blue'; \
             p.getAttribute('style') === 'border: var(--b) !important; border-top-color: blue;'",
            "p.style.getPropertyPriority('border-left-color') === 'important' && p.style.borderLeftColor === ''",
        ],
    );
}

/// The parser recovers from junk after a value by dropping it; the value is not one of the
/// property's then, and is refused whole.
#[test]
fn a_value_with_junk_after_it_is_refused() {
    check(
        "<body><p id=p style='width: 1px'>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.width = '2px ?'; p.style.width === '1px'",
            "p.style.setProperty('width', '2px @'); p.style.width === '1px'",
            "p.style.margin = '1px ?'; p.style.margin === ''",
            "p.style.setProperty('--x', 'a ?'); p.style.getPropertyValue('--x') === 'a ?'",
            "p.style.cssText = 'width: 3px ?; color: red'; p.getAttribute('style') === 'color: red;'",
            "!CSS.supports('width', '2px ?') && !CSS.supports('width', '2px $x') && !CSS.supports('width: 2px ?')",
        ],
    );
}

#[test]
fn css_supports_is_false_for_a_condition_that_does_not_parse() {
    check(
        "<body></body>",
        &[
            "!CSS.supports('(display: grid) garbage') && !CSS.supports('not') && !CSS.supports('(not)')",
            "!CSS.supports('(display: grid) and') && !CSS.supports('((display: grid) junk)')",
            "!CSS.supports('(display: grid) and (color: red) or (width: 1px)')",
            "!CSS.supports('(display: grid) and not (width: red)') && !CSS.supports('not ((display: grid) ])')",
            "CSS.supports('not (foo: bar)') && CSS.supports('(display: grid) and (not (width: red))')",
            "CSS.supports(' (display: grid) ') && CSS.supports('display: grid') && CSS.supports('not foo(1)')",
        ],
    );
}

#[test]
fn css_supports_takes_an_empty_custom_property_in_a_condition() {
    check(
        "<body></body>",
        &[
            "CSS.supports('(--x:)') && CSS.supports('(--x: )') && CSS.supports('--x:')",
            "CSS.supports('--x', '') && !CSS.supports('(width:)') && !CSS.supports('width', '')",
        ],
    );
}

/// A custom property's name is anything after `--` (css-conditional-3 7.1), not text to parse.
#[test]
fn css_supports_takes_any_custom_property_name() {
    check(
        "<body></body>",
        &[
            "CSS.supports('--a:b', 'red') && CSS.supports('--a', 'red') && CSS.supports('--a}', 'red')",
            "!CSS.supports('--a:b', 'red;') && !CSS.supports('--a:b', 'red}')",
        ],
    );
}
