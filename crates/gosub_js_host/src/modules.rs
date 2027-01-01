//! The document's module scripts: its module map, the graph of a module script, and the
//! modules `import()` asks for.

use std::collections::{HashMap, HashSet};

use gosub_js::{Caught, Import, ResolverRoot, Runtime, Scope, ScriptOrigin};
use url::Url;

/// A module of the map (HTML 8.1.4.1, "module map"), by its URL; an inline module script by a
/// key no URL has.
pub(crate) enum Entry {
    /// On a fetch thread, for an `import()`.
    Fetching,
    /// Could not be had.
    Failed,
    /// Did not parse, or imports a specifier that is no URL. Compiled again when a script of
    /// its graph runs, which then throws what it threw (HTML: the graph's parse error is the
    /// script's error to rethrow).
    Unparsed { url: String, line: u32, source: String },
    /// Compiled into the realm, with the keys of the modules it imports.
    Compiled { imports: Vec<String> },
}

/// What a graph is missing, walked from its root.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Graph {
    /// A module of it could not be had.
    pub(crate) failed: bool,
    /// Modules not asked for yet.
    pub(crate) missing: Vec<String>,
    /// Modules on their way.
    pub(crate) fetching: Vec<String>,
}

impl Graph {
    pub(crate) fn complete(&self) -> bool {
        !self.failed && self.missing.is_empty() && self.fetching.is_empty()
    }
}

/// The module map of a document, and the `import()` calls waiting for their graph.
pub(crate) struct Modules<R: Runtime> {
    entries: HashMap<String, Entry>,
    /// The inline module scripts so far, for their keys.
    inline: u64,
    /// `import()` calls not looked at yet ([`Scope::take_imports`]).
    pub(crate) asked: Vec<Import<R>>,
    /// `import()` calls whose module, by key, has a graph still on its way.
    pub(crate) waiting: Vec<(String, ResolverRoot<R>)>,
}

impl<R: Runtime> Default for Modules<R> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            inline: 0,
            asked: Vec::new(),
            waiting: Vec::new(),
        }
    }
}

impl<R: Runtime> Modules<R> {
    /// A key for the next inline module script. A URL never has a space in it, so no import
    /// can name it.
    pub(crate) fn inline_key(&mut self) -> String {
        self.inline += 1;
        format!("inline module {}", self.inline)
    }

    pub(crate) fn has(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    pub(crate) fn is_fetching(&self, key: &str) -> bool {
        matches!(self.entries.get(key), Some(Entry::Fetching))
    }

    pub(crate) fn fetching(&mut self, key: &str) {
        self.entries.insert(key.to_owned(), Entry::Fetching);
    }

    /// Module `key` came as `source`, or could not be had: compiled into the realm, or kept
    /// to be compiled again (see [`Entry::Unparsed`]).
    pub(crate) fn arrived<'s>(
        &mut self,
        s: &mut R::Scope<'s>,
        key: &str,
        url: &str,
        line: u32,
        source: Option<String>,
    ) {
        let Some(source) = source else {
            self.entries.insert(key.to_owned(), Entry::Failed);
            return;
        };
        let origin = ScriptOrigin {
            url: url.to_owned(),
            line,
            ..Default::default()
        };
        let compile = |s: &mut R::Scope<'s>| {
            s.try_catch(|s| s.compile_module(key, &source, &origin, &|specifier| resolve(specifier, url)))
        };
        let compiled = match compile(s) {
            // a request to end the script before was left for this compile, and taken by it:
            // the source has not been looked at yet
            Err(Caught::Terminated(_)) => compile(s),
            compiled => compiled,
        };
        let entry = match compiled {
            Ok(imports) => Entry::Compiled { imports },
            Err(e) => {
                if let Caught::Exception { message, .. } = &e {
                    log::debug!("module {url} did not parse: {message}");
                }
                Entry::Unparsed {
                    url: url.to_owned(),
                    line,
                    source,
                }
            }
        };
        self.entries.insert(key.to_owned(), entry);
    }

    /// What the graph of module `key` is missing.
    pub(crate) fn graph(&self, key: &str) -> Graph {
        let mut graph = Graph::default();
        let mut seen = HashSet::new();
        let mut next = vec![key.to_owned()];
        while let Some(key) = next.pop() {
            if !seen.insert(key.clone()) {
                continue;
            }
            match self.entries.get(&key) {
                None => graph.missing.push(key),
                Some(Entry::Fetching) => graph.fetching.push(key),
                Some(Entry::Failed) => graph.failed = true,
                Some(Entry::Unparsed { .. }) => {}
                Some(Entry::Compiled { imports }) => next.extend(imports.iter().rev().cloned()),
            }
        }
        graph
    }

    /// Compiles again each module of the graph of `key` that did not parse, so that the first
    /// one throws what it threw. Nothing to throw: `Ok`.
    pub(crate) fn rethrow<'s>(&self, s: &mut R::Scope<'s>, key: &str) -> gosub_js::JsResult<()> {
        let mut seen = HashSet::new();
        let mut next = vec![key.to_owned()];
        while let Some(key) = next.pop() {
            if !seen.insert(key.clone()) {
                continue;
            }
            match self.entries.get(&key) {
                Some(Entry::Unparsed { url, line, source }) => {
                    let origin = ScriptOrigin {
                        url: url.clone(),
                        line: *line,
                        ..Default::default()
                    };
                    s.compile_module(&key, source, &origin, &|specifier| resolve(specifier, url))?;
                }
                Some(Entry::Compiled { imports }) => next.extend(imports.iter().rev().cloned()),
                _ => {}
            }
        }
        Ok(())
    }
}

/// The URL a module specifier names, resolved against `base` (HTML 8.1.5.5, "resolve a module
/// specifier", without import maps): a URL, or a path starting with `/`, `./` or `../`. A bare
/// name (`"react"`) names nothing.
pub(crate) fn resolve(specifier: &str, base: &str) -> Option<String> {
    if specifier.starts_with('/') || specifier.starts_with("./") || specifier.starts_with("../") {
        return Url::parse(base).ok()?.join(specifier).ok().map(String::from);
    }
    Url::parse(specifier).ok().map(String::from)
}

/// Fetches `urls` with `fetch`, at most `at_once` at a time, blocking until all came. Without
/// `threads` one after the other on this thread: a renderer that may start none dies on the
/// attempt, before an error could come back.
pub(crate) fn fetch_all(
    urls: &[String],
    fetch: &(dyn Fn(&str) -> Option<String> + Sync),
    at_once: usize,
    threads: bool,
) -> Vec<Option<String>> {
    if !threads {
        return urls.iter().map(|url| fetch(url)).collect();
    }
    let mut out = Vec::with_capacity(urls.len());
    for batch in urls.chunks(at_once.max(1)) {
        std::thread::scope(|scope| {
            let threads: Vec<_> = batch
                .iter()
                .map(|url| {
                    let spawned = std::thread::Builder::new()
                        .name("module-fetch".to_owned())
                        .spawn_scoped(scope, move || fetch(url));
                    // without a thread it is fetched here, after the others started
                    spawned.map_err(|_| url)
                })
                .collect();
            out.extend(threads.into_iter().map(|thread| match thread {
                Ok(thread) => thread.join().ok().flatten(),
                Err(url) => fetch(url),
            }));
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_specifier_is_resolved_against_the_importing_module() {
        let base = "https://example.test/js/app.js";
        assert_eq!(resolve("./a.js", base).as_deref(), Some("https://example.test/js/a.js"));
        assert_eq!(resolve("../b.js", base).as_deref(), Some("https://example.test/b.js"));
        assert_eq!(resolve("/c.js", base).as_deref(), Some("https://example.test/c.js"));
        assert_eq!(
            resolve("https://cdn.test/d.js", base).as_deref(),
            Some("https://cdn.test/d.js")
        );
        // a bare name needs an import map
        assert_eq!(resolve("react", base), None);
        assert_eq!(resolve("a.js", base), None);
    }

    #[test]
    fn fetches_keep_the_order_of_their_urls() {
        let urls: Vec<String> = (0..9).map(|n| format!("u{n}")).collect();
        let fetched = fetch_all(&urls, &|url: &str| (url != "u4").then(|| format!("got {url}")), 4, true);
        let expected: Vec<Option<String>> = (0..9).map(|n| (n != 4).then(|| format!("got u{n}"))).collect();
        assert_eq!(fetched, expected);
    }
}
