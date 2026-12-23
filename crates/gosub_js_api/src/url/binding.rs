//! `URL` and `URLSearchParams` for scripts (URL Standard 6.1 and 6.2), bound with
//! `gosub_js_macros`.
//!
//! A URL and its `searchParams` share the URL and the list, so a change on one side shows on
//! the other: setting `search` or `href` parses the list again, and a change to the list
//! writes the URL's query (the "update steps", 6.2).

use std::cell::RefCell;
use std::pin::Pin;
use std::rc::Rc;

use gosub_js::{ErrorKind, JsResult, PropertyFlags, Runtime, Scope, ScriptOrigin, Traced, ValueKind, WellKnownSymbol};
use gosub_js_macros::{interface, Trace};

use super::{Url, UrlError, UrlSearchParams};

/// What a `URL` carries.
#[derive(Trace)]
pub struct UrlData<R: Runtime> {
    #[trace(skip)]
    url: Rc<RefCell<Url>>,
    /// The query as a list, shared with `searchParams`.
    #[trace(skip)]
    query: Rc<RefCell<UrlSearchParams>>,
    /// `searchParams`, which is `[SameObject]`.
    search_params: Pin<Box<Traced<R>>>,
}

impl<R: Runtime> UrlData<R> {
    fn new(url: Url) -> Self {
        let query = UrlSearchParams::parse_query(url.query().unwrap_or(""));
        Self {
            url: Rc::new(RefCell::new(url)),
            query: Rc::new(RefCell::new(query)),
            search_params: Traced::boxed(),
        }
    }

    /// The list again from the URL's query, after a setter changed it.
    fn reparse_query(&self) {
        let url = self.url.borrow();
        self.query.borrow_mut().reset_from_query(url.query().unwrap_or(""));
    }
}

/// What a `URLSearchParams` carries: its list, and the URL it belongs to, if any.
#[derive(Trace)]
pub struct UrlSearchParamsData {
    #[trace(skip)]
    list: Rc<RefCell<UrlSearchParams>>,
    #[trace(skip)]
    url: Option<Rc<RefCell<Url>>>,
}

impl UrlSearchParamsData {
    /// The update steps (6.2): the URL's query from the list, null when the list is empty.
    fn update(&self) {
        let Some(url) = &self.url else {
            return;
        };
        let query = self.list.borrow().to_query_string();
        let mut url = url.borrow_mut();
        if query.is_empty() {
            url.clear_query_for_params();
        } else {
            url.set_search(&query);
        }
    }
}

fn throw_url_error<'s, R: Runtime>(s: &mut R::Scope<'s>, error: &UrlError) -> gosub_js::Thrown {
    s.throw_error(ErrorKind::TypeError, &error.0)
}

pub struct URL;

// [Exposed=*, LegacyWindowAlias=webkitURL] interface URL
#[interface(name = "URL", data = UrlData<R>)]
impl URL {
    #[constructor]
    fn constructor<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        url: String,
        #[optional] base: Option<String>,
    ) -> JsResult<UrlData<R>> {
        match Url::parse(&url, base.as_deref()) {
            Ok(url) => Ok(UrlData::new(url)),
            Err(error) => Err(throw_url_error::<R>(s, &error)),
        }
    }

    /// A new `URL`, or null where the constructor would throw.
    #[static_operation]
    fn parse<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        url: String,
        #[optional] base: Option<String>,
    ) -> JsResult<Option<R::Object<'s>>> {
        match Url::parse(&url, base.as_deref()) {
            Ok(url) => s.new_instance::<URL>(UrlData::new(url)).map(Some),
            Err(_) => Ok(None),
        }
    }

    #[static_operation]
    fn can_parse(url: String, #[optional] base: Option<String>) -> bool {
        Url::can_parse(&url, base.as_deref())
    }

    #[attribute]
    fn href<R: Runtime>(this: &UrlData<R>) -> String {
        this.url.borrow().href().to_owned()
    }

    fn set_href<'s, R: Runtime>(this: &UrlData<R>, s: &mut R::Scope<'s>, value: String) -> JsResult<()> {
        let result = this.url.borrow_mut().set_href(&value);
        match result {
            Ok(()) => {
                this.reparse_query();
                Ok(())
            }
            Err(error) => Err(throw_url_error::<R>(s, &error)),
        }
    }

    #[attribute(readonly)]
    fn origin<R: Runtime>(this: &UrlData<R>) -> String {
        this.url.borrow().origin()
    }

    #[attribute]
    fn protocol<R: Runtime>(this: &UrlData<R>) -> String {
        this.url.borrow().protocol().to_owned()
    }

    fn set_protocol<R: Runtime>(this: &UrlData<R>, value: String) {
        this.url.borrow_mut().set_protocol(&value);
    }

    #[attribute]
    fn username<R: Runtime>(this: &UrlData<R>) -> String {
        this.url.borrow().username().to_owned()
    }

    fn set_username<R: Runtime>(this: &UrlData<R>, value: String) {
        this.url.borrow_mut().set_username(&value);
    }

    #[attribute]
    fn password<R: Runtime>(this: &UrlData<R>) -> String {
        this.url.borrow().password().to_owned()
    }

    fn set_password<R: Runtime>(this: &UrlData<R>, value: String) {
        this.url.borrow_mut().set_password(&value);
    }

    #[attribute]
    fn host<R: Runtime>(this: &UrlData<R>) -> String {
        this.url.borrow().host().to_owned()
    }

    fn set_host<R: Runtime>(this: &UrlData<R>, value: String) {
        this.url.borrow_mut().set_host(&value);
    }

    #[attribute]
    fn hostname<R: Runtime>(this: &UrlData<R>) -> String {
        this.url.borrow().hostname().to_owned()
    }

    fn set_hostname<R: Runtime>(this: &UrlData<R>, value: String) {
        this.url.borrow_mut().set_hostname(&value);
    }

    #[attribute]
    fn port<R: Runtime>(this: &UrlData<R>) -> String {
        this.url.borrow().port().to_owned()
    }

    fn set_port<R: Runtime>(this: &UrlData<R>, value: String) {
        this.url.borrow_mut().set_port(&value);
    }

    #[attribute]
    fn pathname<R: Runtime>(this: &UrlData<R>) -> String {
        this.url.borrow().pathname().to_owned()
    }

    fn set_pathname<R: Runtime>(this: &UrlData<R>, value: String) {
        this.url.borrow_mut().set_pathname(&value);
    }

    #[attribute]
    fn search<R: Runtime>(this: &UrlData<R>) -> String {
        this.url.borrow().search().to_owned()
    }

    fn set_search<R: Runtime>(this: &UrlData<R>, value: String) {
        this.url.borrow_mut().set_search(&value);
        this.reparse_query();
    }

    #[attribute(readonly)]
    #[same_object(cache = search_params)]
    fn search_params<'s, R: Runtime>(this: &UrlData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        s.new_instance::<URLSearchParams>(UrlSearchParamsData {
            list: Rc::clone(&this.query),
            url: Some(Rc::clone(&this.url)),
        })
    }

    #[attribute]
    fn hash<R: Runtime>(this: &UrlData<R>) -> String {
        this.url.borrow().hash().to_owned()
    }

    fn set_hash<R: Runtime>(this: &UrlData<R>, value: String) {
        this.url.borrow_mut().set_hash(&value);
    }

    #[operation(name = "toJSON")]
    fn to_json<R: Runtime>(this: &UrlData<R>) -> String {
        this.url.borrow().href().to_owned()
    }

    /// The stringifier, which is `href`.
    #[operation(name = "toString")]
    fn stringify<R: Runtime>(this: &UrlData<R>) -> String {
        this.url.borrow().href().to_owned()
    }
}

pub struct URLSearchParams;

// [Exposed=*] interface URLSearchParams { iterable<USVString, USVString>; ... }
#[interface(name = "URLSearchParams", data = UrlSearchParamsData)]
impl URLSearchParams {
    /// `init` is a sequence of name/value pairs, a record, or a query string with an
    /// optional leading `?`.
    #[constructor]
    fn constructor<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        #[optional] init: Option<R::Value<'s>>,
    ) -> JsResult<UrlSearchParamsData> {
        let list = match init {
            Some(init) => init_list::<R>(s, init)?,
            None => UrlSearchParams::new(),
        };
        Ok(UrlSearchParamsData {
            list: Rc::new(RefCell::new(list)),
            url: None,
        })
    }

    #[attribute(readonly)]
    fn size(this: &UrlSearchParamsData) -> u32 {
        u32::try_from(this.list.borrow().len()).unwrap_or(u32::MAX)
    }

    #[operation]
    fn append(this: &UrlSearchParamsData, name: String, value: String) {
        this.list.borrow_mut().append(&name, &value);
        this.update();
    }

    #[operation]
    fn delete(this: &UrlSearchParamsData, name: String, #[optional] value: Option<String>) {
        this.list.borrow_mut().delete(&name, value.as_deref());
        this.update();
    }

    #[operation]
    fn get(this: &UrlSearchParamsData, name: String) -> Option<String> {
        this.list.borrow().get(&name).map(str::to_owned)
    }

    #[operation]
    fn get_all<'s, R: Runtime>(
        this: &UrlSearchParamsData,
        s: &mut R::Scope<'s>,
        name: String,
    ) -> JsResult<R::Object<'s>> {
        let values: Vec<String> = this
            .list
            .borrow()
            .get_all(&name)
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut items = Vec::with_capacity(values.len());
        for value in values {
            items.push(s.string(&value)?.into());
        }
        s.new_array(&items)
    }

    #[operation]
    fn has(this: &UrlSearchParamsData, name: String, #[optional] value: Option<String>) -> bool {
        this.list.borrow().has(&name, value.as_deref())
    }

    #[operation]
    fn set(this: &UrlSearchParamsData, name: String, value: String) {
        this.list.borrow_mut().set(&name, &value);
        this.update();
    }

    #[operation]
    fn sort(this: &UrlSearchParamsData) {
        this.list.borrow_mut().sort();
        this.update();
    }

    /// The stringifier: the list as application/x-www-form-urlencoded.
    #[operation(name = "toString")]
    fn stringify(this: &UrlSearchParamsData) -> String {
        this.list.borrow().to_query_string()
    }

    /// An iterator over `[name, value]` arrays, taken from the pairs as they are now.
    #[operation]
    fn entries<'s, R: Runtime>(this: &UrlSearchParamsData, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        let pairs = this.list.borrow().entries().to_vec();
        let mut items = Vec::with_capacity(pairs.len());
        for (name, value) in pairs {
            let name = s.string(&name)?.into();
            let value = s.string(&value)?.into();
            items.push(s.new_array(&[name, value])?.into());
        }
        array_iterator::<R>(s, &items)
    }

    #[operation]
    fn keys<'s, R: Runtime>(this: &UrlSearchParamsData, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        let names: Vec<String> = this.list.borrow().entries().iter().map(|(n, _)| n.clone()).collect();
        let mut items = Vec::with_capacity(names.len());
        for name in names {
            items.push(s.string(&name)?.into());
        }
        array_iterator::<R>(s, &items)
    }

    #[operation]
    fn values<'s, R: Runtime>(this: &UrlSearchParamsData, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        let values: Vec<String> = this.list.borrow().entries().iter().map(|(_, v)| v.clone()).collect();
        let mut items = Vec::with_capacity(values.len());
        for value in values {
            items.push(s.string(&value)?.into());
        }
        array_iterator::<R>(s, &items)
    }
}

/// The list a `URLSearchParams` starts with (6.2, the constructor and "initialize").
fn init_list<'s, R: Runtime>(s: &mut R::Scope<'s>, init: R::Value<'s>) -> JsResult<UrlSearchParams> {
    let Some(object) = s.as_object(init) else {
        let query = s.to_string(init)?;
        return Ok(UrlSearchParams::parse_query(query.strip_prefix('?').unwrap_or(&query)));
    };

    let iterator = s.symbol(WellKnownSymbol::Iterator);
    let method = s.get_key(object, iterator)?;
    if !matches!(s.kind(method), ValueKind::Undefined | ValueKind::Null) {
        let pairs: Vec<Vec<String>> = gosub_js::FromJs::<R>::from_js(s, init)?;
        let mut list = UrlSearchParams::new();
        for pair in pairs {
            let [name, value] = <[String; 2]>::try_from(pair)
                .map_err(|_| s.throw_error(ErrorKind::TypeError, "each pair must have exactly two items"))?;
            list.append(&name, &value);
        }
        return Ok(list);
    }

    // a record<USVString, USVString>: the own enumerable string keys
    let keys = s.keys(object)?;
    let length = s.get(keys, "length")?;
    let length = s.to_number(length)? as u32;
    let mut list = UrlSearchParams::new();
    for index in 0..length {
        let key = s.get_index(keys, index)?;
        let value = s.get_key(object, key)?;
        let name = s.to_string(key)?;
        let value = s.to_string(value)?;
        list.append(&name, &value);
    }
    Ok(list)
}

/// `%Array.prototype.values%` over `items`: the iterator `entries`, `keys` and `values`
/// give.
fn array_iterator<'s, R: Runtime>(s: &mut R::Scope<'s>, items: &[R::Value<'s>]) -> JsResult<R::Value<'s>> {
    let array = s.new_array(items)?;
    let values = s.get(array, "values")?;
    let Some(values) = s.as_function(values) else {
        return Err(s.throw_error(ErrorKind::TypeError, "Array.prototype.values is not a function"));
    };
    s.call(values, array.into(), &[])
}

/// Puts `URL` and `URLSearchParams` on the global, and gives `URLSearchParams` the rest of a
/// pair iterable (WebIDL 3.7.9): `@@iterator`, which is `entries`, and `forEach`.
pub fn install<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    let global = s.global();
    let url = s.constructor::<URL>()?;
    s.define(global, "URL", url.into(), INTERFACE)?;
    let params = s.constructor::<URLSearchParams>()?;
    s.define(global, "URLSearchParams", params.into(), INTERFACE)?;

    // `gosub_js` has no symbol keys, so `@@iterator` is defined by a script; so is
    // `forEach`, which passes the receiver to the callback, and a native member does not
    // see its receiver object. It runs over the pairs as they are when it is called.
    const ITERABLE: &str = "(function (proto) {
        Object.defineProperty(proto, Symbol.iterator,
            { value: proto.entries, writable: true, enumerable: false, configurable: true });
        Object.defineProperty(proto, 'forEach', {
            value: function forEach(callback, thisArg = undefined) {
                if (typeof callback !== 'function') {
                    throw new TypeError('URLSearchParams.forEach: the callback is not a function');
                }
                for (const [name, value] of this.entries()) {
                    callback.call(thisArg, value, name, this);
                }
            },
            writable: true, enumerable: true, configurable: true });
    })";
    let origin = ScriptOrigin {
        url: "gosub:url".to_owned(),
        ..Default::default()
    };
    let define = s.evaluate(ITERABLE, &origin)?;
    let Some(define) = s.as_function(define) else {
        return Err(s.throw_error(ErrorKind::TypeError, "URLSearchParams could not be made iterable"));
    };
    let prototype = s.get(params.into(), "prototype")?;
    let undefined = s.undefined();
    s.call(define, undefined, &[prototype])?;
    Ok(())
}

/// How WebIDL defines an interface object on the global: writable, not enumerable,
/// configurable.
const INTERFACE: PropertyFlags = PropertyFlags {
    writable: true,
    enumerable: false,
    configurable: true,
};
