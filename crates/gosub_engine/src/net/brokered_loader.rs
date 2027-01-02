//! The broker's [`ResourceLoader`]: a blocking fetch that goes through the I/O runtime,
//! used to answer a renderer process's resource requests.
//!
//! ## The blocking wait, and what it costs
//!
//! [`load`](ResourceLoader::load) parks the calling thread until the I/O runtime replies. The
//! reply is produced by a task on the engine's runtime, so the caller must not be that
//! runtime's only worker: on a current-thread runtime the task can never run and every load
//! times out after [`BROKER_REPLY_TIMEOUT`]. Call it from a blocking-pool thread or a plain
//! thread.

use crate::engine::events::IoCommand;
use crate::engine::types::IoChannel;
use crate::engine::types::{NavigationId, RequestId};
use crate::net::req_ref_tracker::{RequestReference, REF_REGISTRY};
use crate::net::resource_loader::{LoadError, LoadedResource, ResourceLoader};
use crate::net::types::{FetchHandle, FetchRequest, FetchResult, Initiator, ResourceKind, SubresourceOf};
use crate::tab::TabId;
use crate::zone::ZoneId;
use gosub_sonar::ReferrerPolicy;
use http::Method;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use url::Url;

/// How long a brokered load waits before giving up.
const BROKER_REPLY_TIMEOUT: Duration = Duration::from_secs(60);

/// Fetches resources for one tab through the engine's I/O runtime.
#[derive(Debug, Clone)]
pub struct BrokeredLoader {
    zone_id: ZoneId,
    /// The tab these loads are attributed to, so the I/O side applies its
    /// cookies. `None` for engine-internal loads that belong to no tab.
    tab_id: Option<TabId>,
    io_tx: IoChannel,
    /// Cancelled when the work that needed these resources is abandoned - a
    /// navigation superseded, a tab closed. Without it a cancelled page's
    /// stylesheets and fonts would keep downloading.
    cancel: CancellationToken,
    /// The runtime this loader relays replies on, captured at construction.
    /// Loads are issued from plain threads too (the remote media cache's fetch
    /// threads), where `Handle::try_current` finds nothing to spawn on.
    runtime: Option<tokio::runtime::Handle>,
    /// The document the loads are made for ([`ResourceLoader::for_document`])
    /// and its referrer policy: its `Referer`, which is also what the I/O side
    /// judges the request's policies by, and whether `file:` neighbours may be
    /// loaded.
    document: Option<(Url, ReferrerPolicy)>,
    /// The navigation that committed `document`. `reference` names only the
    /// tab, so each request registers it to be counted under that page.
    navigation: Option<NavigationId>,
    /// The tab's `Accept-Language`, as the in-process fetches send it.
    accept_language: Option<String>,
    /// How long a load waits for its reply: [`BROKER_REPLY_TIMEOUT`], shorter in tests.
    reply_timeout: Duration,
    /// What this loader's requests say they are for: a document reference of
    /// its own, one per loader (so one per tab), shared by the per-document
    /// loaders cloned from it. The I/O side records which tab it belongs to,
    /// which is what attributes the requests' events (the developer panel's
    /// network log, the activity strip) to the tab; a reference no tab owns
    /// reports nothing. One per tab bounds what the registry and the map
    /// hold, where one per document would grow with every render.
    reference: RequestReference,
}

/// Document references for brokered loads, minted here rather than by the
/// engine's own documents: a renderer's page has no `DocumentId` on this side.
/// Counted down from the top so they never meet the engine's.
static NEXT_DOCUMENT: AtomicU64 = AtomicU64::new(u64::MAX);

fn next_document_reference() -> RequestReference {
    RequestReference::Document(NEXT_DOCUMENT.fetch_sub(1, Ordering::Relaxed))
}

impl BrokeredLoader {
    pub(crate) fn new(zone_id: ZoneId, tab_id: Option<TabId>, io_tx: IoChannel) -> Self {
        Self {
            zone_id,
            tab_id,
            io_tx,
            cancel: CancellationToken::new(),
            runtime: tokio::runtime::Handle::try_current().ok(),
            document: None,
            navigation: None,
            accept_language: None,
            reply_timeout: BROKER_REPLY_TIMEOUT,
            reference: next_document_reference(),
        }
    }

    /// Tie these loads to `parent`, so cancelling the work that wanted them
    /// cancels the fetches too.
    pub fn with_cancel(mut self, parent: &CancellationToken) -> Self {
        self.cancel = parent.child_token();
        self
    }

    /// Send `Accept-Language` on every load, like the tab's own fetches.
    pub fn with_accept_language(mut self, langs: Option<String>) -> Self {
        self.accept_language = langs;
        self
    }

    /// Share this loader with a subsystem that stores it type-erased.
    pub fn shared(self) -> Arc<dyn ResourceLoader> {
        Arc::new(self)
    }
}

impl ResourceLoader for BrokeredLoader {
    fn load(&self, url: &Url, kind: ResourceKind) -> Result<LoadedResource, LoadError> {
        let started = std::time::Instant::now();
        let result = self.load_inner(url, kind);
        crate::telemetry::net_load(url.as_str(), self.tab_id, started, result.as_ref().ok());
        result.and_then(|result| into_loaded(result, url))
    }

    fn for_document(
        &self,
        url: Option<&Url>,
        policy: ReferrerPolicy,
        navigation: Option<NavigationId>,
    ) -> Option<Arc<dyn ResourceLoader>> {
        Some(Arc::new(Self {
            document: url.map(|url| (url.clone(), policy)),
            navigation,
            ..self.clone()
        }))
    }
}

impl BrokeredLoader {
    /// The request a page's own fetch would have made: `Referer` (what a
    /// hotlink-protected image or a `file:` load is judged by) and the tab's
    /// language preference. A subresource on a page's behalf, whatever `kind`
    /// the renderer named: the network kind stays `Asset`, so the I/O side
    /// applies the private-network and opaque-response policies to it. A
    /// `Document` here would read as a navigation there, which reaches
    /// loopback and skips the opaque-response filter, and the renderer is
    /// the one naming it. `kind` picks the mixed-content handling and the
    /// destination, and is what the tab's records (network log, mixed-content
    /// findings) call the load, as for an in-process one.
    fn request(&self, url: &Url, kind: ResourceKind, document: Option<(Url, ReferrerPolicy)>) -> FetchRequest {
        let mut headers = http::HeaderMap::new();
        if let Some(langs) = &self.accept_language {
            if let Ok(value) = langs.parse() {
                headers.insert(http::header::ACCEPT_LANGUAGE, value);
            }
        }
        let req_id = RequestId::new();
        // The initiator is what the network's `Application` maps back to.
        REF_REGISTRY.register_request(req_id, kind, Initiator::Parser);
        if let Some(nav) = self.navigation {
            REF_REGISTRY.register_navigation(req_id, nav);
        }
        let mut builder = FetchRequest::builder(Method::GET, url.clone())
            .with_req_id(req_id)
            .with_reference(REF_REGISTRY.to_net(self.reference))
            .with_headers(headers)
            .with_kind(gosub_sonar::net::types::ResourceKind::Asset)
            .with_initiator(gosub_sonar::net::types::Initiator::Application)
            .with_streaming(false)
            .with_auto_decode(true);
        if let Some((doc, policy)) = document {
            builder = builder.subresource_of(&doc, policy, kind);
        }
        builder.build()
    }

    fn load_inner(&self, url: &Url, kind: ResourceKind) -> Result<FetchResult, LoadError> {
        let document = self.document.clone();
        // `data:` carries its own bytes, and the I/O runtime answers it without
        // the network. `file:` only for a document that itself came from
        // disk - the same rule the in-process media source applies - and
        // then under the I/O side's own file policy, which reads the
        // `Referer` set below: a renderer asks through here, and local files
        // are the broker's to open.
        let from_disk = document.as_ref().is_some_and(|(doc, _)| doc.scheme() == "file");
        let served = match url.scheme() {
            "http" | "https" | "data" => true,
            "file" => from_disk,
            _ => false,
        };
        if !served {
            return Err(LoadError::UnsupportedUrl(url.to_string()));
        }
        warn_if_current_thread_runtime();
        self.fetch(self.request(url, kind, document))
    }

    /// Send `req` to the I/O runtime and wait for its reply.
    ///
    /// What [`request`](Self::request) registered for it is dropped once the I/O side is done
    /// with the request: it answered, or dropped the reply, which is how it reports a fetch it
    /// cancelled, queued or running. Not when the wait runs out: a load still queued reads its
    /// navigation when the I/O side starts it, and would count under the page committed by then.
    /// The I/O side does not drop it itself for a load no tab owns, nor for one cancelled
    /// before it started.
    fn fetch(&self, req: FetchRequest) -> Result<FetchResult, LoadError> {
        let url = req.url.clone();
        let req_id = req.req_id;

        let cancel = self.cancel.child_token();
        let handle = FetchHandle {
            req_id,
            cancel: cancel.clone(),
        };

        // A std channel, not a tokio one: the receiver blocks a plain thread and
        // must not need a runtime of its own to be woken.
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel::<FetchResult>(1);
        let (io_tx, io_rx) = tokio::sync::oneshot::channel::<FetchResult>();
        // The relay runs on whichever runtime is at hand: the current one, or the
        // one captured at construction when this load comes from a plain thread.
        // With neither there is nothing to run it on, which is an error, not a
        // panic in `tokio::spawn`.
        let relay = async move {
            let reply = io_rx.await;
            REF_REGISTRY.forget_request(req_id);
            if let Ok(result) = reply {
                let _ = reply_tx.send(result);
            }
        };
        match tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.runtime.clone())
        {
            Some(handle) => {
                handle.spawn(relay);
            }
            None => {
                REF_REGISTRY.forget_request(req_id);
                return Err(LoadError::Failed("no runtime to relay the reply on".into()));
            }
        }

        // A refused send drops the command, so the relay settles too; dropped here as well,
        // so it is gone by the time the error is.
        self.io_tx
            .send(IoCommand::Fetch {
                zone_id: self.zone_id,
                tab_id: self.tab_id,
                req,
                handle,
                reply_tx: io_tx,
            })
            .map_err(|_| {
                REF_REGISTRY.forget_request(req_id);
                LoadError::Failed("the I/O runtime has shut down".into())
            })?;

        // The blocking wait must not hold this worker's scheduler core: the
        // send above has just woken the I/O task into this worker's LIFO slot,
        // which no other worker can steal - blocking here directly would trap
        // the very task that produces the reply until the timeout expires.
        // `block_in_place` hands the core (and that slot) to another thread
        // for the duration. Outside a multi-thread runtime worker there is no
        // core to hand over, and a plain blocking wait is correct.
        let wait = || reply_rx.recv_timeout(self.reply_timeout);
        let result = match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(wait)
            }
            _ => wait(),
        };
        result.map_err(|_| {
            log::warn!(
                "brokered load of {url} produced no reply within {:?}",
                self.reply_timeout
            );
            // Nobody is waiting anymore: free the in-flight slot and the child's work.
            cancel.cancel();
            LoadError::TimedOut
        })
    }
}

pub(crate) fn into_loaded(result: FetchResult, requested: &Url) -> Result<LoadedResource, LoadError> {
    match result {
        FetchResult::Buffered { meta, body } => Ok(LoadedResource {
            status: meta.status,
            content_type: meta.content_type,
            body,
            // Only a redirect names one: a `data:` URL is as large as its body, and would go
            // to the renderer twice.
            final_url: (meta.final_url != *requested).then_some(meta.final_url),
            opaque: meta.tainting == gosub_sonar::ResponseTainting::Opaque,
        }),
        // Brokered loads are submitted buffered, so a stream here means the
        // request was rewritten somewhere in between.
        FetchResult::Stream { meta, .. } => Err(LoadError::Failed(format!(
            "expected a buffered body for {}, got a stream",
            meta.final_url
        ))),
        FetchResult::Error(e) => Err(LoadError::Failed(e.to_string())),
    }
}

/// Warn once if this thread cannot be blocked safely.
fn warn_if_current_thread_runtime() {
    static WARNED: AtomicBool = AtomicBool::new(false);

    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        // Not on a runtime thread at all: blocking here starves nothing.
        return;
    };
    if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::CurrentThread {
        return;
    }
    if WARNED.swap(true, Ordering::Relaxed) {
        return;
    }
    log::warn!(
        "a resource load is blocking a current-thread tokio runtime; the engine's I/O task \
         cannot run while it waits, so this load will time out. Drive the engine on a \
         multi-threaded runtime for external stylesheets, web fonts and images to load."
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A load the network redirected names where it came from, for the stylesheet parsed from it;
    /// one that was not names nothing.
    #[test]
    fn a_load_keeps_the_url_it_was_redirected_to() {
        let load = |requested: &str, from: &str| {
            let meta = crate::net::types::FetchResultMeta::synthetic(Url::parse(from).unwrap());
            let result = FetchResult::Buffered {
                meta,
                body: bytes::Bytes::from_static(b"p {}"),
            };
            into_loaded(result, &Url::parse(requested).unwrap())
                .expect("loaded")
                .final_url
        };
        assert_eq!(
            load("https://site.test/a.css", "https://cdn.test/a.css")
                .map(String::from)
                .as_deref(),
            Some("https://cdn.test/a.css")
        );
        assert_eq!(load("https://site.test/a.css", "https://site.test/a.css"), None);
        assert_eq!(load("data:text/css,p%7B%7D", "data:text/css,p%7B%7D"), None);
    }

    /// A script is opaque once its request left the document's origin, also when a redirect
    /// brought it back; one that is not has errors the page may read.
    #[test]
    fn a_script_that_left_the_origin_is_opaque() {
        use std::io::{Read, Write};

        /// Answers `/to/<url>` with a redirect there, and anything else with a script.
        fn serve() -> u16 {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let mut head = [0u8; 4096];
                    let n = stream.read(&mut head).unwrap_or(0);
                    let head = String::from_utf8_lossy(&head[..n]).into_owned();
                    let path = head.split(' ').nth(1).unwrap_or("/");
                    let reply = match path.strip_prefix("/to/") {
                        Some(to) => format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n"),
                        None => "HTTP/1.1 200 OK\r\nContent-Type: text/javascript\r\nContent-Length: 1\r\n".to_owned(),
                    };
                    let body = if reply.contains("200 OK") { ";" } else { "" };
                    let _ = stream.write_all(format!("{reply}Connection: close\r\n\r\n{body}").as_bytes());
                }
            });
            port
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _in_rt = rt.enter();
        let (event_tx, _events) = tokio::sync::broadcast::channel(16);
        let ctx = Arc::new(crate::engine::EngineContext {
            event_tx,
            ..Default::default()
        });
        // a page of this machine, which may reach the servers below
        let (tab, navigation) = (TabId::new(), NavigationId::new());
        let jar: crate::engine::cookies::CookieJarHandle = crate::engine::cookies::DefaultCookieJar::new().into();
        ctx.tab_identities.register(tab, jar, Default::default());
        ctx.tab_identities
            .record_navigation(tab, navigation, crate::net::ssrf::AddressSpace::Loopback);
        ctx.tab_identities.commit_navigation(tab, navigation);
        let io = crate::net::io_runtime::spawn_io_thread(ctx);
        let (own, other) = (serve(), serve());
        let (own, other) = (format!("http://127.0.0.1:{own}"), format!("http://127.0.0.1:{other}"));
        let loader = BrokeredLoader::new(ZoneId::new(), Some(tab), io.subscribe())
            .for_document(
                Some(&Url::parse(&format!("{own}/page")).unwrap()),
                ReferrerPolicy::default(),
                None,
            )
            .expect("a brokered loader binds to a document");

        for (url, opaque) in [
            (format!("{own}/a.js"), false),
            (format!("{own}/to/{own}/a.js"), false),
            ("data:text/javascript,;".to_owned(), false),
            (format!("{other}/a.js"), true),
            (format!("{own}/to/{other}/a.js"), true),
            (format!("{own}/to/{other}/to/{own}/a.js"), true),
        ] {
            let loaded = loader
                .load(&Url::parse(&url).unwrap(), ResourceKind::Script { blocking: true })
                .unwrap_or_else(|e| panic!("{url}: {e}"));
            assert_eq!(loaded.opaque, opaque, "{url}");
        }
    }

    /// A renderer's stylesheet or web font can be a `data:` URL; the loader
    /// hands it to the I/O runtime like any fetch. `file:` is still refused.
    #[test]
    fn a_data_url_loads_and_a_file_url_does_not() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _in_rt = rt.enter();
        let (event_tx, _events) = tokio::sync::broadcast::channel(16);
        let ctx = Arc::new(crate::engine::EngineContext {
            event_tx,
            ..Default::default()
        });
        let io = crate::net::io_runtime::spawn_io_thread(ctx);
        let loader = BrokeredLoader::new(ZoneId::new(), None, io.subscribe());

        let loaded = loader
            .load(&Url::parse("data:text/plain,hello").unwrap(), ResourceKind::Other)
            .expect("a data: URL loads");
        assert_eq!(&loaded.body[..], b"hello");

        let refused = loader.load(&Url::parse("file:///etc/hostname").unwrap(), ResourceKind::Other);
        assert!(matches!(refused, Err(LoadError::UnsupportedUrl(_))), "{refused:?}");

        // A document loaded from disk may load its neighbours, like in-process.
        let dir = std::env::temp_dir().join(format!("gosub-brokered-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("page.css"), b"body{}").unwrap();
        let page = Url::from_file_path(dir.join("index.html")).unwrap();
        let for_page = loader
            .for_document(Some(&page), ReferrerPolicy::default(), None)
            .expect("a brokered loader binds to a document");
        let neighbour = Url::from_file_path(dir.join("page.css")).unwrap();
        let loaded = for_page
            .load(&neighbour, ResourceKind::Stylesheet)
            .expect("a file: neighbour of a file: document loads");
        assert_eq!(&loaded.body[..], b"body{}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A secure page's stylesheet over plain `http` is mixed content and refused before anything
    /// connects (198.51.100.0/24 is a documentation range: nothing answers there). So is an image
    /// from a `srcset` or `<picture>`, and a plain `<img src>` on an IP host, which is not
    /// upgraded (Mixed Content 4.1).
    #[test]
    fn a_secure_document_cannot_load_blockable_content_insecurely() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _in_rt = rt.enter();
        let (event_tx, _events) = tokio::sync::broadcast::channel(16);
        let ctx = Arc::new(crate::engine::EngineContext {
            event_tx,
            ..Default::default()
        });
        let io = crate::net::io_runtime::spawn_io_thread(ctx);
        let loader = BrokeredLoader::new(ZoneId::new(), None, io.subscribe());
        let page = Url::parse("https://site.test/").unwrap();
        let for_page = loader
            .for_document(Some(&page), ReferrerPolicy::default(), None)
            .expect("a brokered loader binds to a document");

        for (url, kind) in [
            ("http://198.51.100.1/a.css", ResourceKind::Stylesheet),
            ("http://198.51.100.1/a.png", ResourceKind::Image { imageset: true }),
            ("http://198.51.100.1/a.png", ResourceKind::Image { imageset: false }),
        ] {
            let started = std::time::Instant::now();
            match for_page.load(&Url::parse(url).unwrap(), kind) {
                Err(LoadError::Failed(why)) => assert!(why.contains("mixed content"), "{kind:?}: {why}"),
                other => panic!("expected a mixed-content refusal for {kind:?}, got {other:?}"),
            }
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "{kind:?} must not try to connect"
            );
        }
    }

    /// The renderer names the kind, so it never decides how the I/O side
    /// treats the request: a `Document` it asks for is still a subresource
    /// (`Asset`), and only the mixed-content handling and destination follow
    /// the kind.
    #[test]
    fn a_renderer_named_document_stays_a_subresource() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let _in_rt = rt.enter();
        let (event_tx, _events) = tokio::sync::broadcast::channel(16);
        let ctx = Arc::new(crate::engine::EngineContext {
            event_tx,
            ..Default::default()
        });
        let io = crate::net::io_runtime::spawn_io_thread(ctx);
        let loader = BrokeredLoader::new(ZoneId::new(), None, io.subscribe());
        let page = Url::parse("https://site.test/").unwrap();
        let url = Url::parse("http://site.test/frame.html").unwrap();

        let req = loader.request(
            &url,
            ResourceKind::Document,
            Some((page.clone(), ReferrerPolicy::NoReferrer)),
        );
        assert_eq!(req.kind, gosub_sonar::net::types::ResourceKind::Asset);
        assert_eq!(
            req.referrer_policy,
            ReferrerPolicy::NoReferrer,
            "the document's policy rides along"
        );
        let image = loader.request(
            &url,
            ResourceKind::Image { imageset: false },
            Some((page, ReferrerPolicy::default())),
        );
        assert_ne!(
            (req.mixed_content, req.destination),
            (image.mixed_content, image.destination),
            "the kind still picks the mixed-content handling"
        );
    }

    /// A loader bound to a navigation registers it for each request, which is how the
    /// security state knows the page a load was for.
    #[test]
    fn a_bound_loader_registers_its_navigation_per_request() {
        let (io_tx, _io_rx) = tokio::sync::mpsc::unbounded_channel();
        let loader = BrokeredLoader::new(ZoneId::new(), None, io_tx);
        let page = Url::parse("https://a.test/").unwrap();
        let nav = NavigationId::new();
        let bound = BrokeredLoader {
            document: Some((page.clone(), ReferrerPolicy::default())),
            navigation: Some(nav),
            ..loader.clone()
        };
        let url = Url::parse("https://cdn.test/a.png").unwrap();

        let req = bound.request(&url, ResourceKind::Stylesheet, bound.document.clone());
        assert_eq!(REF_REGISTRY.request_navigation(req.req_id), Some(nav));
        REF_REGISTRY.forget_request(req.req_id);
        assert_eq!(REF_REGISTRY.request_navigation(req.req_id), None);

        let req = loader.request(&url, ResourceKind::Stylesheet, None);
        assert_eq!(REF_REGISTRY.request_navigation(req.req_id), None);
    }

    /// A load drops what its request registered once the reply is in, also when no tab owns
    /// it and no observer would.
    #[test]
    fn a_load_without_a_tab_leaves_nothing_registered() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _in_rt = rt.enter();
        let (event_tx, _events) = tokio::sync::broadcast::channel(16);
        let ctx = Arc::new(crate::engine::EngineContext {
            event_tx,
            ..Default::default()
        });
        let io = crate::net::io_runtime::spawn_io_thread(ctx);
        let loader = BrokeredLoader::new(ZoneId::new(), None, io.subscribe());
        let bound = BrokeredLoader {
            navigation: Some(NavigationId::new()),
            ..loader
        };

        let req = bound.request(
            &Url::parse("data:text/plain,hello").unwrap(),
            ResourceKind::Stylesheet,
            None,
        );
        let req_id = req.req_id;
        assert!(REF_REGISTRY.request_meta(req_id).is_some());
        assert!(matches!(bound.fetch(req), Ok(FetchResult::Buffered { .. })));
        assert_eq!(REF_REGISTRY.request_meta(req_id), None);
        assert_eq!(REF_REGISTRY.request_navigation(req_id), None);
    }

    /// A load that timed out may still be queued on the I/O side, which reads its navigation
    /// when it starts it: the load keeps what it registered, so it does not count under the
    /// page committed by then. Once the I/O side lets go of it unanswered, which is all it does
    /// with a load cancelled before it started, the registration goes too.
    #[test]
    fn a_timed_out_load_keeps_its_navigation_until_the_io_side_lets_go() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _in_rt = rt.enter();
        // Nothing reads the channel until the loads have timed out.
        let (io_tx, mut io_rx) = tokio::sync::mpsc::unbounded_channel::<IoCommand>();
        let url = Url::parse("http://cdn.test/a.css").unwrap();

        let mut timed_out = Vec::new();
        for tab_id in [Some(TabId::new()), None] {
            let nav = NavigationId::new();
            let loader = BrokeredLoader {
                navigation: Some(nav),
                reply_timeout: Duration::from_millis(20),
                ..BrokeredLoader::new(ZoneId::new(), tab_id, io_tx.clone())
            };
            let req = loader.request(&url, ResourceKind::Stylesheet, None);
            let req_id = req.req_id;
            assert!(matches!(loader.fetch(req), Err(LoadError::TimedOut)));
            assert_eq!(REF_REGISTRY.request_navigation(req_id), Some(nav));
            assert_eq!(
                REF_REGISTRY.request_meta(req_id),
                Some((ResourceKind::Stylesheet, Initiator::Parser))
            );
            timed_out.push(req_id);
        }

        // The I/O side takes the cancelled loads and drops them without a reply or an event.
        while let Ok(command) = io_rx.try_recv() {
            drop(command);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let registered = |id| REF_REGISTRY.request_meta(id).is_some() || REF_REGISTRY.request_navigation(id).is_some();
        while timed_out.iter().any(|&id| registered(id)) {
            assert!(std::time::Instant::now() < deadline, "the registrations stay");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A tab's load the I/O side never got drops what it registered at once.
    #[test]
    fn a_load_the_io_side_never_got_leaves_nothing_registered() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _in_rt = rt.enter();
        let (io_tx, io_rx) = tokio::sync::mpsc::unbounded_channel();
        drop(io_rx);
        let loader = BrokeredLoader {
            navigation: Some(NavigationId::new()),
            ..BrokeredLoader::new(ZoneId::new(), Some(TabId::new()), io_tx)
        };

        let req = loader.request(
            &Url::parse("http://cdn.test/a.css").unwrap(),
            ResourceKind::Stylesheet,
            None,
        );
        let req_id = req.req_id;
        assert!(matches!(loader.fetch(req), Err(LoadError::Failed(_))));
        assert_eq!(REF_REGISTRY.request_navigation(req_id), None);
        assert_eq!(REF_REGISTRY.request_meta(req_id), None);
    }

    /// The I/O side reports a fetch it cancelled by dropping the reply: it is done with the
    /// request, so a tab's load drops what it registered too, before its wait runs out.
    #[test]
    fn a_load_the_io_side_cancelled_leaves_nothing_registered() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _in_rt = rt.enter();
        let (io_tx, mut io_rx) = tokio::sync::mpsc::unbounded_channel::<IoCommand>();
        rt.spawn(async move {
            while let Some(command) = io_rx.recv().await {
                drop(command);
            }
        });
        let loader = BrokeredLoader {
            navigation: Some(NavigationId::new()),
            ..BrokeredLoader::new(ZoneId::new(), Some(TabId::new()), io_tx)
        };

        let req = loader.request(
            &Url::parse("http://cdn.test/a.css").unwrap(),
            ResourceKind::Stylesheet,
            None,
        );
        let req_id = req.req_id;
        assert!(matches!(loader.fetch(req), Err(LoadError::TimedOut)));
        assert_eq!(REF_REGISTRY.request_navigation(req_id), None);
        assert_eq!(REF_REGISTRY.request_meta(req_id), None);
    }

    /// The network kind is `Asset` whatever the renderer named, so the kind it named is
    /// registered per request: the tab's records (a mixed-content finding, the network log)
    /// read it there, as for an in-process load.
    #[test]
    fn a_request_registers_the_kind_the_renderer_named() {
        let (io_tx, _io_rx) = tokio::sync::mpsc::unbounded_channel();
        let loader = BrokeredLoader::new(ZoneId::new(), None, io_tx);
        let page = Url::parse("https://a.test/").unwrap();
        let url = Url::parse("http://cdn.test/a.css").unwrap();
        let image = ResourceKind::Image { imageset: false };

        for kind in [ResourceKind::Stylesheet, image, ResourceKind::Document] {
            let req = loader.request(&url, kind, Some((page.clone(), ReferrerPolicy::default())));
            assert_eq!(req.kind, gosub_sonar::net::types::ResourceKind::Asset);
            assert_eq!(REF_REGISTRY.request_meta(req.req_id), Some((kind, Initiator::Parser)));
            REF_REGISTRY.forget_request(req.req_id);
        }
    }
}
