use proc_macro2::TokenStream;

use crate::expand;
use crate::parse::{camel_case, Definition};

fn tokens(source: &str) -> TokenStream {
    match source.parse() {
        Ok(tokens) => tokens,
        Err(e) => panic!("bad test input: {e}"),
    }
}

/// The expansion, as text.
fn expansion(attr: &str, item: &str) -> String {
    expand(Definition::Interface, tokens(attr), tokens(item)).to_string()
}

/// The expansion of a `#[namespace]`, as text.
fn namespace_expansion(attr: &str, item: &str) -> String {
    expand(Definition::Namespace, tokens(attr), tokens(item)).to_string()
}

/// Asserts that the expansion fails with `message`, and still holds the block.
fn fails(attr: &str, item: &str, message: &str) {
    check_fails(&expansion(attr, item), message);
}

/// As [`fails`], for a `#[namespace]`.
fn namespace_fails(attr: &str, item: &str, message: &str) {
    check_fails(&namespace_expansion(attr, item), message);
}

fn check_fails(out: &str, message: &str) {
    assert!(out.contains("compile_error"), "expanded without error: {out}");
    assert!(out.contains(message), "no {message:?} in {out}");
    assert!(out.contains("impl Element"), "the block is gone: {out}");
}

#[test]
fn camel_case_of_rust_names() {
    assert_eq!(camel_case("tag_name"), "tagName");
    assert_eq!(camel_case("get_element_by_id"), "getElementById");
    assert_eq!(camel_case("log"), "log");
    assert_eq!(camel_case("count_reset"), "countReset");
    assert_eq!(camel_case("_private"), "private");
}

#[test]
fn a_block_expands_and_loses_the_macro_attributes() {
    let out = expansion(
        "extends = Node",
        r#"impl Element {
            #[attribute]
            #[legacy_unforgeable]
            fn id(this: &NodeData) -> String { this.id() }
            fn set_id(this: &NodeData, value: String) {}
            #[operation(name = "getAttributeNames")]
            #[inline]
            fn attribute_names(this: &NodeData, #[optional] filter: Option<String>, #[variadic] rest: Vec<u32>) {}
            #[static_operation]
            fn r#type() -> u32 { 1 }
            #[constant]
            const ELEMENT_NODE: u16 = 1;
        }"#,
    );
    assert!(!out.contains("compile_error"), "{out}");
    for attr in [
        "attribute",
        "legacy_unforgeable",
        "operation",
        "optional",
        "variadic",
        "static_operation",
        "constant",
    ] {
        assert!(!out.contains(&format!("# [{attr}")), "#[{attr}] left in {out}");
    }
    // other attributes stay
    assert!(out.contains("# [inline]"), "{out}");
    assert!(out.contains(r#"("getAttributeNames""#), "{out}");
    assert!(out.contains(r#"("type""#), "{out}");
    assert!(out.contains("PARENT"), "{out}");
    assert!(out.contains("flags : UNFORGEABLE"), "{out}");
}

#[test]
fn reserved_extended_attributes_are_errors() {
    for (attr, idl) in [
        ("#[ce_reactions]", "CEReactions"),
        ("#[replaceable]", "Replaceable"),
        ("#[put_forwards = \"cssText\"]", "PutForwards"),
        ("#[new_object]", "NewObject"),
    ] {
        fails(
            "",
            &format!("impl Element {{ #[attribute(readonly)] {attr} fn style(&self) -> u32 {{ 0 }} }}"),
            &format!("[{idl}] is not supported yet"),
        );
    }
    fails(
        "",
        "impl Element { #[operation] fn f(&self, #[clamp] x: u8) {} }",
        "[Clamp] is not supported yet",
    );
    fails(
        "",
        "impl Element { #[constant] #[replaceable] const X: u8 = 1; }",
        "[Replaceable] is not supported yet",
    );
}

#[test]
fn overloads_and_duplicates_are_errors() {
    fails(
        "",
        r#"impl Element {
            #[operation(name = "f")] fn a(&self) {}
            #[operation(name = "f")] fn b(&self, x: u32) {}
        }"#,
        "`f`: overloads are not supported yet",
    );
    fails(
        "",
        r#"impl Element {
            #[attribute(readonly)] fn f(&self) -> u32 { 0 }
            #[operation(name = "f")] fn g(&self) {}
        }"#,
        "`f` is defined twice",
    );
    fails(
        "",
        r#"impl Element {
            #[constructor] fn a() -> Self { Element }
            #[constructor] fn b(x: u32) -> Self { Element }
        }"#,
        "constructor overloads are not supported yet",
    );
}

#[test]
fn attributes_need_a_setter_or_readonly() {
    fails(
        "",
        "impl Element { #[attribute] fn id(&self) -> String { String::new() } }",
        "attribute `id` needs a setter `fn set_id`",
    );
    fails(
        "",
        "impl Element { #[attribute] fn id(&self) -> String { String::new() } \
         #[operation] fn set_id(&self, v: String) {} }",
        "an attribute's setter is a plain method",
    );
    fails(
        "",
        "impl Element { #[attribute] fn id(&self) -> String { String::new() } fn set_id(&self) {} }",
        "a setter takes the receiver, the scope if it needs it, and one required argument",
    );
    fails(
        "",
        "impl Element { #[attribute(readonly)] fn id(&self, x: u32) -> u32 { x } }",
        "an attribute getter takes no arguments",
    );
}

#[test]
fn receivers_are_checked() {
    fails(
        "data = NodeData",
        "impl Element { #[operation] fn f(&self) {} }",
        "`&self` is the receiver of an interface that is its own data",
    );
    fails(
        "",
        "impl Element { #[operation] fn f(&mut self) {} }",
        "the receiver is `&self`",
    );
    fails(
        "",
        "impl Element { #[operation] fn f() {} }",
        "a regular member takes the receiver",
    );
    fails(
        "",
        "impl Element { #[operation] fn f(x: u32) {} }",
        "the first argument of a regular member is the receiver",
    );
    fails(
        "",
        "impl Element { #[static_operation] fn f(&self) {} }",
        "has no receiver",
    );
    fails(
        "",
        "impl Element { #[constructor] fn f(&self) -> Self { Element } }",
        "has no receiver",
    );
}

#[test]
fn new_target_is_for_a_constructor_and_an_object() {
    let out = expansion(
        "",
        "impl Element { #[constructor] fn c<'s, R: Runtime>(s: &mut R::Scope<'s>, #[new_target] t: R::Object<'s>) -> JsResult<R::Object<'s>> { Ok(t) } }",
    );
    assert!(out.contains("new_target ()"), "{out}");
    assert!(!out.contains("# [new_target]"), "{out}");
    fails(
        "",
        "impl Element { #[static_operation] fn f<'s, R: Runtime>(#[new_target] t: R::Object<'s>) {} }",
        "#[new_target] is for a constructor",
    );
    fails(
        "",
        "impl Element { #[constructor] fn c<'s, R: Runtime>(#[new_target] t: R::Value<'s>) -> Self { Element } }",
        "#[new_target] takes new.target as an object",
    );
    fails(
        "",
        "impl Element { #[attribute] fn value(&self) -> u32 { 0 } \
         fn set_value<'s, R: Runtime>(&self, #[new_target] t: R::Object<'s>, v: u32) {} }",
        "#[new_target] is for a constructor",
    );
}

#[test]
fn arguments_are_checked() {
    fails(
        "",
        "impl Element { #[operation] fn f(&self, #[optional] a: Option<u32>, b: u32) {} }",
        "a required argument cannot follow an optional one",
    );
    fails(
        "",
        "impl Element { #[operation] fn f(&self, #[variadic] a: Vec<u32>, b: u32) {} }",
        "the variadic argument is the last one",
    );
    fails(
        "",
        "impl Element { #[operation] fn f(&self, #[variadic] a: u32) {} }",
        "a #[variadic] argument is a Vec<T>",
    );
    for ty in [
        "Vec<R::Value<'s>>",
        "Option<Vec<R::Object<'s>>>",
        "Vec<Option<R::Function<'s>>>",
        "Vec<Vec<R::Value<'s>>>",
        "Option<Vec<Vec<R::Object<'s>>>>",
        "Vec<Option<Vec<R::Value<'s>>>>",
        "Vec<std::option::Option<R::Object<'s>>>",
        "Vec<core::option::Option<R::Value<'s>>>",
    ] {
        fails(
            "",
            &format!("impl Element {{ #[operation] fn f<'s, R: Runtime>(&self, a: {ty}) {{}} }}"),
            "a sequence of handles (sequence<any>, sequence<object>) is not supported yet",
        );
    }
    fails(
        "",
        "impl Element { #[operation] fn f<'s, R: Runtime>(&self, #[variadic] a: Vec<Vec<R::Value<'s>>>) {} }",
        "a sequence of handles (sequence<any>, sequence<object>) is not supported yet",
    );
    fails(
        "",
        "impl Element { #[operation] fn f<'s, R: Runtime>(&self, a: std::vec::Vec<R::Value<'s>>) {} }",
        "a sequence of handles (sequence<any>, sequence<object>) is not supported yet",
    );
    // another type named `Vec` or `Option` is left to its own `FromJs`
    for ty in ["custom::Vec<R::Value<'s>>", "Vec<custom::Option<R::Value<'s>>>"] {
        let out = expansion(
            "",
            &format!("impl Element {{ #[operation] fn f<'s, R: Runtime>(&self, a: {ty}) {{}} }}"),
        );
        assert!(!out.contains("compile_error"), "{ty}: {out}");
    }
    fails(
        "",
        "impl Element { #[operation] fn f(&self, #[optional] a: u32) {} }",
        "an #[optional] argument without a default is an Option<T>",
    );
    fails(
        "",
        "impl Element { #[operation] fn f<'s, R: Runtime, T>(&self, s: &mut R::Scope<'s>) {} }",
        "a member is generic over the runtime only",
    );
    fails(
        "",
        "impl Element { #[operation] fn f<'s>(&self, s: &mut V8::Scope<'s>) {} }",
        "a member that takes the scope is generic over the runtime",
    );
    fails(
        "",
        "impl Element { #[operation] fn f(&self) -> Result<u32, String> { Ok(1) } }",
        "a member throws with Result<T, Thrown> or JsResult<T>",
    );
    fails(
        "",
        "impl Element { #[operation] async fn f(&self) {} }",
        "a member is not async",
    );
}

#[test]
fn extended_attributes_are_checked() {
    fails(
        "",
        "impl Element { #[attribute] #[same_object(cache = c)] fn f(&self) -> u32 { 0 } \
         fn set_f(&self, v: u32) {} }",
        "[SameObject] is for readonly regular attributes",
    );
    fails(
        "",
        "impl Element { #[attribute(readonly)] #[same_object] fn f(&self) -> u32 { 0 } }",
        "#[same_object(cache = field)]",
    );
    fails(
        "",
        "impl Element { #[static_operation] #[legacy_unforgeable] fn f() {} }",
        "[LegacyUnforgeable] is for regular attributes and operations",
    );
    fails(
        "",
        "impl Element { #[legacy_unforgeable] fn f(&self) {} }",
        "an extended attribute needs a member",
    );
    fails(
        "",
        "impl Element { #[constant] const X: &str = \"x\"; }",
        "a WebIDL constant is a boolean or a number",
    );
    fails(
        "",
        "impl Element { #[constant] #[legacy_unforgeable] const X: u8 = 1; }",
        "a constant takes no other member or extended attribute",
    );
    for attr in ["#[static_attribute]", "#[static_operation]", "#[constructor]"] {
        fails(
            "",
            &format!("impl Element {{ #[constant] {attr} const X: u8 = 1; }}"),
            "a constant takes no other member or extended attribute",
        );
    }
}

#[test]
fn interface_arguments_are_checked() {
    fails("parent = Node", "impl Element {}", "unknown interface argument");
    let out = expansion("", "impl Display for Element {}");
    assert!(out.contains("#[interface] goes on an inherent impl block"), "{out}");
    let out = expansion("", "impl Element<u8> {}");
    assert!(out.contains("an interface is a named type without parameters"), "{out}");
}

#[test]
fn a_block_that_is_no_interface_loses_the_macro_attributes() {
    let block = "{ #[operation] #[legacy_unforgeable] fn f(&self, #[optional] x: Option<u32>) {} \
                 #[constant] const X: u8 = 1; }";
    for (head, error) in [
        (
            "impl Display for Element",
            "#[interface] goes on an inherent impl block",
        ),
        ("impl Element<u8>", "an interface is a named type without parameters"),
    ] {
        let out = expansion("", &format!("{head} {block}"));
        assert!(out.contains(error), "{out}");
        for attr in ["operation", "legacy_unforgeable", "optional", "constant"] {
            assert!(!out.contains(&format!("# [{attr}")), "#[{attr}] left in {out}");
        }
    }
}

#[test]
fn an_argument_of_a_member_is_not_under_cfg() {
    fails(
        "",
        "impl Element { #[operation] fn f(&self, #[cfg(test)] x: u32) {} }",
        "an argument of a member is not under #[cfg]",
    );
    fails(
        "",
        "impl Element { #[attribute] fn f(&self) -> u32 { 0 } fn set_f(&self, #[cfg(test)] v: u32) {} }",
        "an argument of a member is not under #[cfg]",
    );
    fails(
        "",
        "impl Element { #[operation] fn f(&self, #[cfg_attr(test, cfg(test))] x: u32) {} }",
        "an argument of a member is not under #[cfg]",
    );
    // a cfg_attr that gives no cfg is not one
    let out = expansion(
        "",
        "impl Element { #[operation] fn f(&self, #[cfg_attr(test, allow(unused))] x: u32) {} }",
    );
    assert!(!out.contains("compile_error"), "{out}");
    // a plain method is not bound, and may
    let out = expansion("", "impl Element { fn helper(&self, #[cfg(test)] x: u32) {} }");
    assert!(!out.contains("compile_error"), "{out}");
}

#[test]
fn all_errors_are_reported_at_once() {
    let out = expansion(
        "",
        r#"impl Element {
            #[attribute] fn id(&self) -> String { String::new() }
            #[operation] #[ce_reactions] fn f(&self) {}
        }"#,
    );
    assert!(out.contains("needs a setter"), "{out}");
    assert!(out.contains("[CEReactions] is not supported yet"), "{out}");
}

#[test]
fn the_receiver_object_is_an_object_of_a_regular_member() {
    let out = expansion(
        "",
        "impl Element { #[operation] fn f<'s, R: Runtime>(&self, #[this] object: R::Object<'s>, x: u32) {} }",
    );
    assert!(!out.contains("compile_error"), "{out}");
    assert!(out.contains("this_object"), "{out}");
    // the attribute is gone from the method, and the receiver object is not a JS argument
    assert!(!out.contains("# [this]"), "{out}");
    assert!(out.contains("at least 1 argument required"), "{out}");

    fails(
        "",
        "impl Element { #[static_operation] fn f<'s, R: Runtime>(#[this] object: R::Object<'s>) {} }",
        "a static member or constructor has no receiver",
    );
    fails(
        "",
        "impl Element { #[operation] fn f<'s, R: Runtime>(&self, #[this] object: R::Value<'s>) {} }",
        "#[this] takes the receiver as an object",
    );
    fails(
        "",
        "impl Element { #[operation] fn f<'s, R: Runtime>(&self, #[this] a: R::Object<'s>, #[this] b: R::Object<'s>) {} }",
        "the receiver object is taken once",
    );
    fails(
        "",
        "impl Element { #[operation] fn f<'s, R: Runtime>(&self, #[this] #[optional] a: R::Object<'s>) {} }",
        "the receiver object is not a JS argument",
    );
    namespace_fails(
        "",
        "impl Element { #[operation] fn f<'s, R: Runtime>(&self, #[this] object: R::Object<'s>) {} }",
        "a namespace member has no receiver object",
    );
}

#[test]
fn argument_attributes_are_only_for_js_arguments() {
    fails(
        "",
        "impl Element { #[operation] fn f<'s, R: Runtime>(&self, #[clamp] s: &mut R::Scope<'s>) {} }",
        "the scope is not a JS argument",
    );
    fails(
        "",
        "impl Element { #[operation] fn f<'s, R: Runtime>(&self, #[optional] s: &mut R::Scope<'s>) {} }",
        "the scope is not a JS argument",
    );
    fails(
        "extends = Node",
        "impl Element { #[operation] fn f(#[variadic] this: &NodeData) {} }",
        "the receiver is not a JS argument",
    );
    for member in ["#[operation]", "#[static_operation]"] {
        let out = expansion("", &format!("impl Element {{ {member} fn f(#[optional] &self) {{}} }}"));
        assert!(out.contains("the receiver is not a JS argument"), "{out}");
        assert!(!out.contains("# [optional"), "#[optional] left in {out}");
    }
}

#[test]
fn argument_attributes_on_a_plain_method_are_errors() {
    for attr in [
        "#[optional]",
        "#[optional(default = 1)]",
        "#[variadic]",
        "#[clamp]",
        "#[enforce_range]",
    ] {
        fails(
            "",
            &format!("impl Element {{ fn helper(&self, {attr} x: u32) {{}} }}"),
            "an argument of a method that is no member or setter is not a JS argument",
        );
    }
    fails(
        "",
        "impl Element { fn helper(x: u32, #[variadic] rest: Vec<u32>) {} }",
        "an argument of a method that is no member or setter is not a JS argument",
    );
    let out = expansion("", "impl Element { fn helper(#[clamp] &self) {} }");
    assert!(
        out.contains("an argument of a method that is no member or setter is not a JS argument"),
        "{out}"
    );
    assert!(!out.contains("# [clamp"), "#[clamp] left in {out}");
    // other attributes on a plain method's arguments stay, without an error
    let out = expansion("", "impl Element { fn helper(&self, #[allow(unused)] x: u32) {} }");
    assert!(!out.contains("compile_error"), "{out}");
    assert!(out.contains("# [allow (unused)]"), "{out}");
}

#[test]
fn a_static_and_a_regular_operation_may_share_a_name_and_nothing_else() {
    let out = expansion(
        "",
        "impl Element { #[operation] fn f(&self) {} #[static_operation(name = \"f\")] fn g() {} }",
    );
    assert!(!out.contains("compile_error"), "{out}");
    fails(
        "",
        "impl Element { #[static_operation] fn f() {} #[static_operation(name = \"f\")] fn g() {} }",
        "`f`: overloads are not supported yet",
    );
    fails(
        "",
        "impl Element { #[attribute(readonly)] fn f(&self) -> u32 { 0 } \
         #[static_attribute(readonly, name = \"f\")] fn g() -> u32 { 0 } }",
        "`f` is defined twice",
    );
    fails(
        "",
        "impl Element { #[attribute(readonly)] fn f(&self) -> u32 { 0 } \
         #[static_operation(name = \"f\")] fn g() {} }",
        "`f` is defined twice",
    );
}

#[test]
fn a_setter_returns_nothing_and_is_configured_as_its_getter() {
    fails(
        "",
        "impl Element { #[attribute] fn f(&self) -> u32 { 0 } fn set_f(&self, v: u32) -> bool { false } }",
        "a setter returns nothing",
    );
    let out = expansion(
        "",
        "impl Element { #[attribute] fn f(&self) -> u32 { 0 } \
         fn set_f<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, v: u32) -> JsResult<()> { Ok(()) } }",
    );
    assert!(!out.contains("compile_error"), "{out}");
    fails(
        "",
        "impl Element { #[cfg(test)] #[attribute] fn f(&self) -> u32 { 0 } fn set_f(&self, v: u32) {} }",
        "a setter is configured as its getter",
    );
    let out = expansion(
        "",
        "impl Element { #[cfg(test)] #[attribute] fn f(&self) -> u32 { 0 } \
         #[cfg(test)] fn set_f(&self, v: u32) {} }",
    );
    assert!(!out.contains("compile_error"), "{out}");
}

#[test]
fn a_raw_setter_name_is_the_setter() {
    let out = expansion(
        "",
        "impl Element { #[attribute] fn r#loop(&self) -> u32 { 0 } fn r#set_loop(&self, v: u32) {} }",
    );
    assert!(!out.contains("compile_error"), "{out}");
    fails(
        "",
        "impl Element { #[attribute] fn f(&self) -> u32 { 0 } #[operation] fn r#set_f(&self, v: u32) {} }",
        "an attribute's setter is a plain method, not a member",
    );
}

#[test]
fn the_setter_is_the_one_configured_as_its_getter() {
    let out = expansion(
        "",
        "impl Element { #[cfg(unix)] #[attribute] fn f(&self) -> u32 { 0 } \
         #[cfg(unix)] fn set_f(&self, v: u32) {} \
         #[cfg(not(unix))] fn set_f(&self, v: u32) {} }",
    );
    assert!(!out.contains("compile_error"), "{out}");
    fails(
        "",
        "impl Element { #[cfg(unix)] #[attribute] fn f(&self) -> u32 { 0 } \
         #[cfg(windows)] fn set_f(&self, v: u32) {} \
         #[cfg(not(unix))] fn set_f(&self, v: u32) {} }",
        "a setter is configured as its getter",
    );
    // a member of the setter's name under other #[cfg]s is not the setter
    let out = expansion(
        "",
        "impl Element { #[cfg(unix)] #[attribute] fn f(&self) -> u32 { 0 } \
         #[cfg(unix)] fn set_f(&self, v: u32) {} \
         #[cfg(not(unix))] #[operation] fn set_f(&self) {} }",
    );
    assert!(!out.contains("compile_error"), "{out}");
    fails(
        "",
        "impl Element { #[cfg(unix)] #[attribute] fn f(&self) -> u32 { 0 } \
         #[cfg(unix)] fn set_f(&self, v: u32) {} \
         #[cfg(not(unix))] fn set_f(&self, #[optional] v: Option<u32>) {} }",
        "an argument of a method that is no member or setter is not a JS argument",
    );
}

#[test]
fn members_of_one_name_clash_only_where_both_are_configured_in() {
    let out = expansion(
        "",
        "impl Element { #[cfg(test)] #[operation(name = \"f\")] fn a(&self) {} \
         #[cfg(not(test))] #[operation(name = \"f\")] fn b(&self) {} }",
    );
    let gated =
        "# [cfg (all (not (test) , test))] :: std :: compile_error ! (\"`f`: overloads are not supported yet\")";
    assert!(out.contains(gated), "{out}");
    assert_eq!(out.matches("compile_error").count(), 1, "{out}");
    fails(
        "",
        "impl Element { #[cfg(test)] #[operation(name = \"f\")] fn a(&self) {} \
         #[cfg(test)] #[operation(name = \"f\")] fn b(&self) {} }",
        "`f`: overloads are not supported yet",
    );
}

#[test]
fn a_cfg_attr_that_gives_a_cfg_configures_the_binding() {
    let out = expansion(
        "",
        "impl Element { #[cfg_attr(unix, cfg(windows))] #[operation] fn f(&self) {} \
         #[cfg_attr(unix, cfg(windows))] #[constant] const X: u8 = 1; \
         #[cfg_attr(unix, cfg_attr(test, cfg(a), cfg(b)))] #[constructor] fn new() -> Self { Element } }",
    );
    assert!(!out.contains("compile_error"), "{out}");
    let gate = "# [cfg (any (not (unix) , all (windows)))]";
    assert!(out.contains(&format!("{gate} fn op_f")), "{out}");
    assert!(
        out.contains(&format!("{gate} :: gosub_js :: Member :: operation (\"f\"")),
        "{out}"
    );
    assert!(
        out.contains(&format!("{gate} :: gosub_js :: Member :: constant (\"X\"")),
        "{out}"
    );
    assert!(
        out.contains("# [cfg (any (not (unix) , all (any (not (test) , all (a , b)))))] const CONSTRUCTOR"),
        "{out}"
    );
    // one that gives no cfg is not a gate
    let out = expansion(
        "",
        "impl Element { #[cfg_attr(unix, inline)] #[operation] fn f(&self) {} }",
    );
    assert!(out.contains("fn op_f"), "{out}");
    assert!(!out.contains("# [cfg ("), "{out}");
}

#[test]
fn constructors_clash_only_where_both_are_configured_in() {
    let out = expansion(
        "",
        "impl Element { #[cfg(test)] #[constructor] fn a() -> Self { Element } \
         #[cfg(not(test))] #[constructor] fn b(x: u32) -> Self { Element } }",
    );
    let gated =
        "# [cfg (all (not (test) , test))] :: std :: compile_error ! (\"constructor overloads are not supported yet\")";
    assert!(out.contains(gated), "{out}");
    assert_eq!(out.matches("compile_error").count(), 1, "{out}");
    // each is bound where it is configured in
    assert!(out.contains("# [cfg (test)] const CONSTRUCTOR"), "{out}");
    assert!(out.contains("# [cfg (not (test))] const CONSTRUCTOR"), "{out}");
    fails(
        "",
        "impl Element { #[cfg(test)] #[constructor] fn a() -> Self { Element } \
         #[cfg(test)] #[constructor] fn b(x: u32) -> Self { Element } }",
        "constructor overloads are not supported yet",
    );
    // one without a #[cfg] clashes wherever the other is configured in
    let out = expansion(
        "",
        "impl Element { #[constructor] fn a() -> Self { Element } \
         #[cfg(test)] #[constructor] fn b(x: u32) -> Self { Element } }",
    );
    assert!(
        out.contains(
            "# [cfg (all (test))] :: std :: compile_error ! (\"constructor overloads are not supported yet\")"
        ),
        "{out}"
    );
}

#[test]
fn same_object_is_for_object_attributes() {
    for ret in [
        "bool",
        "u32",
        "String",
        "DomString",
        "JsResult<f64>",
        "Option<String>",
        "JsResult<Option<DomString>>",
        "&'static str",
        "()",
    ] {
        fails(
            "",
            &format!("impl Element {{ #[attribute(readonly)] #[same_object(cache = c)] fn f(&self) -> {ret} {{ todo!() }} }}"),
            "[SameObject] is for attributes of an object type, not a primitive",
        );
    }
    for ret in [
        "R::Value<'s>",
        "JsResult<R::Value<'s>>",
        "Result<<R as Runtime>::Value<'s>, Thrown>",
        "R::Function<'s>",
        "R::String<'s>",
        "R::Promise<'s>",
    ] {
        fails(
            "",
            &format!(
                "impl Element {{ #[attribute(readonly)] #[same_object(cache = c)] \
                 fn f<'s, R: Runtime>(&self, s: &mut R::Scope<'s>) -> {ret} {{ todo!() }} }}"
            ),
            "[SameObject] is for attributes of an object type; of the runtime's handles, that is R::Object",
        );
    }
    for ret in ["R::Object<'s>", "JsResult<R::Object<'s>>", "<R as Runtime>::Object<'s>"] {
        let out = expansion(
            "",
            &format!(
                "impl Element {{ #[attribute(readonly)] #[same_object(cache = c)] \
                 fn f<'s, R: Runtime>(&self, s: &mut R::Scope<'s>) -> {ret} {{ todo!() }} }}"
            ),
        );
        assert!(!out.contains("compile_error"), "{out}");
    }
}

#[test]
fn same_object_is_not_for_a_nullable_attribute() {
    for ret in [
        "Option<R::Object<'s>>",
        "JsResult<Option<R::Object<'s>>>",
        "Result<Option<R::Value<'s>>, Thrown>",
        "Option<Style>",
    ] {
        fails(
            "",
            &format!(
                "impl Element {{ #[attribute(readonly)] #[same_object(cache = c)] \
                 fn f<'s, R: Runtime>(&self, s: &mut R::Scope<'s>) -> {ret} {{ todo!() }} }}"
            ),
            "[SameObject] is for attributes of an object type, not a nullable one",
        );
    }
    let out = expansion(
        "",
        "impl Element { #[attribute(readonly)] #[same_object(cache = c)] fn f(&self) -> Style { todo!() } }",
    );
    assert!(!out.contains("compile_error"), "{out}");
}

#[test]
fn an_interface_type_is_not_named_like_the_runtime_parameter() {
    let out = expansion("", "impl R { #[operation] fn f(&self) {} }");
    assert!(out.contains("compile_error"), "{out}");
    assert!(out.contains("an interface type is not named `R`"), "{out}");
    let out = expansion("", "impl self::R { #[operation] fn f(&self) {} }");
    assert!(!out.contains("compile_error"), "{out}");
}

/// The `#[derive(Trace)]` expansion of `item`, as text, or its error.
fn derived(item: &str) -> String {
    let input: syn::DeriveInput = match syn::parse_str(item) {
        Ok(input) => input,
        Err(e) => panic!("bad test input: {e}"),
    };
    match crate::trace::derive(input) {
        Ok(out) => out.to_string(),
        Err(e) => e.to_compile_error().to_string(),
    }
}

#[test]
fn derived_trace_reports_each_field_but_the_skipped_ones() {
    let out = derived("struct Data<R: Runtime> { a: Traced<R>, #[trace(skip)] b: Foreign, c: Vec<Traced<R>> }");
    assert!(out.contains("a : ref __field0"), "{out}");
    assert!(!out.contains("__field1"), "{out}");
    assert!(out.contains("c : ref __field2"), "{out}");

    let out = derived("struct Pair<R: Runtime>(Traced<R>, #[trace(skip)] Foreign, Traced<R>);");
    assert!(out.contains("0 : ref __field0"), "{out}");
    assert!(!out.contains("__field1"), "{out}");
    assert!(out.contains("2 : ref __field2"), "{out}");

    let out =
        derived("enum Choice<R: Runtime> { None, One(Traced<R>), Two { a: Traced<R>, #[trace(skip)] b: Foreign } }");
    assert!(out.contains("Self :: None { .. }"), "{out}");
    assert!(out.contains("Self :: One { 0 : ref __field0"), "{out}");
    assert!(out.contains("Self :: Two { a : ref __field0 , .. }"), "{out}");
}

#[test]
fn derived_trace_is_for_the_runtime_parameter_or_any_runtime() {
    let out = derived("struct Data<R: Runtime> { a: Traced<R> }");
    assert!(out.contains(":: gosub_js :: Trace < R > for Data < R >"), "{out}");
    let out = derived("struct Data<Rt> where Rt: gosub_js::Runtime { a: Traced<Rt> }");
    assert!(out.contains(":: gosub_js :: Trace < Rt > for Data < Rt >"), "{out}");
    let out = derived("struct Data { a: u32 }");
    assert!(out.contains("__R : :: gosub_js :: Runtime"), "{out}");
    assert!(out.contains(":: gosub_js :: Trace < __R > for Data"), "{out}");
    // nothing to report: the tracer is unused
    let out = derived("struct Unit;");
    assert!(out.contains("_tracer"), "{out}");
}

#[test]
fn derived_trace_adds_a_runtime_parameter_the_type_does_not_have() {
    let out = derived("struct Data<__R, const __R1: usize> { a: [__R; __R1] }");
    assert!(out.contains("__R2 : :: gosub_js :: Runtime"), "{out}");
    assert!(out.contains("__R : :: gosub_js :: Trace < __R2 >"), "{out}");
    assert!(
        out.contains(":: gosub_js :: Trace < __R2 > for Data < __R , __R1 >"),
        "{out}"
    );
}

#[test]
fn derived_trace_bounds_the_type_parameters_of_reported_fields() {
    let out = derived("struct Pair<A, B> { a: Vec<A>, #[trace(skip)] b: B }");
    assert!(out.contains("A : :: gosub_js :: Trace < __R >"), "{out}");
    assert!(!out.contains("B : :: gosub_js :: Trace"), "{out}");
}

#[test]
fn derived_trace_has_slots_when_a_reported_field_has() {
    let out = derived("struct Data<R: Runtime> { a: Traced<R>, #[trace(skip)] b: Foreign, c: u32 }");
    assert!(
        out.contains(
            "const SLOTS : bool = false || < Traced < R > as :: gosub_js :: Trace < R >> :: SLOTS || < u32 as :: gosub_js :: Trace < R >> :: SLOTS ;"
        ),
        "{out}"
    );
    let out = derived("struct Unit;");
    assert!(out.contains("const SLOTS : bool = false ;"), "{out}");
}

#[test]
fn no_slots_says_slots_and_checks_each_field() {
    let out = derived("#[trace(no_slots)] struct Node { name: String, #[trace(skip)] f: Foreign, next: Vec<Node> }");
    assert!(out.contains("const SLOTS : bool = false ;"), "{out}");
    assert!(
        out.contains("assert ! (! < String as :: gosub_js :: Trace < __R >> :: SLOTS"),
        "{out}"
    );
    assert!(
        out.contains("assert ! (! < Vec < Node > as :: gosub_js :: Trace < __R >> :: SLOTS"),
        "{out}"
    );
    assert!(!out.contains("Foreign as"), "{out}");
    let out = derived("#[trace(slots)] struct Node { a: u32 }");
    assert!(out.contains("on the type only #[trace(no_slots)] exists"), "{out}");
    let out = derived("#[trace()] struct Node { a: u32 }");
    assert!(out.contains("an empty #[trace()]"), "{out}");
}

#[test]
fn derived_trace_refuses_a_drop_impl() {
    let out = derived("struct Data<R: Runtime> where R: Clone { a: Traced<R> }");
    assert!(
        out.contains("impl < T : :: core :: ops :: Drop > MustNotImplDrop for T { }"),
        "{out}"
    );
    // for the type as written: the runtime parameter the derive may add is not in it
    assert!(
        out.contains("impl < R : Runtime > MustNotImplDrop for Data < R > where R : Clone { }"),
        "{out}"
    );
    let out = derived("struct Data { a: u32 }");
    assert!(out.contains("impl MustNotImplDrop for Data { }"), "{out}");
}

#[test]
fn derived_trace_is_not_for_a_union() {
    let out = derived("union U { a: u32 }");
    assert!(out.contains("Trace cannot be derived for a union"), "{out}");
}

#[test]
fn derived_trace_is_for_one_runtime_parameter() {
    let out = derived("struct Data<A: Runtime, B: gosub_js::Runtime> { a: Traced<A> }");
    assert!(out.contains("two parameters bounded by Runtime"), "{out}");
}

#[test]
fn a_trace_attribute_is_skip_on_a_field() {
    let out = derived("struct Data { #[trace(ignore)] a: u32 }");
    assert!(out.contains("unknown trace attribute"), "{out}");
    let out = derived("struct Data { #[trace()] a: u32 }");
    assert!(out.contains("an empty #[trace()]"), "{out}");
    for item in [
        "#[trace(skip)] struct Data { a: u32 }",
        "#[trace(skip)] enum Choice { A(u32) }",
        "enum Choice { #[trace(skip)] A(u32), B }",
    ] {
        let out = derived(item);
        assert!(out.contains("#[trace(...)] goes on a field"), "{item}: {out}");
    }
}

#[test]
fn a_namespace_expands_to_a_namespace_reaching_the_realm_data() {
    let out = namespace_expansion(
        r#"name = "console""#,
        r#"impl Console {
            #[operation]
            fn log(&self, #[variadic] data: Vec<u32>) {}
            #[attribute(readonly)]
            fn level(&self) -> u32 { 1 }
            #[constant]
            const STEP: u16 = 1;
        }"#,
    );
    assert!(!out.contains("compile_error"), "{out}");
    assert!(out.contains(":: gosub_js :: Namespace < R > for Console"), "{out}");
    assert!(!out.contains(":: gosub_js :: Class < R >"), "{out}");
    // the data comes from the realm, not from `this`
    assert!(out.contains("s . namespace :: < Console > ()"), "{out}");
    assert!(!out.contains("args . this ()"), "{out}");
    for attr in ["operation", "attribute", "variadic", "constant"] {
        assert!(!out.contains(&format!("# [{attr}")), "#[{attr}] left in {out}");
    }
}

#[test]
fn a_namespace_has_only_regular_operations_readonly_attributes_and_constants() {
    let block = |member: &str| format!("impl Element {{ {member} }}");
    for (member, message) in [
        (
            "#[constructor] fn new() -> Element { Element }",
            "a namespace has no constructor",
        ),
        ("#[static_operation] fn f() {}", "a namespace has no static members"),
        (
            "#[static_attribute(readonly)] fn f() -> u32 { 1 }",
            "a namespace has no static members",
        ),
        (
            "#[attribute] fn f(&self) -> u32 { 1 } fn set_f(&self, value: u32) {}",
            "a namespace attribute is #[attribute(readonly)]",
        ),
        (
            "#[operation] #[legacy_unforgeable] fn f(&self) {}",
            "[LegacyUnforgeable] is not supported on a namespace member",
        ),
        (
            "#[attribute(readonly)] #[same_object(cache = c)] fn f(&self) -> Object { Object }",
            "[SameObject] is not supported on a namespace attribute yet",
        ),
    ] {
        namespace_fails("", &block(member), message);
    }
    namespace_fails(
        "data = ElementData",
        "impl Element { #[operation] fn f(&self) {} }",
        "`&self` is the receiver of a namespace that is its own data; with `data`, take `this: &Data`",
    );
    namespace_fails("extends = Node", "impl Element {}", "unknown namespace argument");
    let out = namespace_expansion("", "impl Display for Element {}");
    assert!(out.contains("#[namespace] goes on an inherent impl block"), "{out}");
    let out = namespace_expansion("", "impl Element<u8> {}");
    assert!(out.contains("a namespace is a named type without parameters"), "{out}");
    let out = namespace_expansion("", "impl<T> Element {}");
    assert!(out.contains("a namespace type is not generic"), "{out}");
    let out = namespace_expansion("", "impl R {}");
    assert!(out.contains("a namespace type is not named `R`"), "{out}");
}

#[test]
fn an_interface_may_name_a_built_in_prototype() {
    let out = expansion("prototype = Error", "impl Failure {}");
    assert!(!out.contains("compile_error"), "{out}");
    assert!(
        out.contains("const INTRINSIC_PARENT : :: core :: option :: Option < :: gosub_js :: Intrinsic >"),
        "{out}"
    );
    assert!(out.contains(":: gosub_js :: Intrinsic :: Error"), "{out}");
    let out = expansion("", "impl Failure {}");
    assert!(!out.contains("INTRINSIC_PARENT"), "{out}");
    fails(
        "prototype = Array",
        "impl Element {}",
        "unknown built-in prototype `Array`; expected `Error`",
    );
    fails("prototype = \"Error\"", "impl Element {}", "expected identifier");
    fails(
        "extends = Node, prototype = Error",
        "impl Element {}",
        "`prototype` is for an interface without a parent",
    );
    namespace_fails("prototype = Error", "impl Element {}", "unknown namespace argument");
}

#[test]
fn a_namespace_may_ask_for_an_empty_prototype_and_an_interface_may_not() {
    let out = namespace_expansion("empty_prototype", "impl Console {}");
    assert!(!out.contains("compile_error"), "{out}");
    assert!(out.contains("const EMPTY_PROTOTYPE : bool = true"), "{out}");
    let out = namespace_expansion("", "impl Console {}");
    assert!(!out.contains("EMPTY_PROTOTYPE"), "{out}");
    fails("empty_prototype", "impl Element {}", "unknown interface argument");
}

#[test]
fn a_constructor_gives_its_data_or_its_instance() {
    let out = expansion(
        "",
        "impl Element { #[constructor] fn constructor<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> { todo!() } }",
    );
    assert!(!out.contains("compile_error"), "{out}");
    assert!(!out.contains("new_instance"), "{out}");
    let out = expansion(
        "",
        "impl Element { #[constructor] fn constructor() -> Element { Element } }",
    );
    assert!(out.contains("new_instance"), "{out}");
    fails(
        "",
        "impl Element { #[constructor] fn constructor<'s, R: Runtime>() -> Option<R::Object<'s>> { None } }",
        "a constructor gives its instance, never null",
    );
    for handle in ["Value", "Function", "String", "Promise"] {
        fails(
            "",
            &format!(
                "impl Element {{ #[constructor] fn constructor<'s, R: Runtime>() -> JsResult<R::{handle}<'s>> {{ todo!() }} }}"
            ),
            "a constructor gives its data, or its instance as `R::Object<'s>`",
        );
    }
}
