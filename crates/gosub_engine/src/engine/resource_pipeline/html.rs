use crate::engine::types::{IoChannel, PeekBuf, RequestId};
use crate::html::{parse_main_document_stream, EngineDocument, RenderConfiguration, ResourceHint};
use crate::net::req_ref_tracker::REF_REGISTRY;
use crate::net::resource_loader::Fetched;
use crate::net::types::{FetchHandle, FetchRequest, FetchResult, FetchResultMeta, Initiator, SubresourceOf};
use crate::net::{submit_to_io, SharedBody};
use crate::tab::TabId;
use crate::util::spawn_named;
use crate::zone::ZoneId;
use anyhow::anyhow;
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::stream;
use gosub_interface::script::{FetchedScript, PageResponse};
use gosub_shared::timing_guard;
use gosub_sonar::ReferrerPolicy;
use http::Method;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::AsyncRead;
use tokio::task::JoinHandle;
use tokio_util::io::StreamReader;

/// One `oneshot` per stylesheet this parse discovered, keyed by URL.
type SheetBodies = Arc<Mutex<HashMap<String, tokio::sync::oneshot::Receiver<SheetBody>>>>;
/// The same for scripts, where each element that names a URL has a fetch of its own, in
/// document order.
type ScriptBodies = Arc<Mutex<HashMap<String, std::collections::VecDeque<tokio::sync::oneshot::Receiver<SheetBody>>>>>;

/// A fetched stylesheet, or script or web font. `None` when it could not be had.
pub(crate) type SheetBody = Option<Fetched>;

/// Hand a fetched stylesheet to the parse waiting for it, or tell the global hand-off what
/// became of a resource somebody else may be waiting on. Exactly one of the two applies,
/// which is why they share a function: every fetch has to end in one or the other, or a
/// consumer waits for bytes that are never coming.
fn deliver(
    sheet_tx: Option<tokio::sync::oneshot::Sender<SheetBody>>,
    scope: Option<gosub_shared::subresource::Scope>,
    url: &url::Url,
    body: SheetBody,
) {
    match sheet_tx {
        // The receiver is gone when the parse ended without wanting this sheet after all
        // (a cancelled navigation, or a `<link>` the scanner saw and the parser did not).
        Some(tx) => {
            let _ = tx.send(body);
        }
        // Without a scope nothing was announced, so there is nothing to answer: whoever needs
        // these bytes fetches them itself.
        None => {
            let Some(scope) = scope else {
                return;
            };
            match body {
                Some(fetched) => {
                    gosub_shared::subresource::complete(scope, url.as_str(), fetched.content_type, fetched.bytes)
                }
                None => gosub_shared::subresource::abandon(scope, url.as_str()),
            }
        }
    }
}

/// What the pipeline made of a document body.
pub enum ParsedDocument<C: RenderConfiguration> {
    /// Parsed here, with its source when a renderer process may re-parse it.
    Parsed {
        doc: Box<EngineDocument<C>>,
        source: Option<Arc<str>>,
        referrer_policy: ReferrerPolicy,
    },
    /// Not parsed here: the renderer process parses. Only the source is kept.
    SourceOnly {
        source: Arc<str>,
        referrer_policy: ReferrerPolicy,
    },
}

impl<C: RenderConfiguration> ParsedDocument<C> {
    /// The document, its source, and its referrer policy: the response header's, as the
    /// document's own `<meta name="referrer">` left it.
    pub fn into_parts(self) -> (Option<EngineDocument<C>>, Option<Arc<str>>, ReferrerPolicy) {
        match self {
            Self::Parsed {
                doc,
                source,
                referrer_policy,
            } => (Some(*doc), source, referrer_policy),
            Self::SourceOnly {
                source,
                referrer_policy,
            } => (None, Some(source), referrer_policy),
        }
    }
}

#[async_trait]
pub trait HtmlPipeline<C: RenderConfiguration> {
    async fn parse_stream(
        &mut self,
        request: FetchRequest,
        handle: FetchHandle,
        meta: FetchResultMeta,
        peek_buf: PeekBuf,
        body: Arc<SharedBody>,
    ) -> anyhow::Result<ParsedDocument<C>>;

    async fn parse_bytes(
        &mut self,
        request: FetchRequest,
        handle: FetchHandle,
        meta: FetchResultMeta,
        body: &[u8],
    ) -> anyhow::Result<ParsedDocument<C>>;

    /// The web fonts the last parse fetched but kept back, their media conditions not holding
    /// under the environment it loaded them in. Taken, so the tab that installs the document
    /// can register them once they apply.
    fn take_deferred_fonts(&mut self) -> super::webfonts::DeferredFonts {
        super::webfonts::DeferredFonts::default()
    }
}

pub struct HtmlPipelineImpl<C: RenderConfiguration> {
    io_tx: IoChannel,
    zone_id: ZoneId,
    /// The tab these subresources belong to, so the I/O side can attach its
    /// cookies. Subresources previously carried none at all.
    tab_id: TabId,
    /// `Accept-Language` header value sent with discovered subresource requests.
    accept_language: Option<String>,
    /// Max document size in bytes (`net.document.max_bytes`); larger documents are truncated.
    max_document_bytes: usize,
    /// Where `@font-face` fonts are registered, once fetched.
    font_system: Arc<Mutex<C::FontSystem>>,
    /// The tab's viewport and preferences, which decide the `@font-face` rules whose
    /// conditions (`@media`, `media=`) hold.
    media_environment: gosub_css3::media_query::MediaEnvironment,
    /// Also return the parsed document's source text (see
    /// `HtmlParseConfig::capture_source`) - on when the engine renders
    /// out-of-process and its renderer will need to re-parse.
    capture_source: bool,
    /// Keep only the source: the renderer process parses, this process never
    /// runs the HTML parser on page content.
    source_only: bool,
    /// Whether the document's scripts may run (see `HtmlParseConfig::scripting_enabled`).
    scripting: bool,
    /// What runs the document's inline scripts during the parse, if anything.
    scripts: Option<Arc<dyn crate::html::ScriptHostSource>>,
    /// What the last parse's web font load kept back; see [`HtmlPipeline::take_deferred_fonts`].
    deferred_fonts: super::webfonts::DeferredFonts,
    /// The decoder process layout decodes images in, if it has one; the size of an image a
    /// script asks about is read there too.
    image_decoder: Option<Arc<dyn gosub_interface::media_decoder::ImageDecoder>>,
}

impl<C: RenderConfiguration> HtmlPipelineImpl<C> {
    /// Skip parsing here and keep the source for a renderer process.
    pub fn source_only(mut self, on: bool) -> Self {
        self.source_only = on;
        self
    }

    /// Parse for a page whose scripts do not run.
    pub fn scripting(mut self, on: bool) -> Self {
        self.scripting = on;
        self
    }

    /// Run the document's inline scripts through hosts from `scripts`.
    pub fn scripts(mut self, scripts: Option<Arc<dyn crate::html::ScriptHostSource>>) -> Self {
        self.scripts = scripts;
        self
    }

    /// Read the size of a script's images in `decoder`, not in this process.
    pub fn image_decoder(mut self, decoder: Option<Arc<dyn gosub_interface::media_decoder::ImageDecoder>>) -> Self {
        self.image_decoder = decoder;
        self
    }

    /// Load web fonts for this environment rather than the default one.
    pub fn media_environment(mut self, env: gosub_css3::media_query::MediaEnvironment) -> Self {
        self.media_environment = env;
        self
    }

    pub fn new(
        zone_id: ZoneId,
        tab_id: TabId,
        io_tx: IoChannel,
        accept_language: Option<String>,
        max_document_bytes: usize,
        font_system: Arc<Mutex<C::FontSystem>>,
        capture_source: bool,
    ) -> Self {
        Self {
            io_tx,
            zone_id,
            tab_id,
            accept_language,
            max_document_bytes,
            font_system,
            media_environment: gosub_css3::media_query::media_environment(),
            capture_source,
            source_only: false,
            scripting: true,
            scripts: None,
            deferred_fonts: super::webfonts::DeferredFonts::default(),
            image_decoder: None,
        }
    }

    async fn parse_with_reader<R>(
        &mut self,
        request: FetchRequest,
        handle: FetchHandle,
        meta: FetchResultMeta,
        reader: R,
    ) -> anyhow::Result<ParsedDocument<C>>
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        // A renderer process parses this page, so this process never does: no DOM, no
        // prefetch, no stylesheets or fonts - the renderer asks for each of those itself.
        if self.source_only {
            let source = crate::html::read_document_source(
                &meta.final_url,
                reader,
                handle.cancel.clone(),
                self.max_document_bytes,
            )
            .await
            .map_err(|e| anyhow!("Failed to read HTML document: {:?}", e))?;
            handle.cancel.cancel();
            let header_policy = crate::html::header_referrer_policy(&meta.headers).unwrap_or_default();
            let referrer_policy = crate::html::document_referrer_policy(header_policy, &source);
            return Ok(ParsedDocument::SourceOnly {
                source,
                referrer_policy,
            });
        }

        // The main document's request is referenced by the navigation that started it, so its
        // timings can be attributed, and its subresources keyed, without threading a scope
        // through the fetch stack. Anything referenced some other way carries no navigation:
        // it stays unattributed, and its preloads are not offered to the hand-off at all --
        // see `nav_scope` below.
        let navigation = crate::net::req_ref_tracker::REF_REGISTRY
            .from_net(request.reference)
            .and_then(|r| match r {
                crate::net::req_ref_tracker::RequestReference::Navigation(nav_id) => Some(nav_id),
                _ => None,
            });
        let timing_scope = navigation.map(|nav_id| gosub_shared::timing::ScopeId(nav_id.0));
        // Which navigation these preloads belong to. `None` means nobody can say which page
        // asked for them, and a consumer keyed by a navigation could never match them anyway,
        // so nothing is announced and each consumer fetches for itself -- the behaviour from
        // before the hand-off existed, rather than bytes offered to whoever happens to ask.
        let nav_scope = navigation.map(|nav_id| nav_id.as_scope());

        // The response header's policy; the document's own `<meta name="referrer">` may
        // change it as the scan goes, and each hint carries the one in effect where it was.
        let header_policy = crate::html::header_referrer_policy(&meta.headers).unwrap_or_default();
        let settled_policy = Arc::new(std::sync::OnceLock::new());

        // Filled in below, once the pieces the gate needs exist. The parse only reaches for
        // it when a blocking script forces the issue.
        let mut cfg = crate::html::HtmlParseConfig {
            max_bytes: self.max_document_bytes,
            stylesheets: None,
            timing_scope,
            capture_source: self.capture_source,
            referrer_policy: header_policy,
            settled_referrer_policy: Some(settled_policy.clone()),
            scripting_enabled: self.scripting,
            scripts: self.scripts.clone(),
            script_sources: None,
            page_fetch: None,
            media_environment: Some(self.media_environment),
        };

        let io_tx = self.io_tx.clone();
        let zone_id = self.zone_id;
        let tab_id = self.tab_id;
        let parent_ref = request.reference;
        let parent_cancel = handle.cancel.clone();

        let child_handles = Arc::new(Mutex::new(Vec::<FetchHandle>::new()));
        let child_tasks = Arc::new(Mutex::new(Vec::<JoinHandle<()>>::new()));

        // Stylesheet bodies, delivered straight to the code below rather than through the
        // global hand-off. The parser no longer fetches them, so this parse is the only
        // consumer -- a per-parse channel says that, where a process-wide store keyed by URL
        // would leave it looking like anyone's to take.
        let sheet_bodies: SheetBodies = Arc::new(Mutex::new(HashMap::new()));
        // The same for scripts, when this parse runs them: each `<script src>` the scan
        // finds is fetched once, and the parser takes it from here when it gets there.
        let script_bodies: ScriptBodies = Arc::new(Mutex::new(HashMap::new()));
        let scripts_run = self.scripts.as_ref().is_some_and(|scripts| scripts.runs_scripts());

        let child_handles_for_closure = child_handles.clone();
        let child_tasks_for_closure = child_tasks.clone();
        let sheet_bodies_for_closure = sheet_bodies.clone();
        let script_bodies_for_closure = script_bodies.clone();

        let mut sub_headers = http::HeaderMap::new();
        if let Some(langs) = &self.accept_language {
            if let Ok(val) = langs.parse() {
                sub_headers.insert(http::header::ACCEPT_LANGUAGE, val);
            }
        }

        let doc_url = meta.final_url.clone();
        let mut on_discover = |hint: ResourceHint| {
            // A data: URL carries its own bytes, so preloading one hides no latency: there is
            // no connection to open and no round trip to get ahead of. Skipping it here is an
            // optimisation only - a consumer that asks for it still gets it, through the same
            // fetch path as anything else, because the I/O thread serves the scheme itself
            // (see `crate::net::data_url`).
            if hint.url.scheme() == "data" {
                return;
            }
            // A remote document must never pull file:// subresources; don't even submit
            // them (the file loader refuses them again as defense in depth).
            if hint.url.scheme() == "file" && doc_url.scheme() != "file" {
                log::warn!(
                    "refusing file:// subresource {} for remote document {}",
                    hint.url,
                    doc_url
                );
                return;
            }
            let sub_req_id = RequestId::new();
            REF_REGISTRY.register_request(sub_req_id, hint.kind, Initiator::Parser);
            let mut headers = sub_headers.clone();
            if let Ok(val) = hint.kind.accept_header().parse() {
                headers.insert(http::header::ACCEPT, val);
            }
            // The document as referrer serves double duty: gosub-sonar computes the Referer
            // header from it (never for non-http(s) referrers), and the file loader uses it to
            // accept subresources of file:// documents. Its origin turns on mixed-content
            // blocking.
            let sub_url = hint.url.clone();
            let sub_req = FetchRequest::builder(Method::GET, hint.url)
                .with_req_id(sub_req_id)
                .with_reference(parent_ref)
                .with_priority(hint.priority)
                .with_initiator(Initiator::Parser.to_net())
                .with_kind(hint.kind.to_net())
                .with_headers(headers)
                .subresource_of(&doc_url, hint.referrer_policy, hint.kind)
                // Buffered rather than streamed: the body is the point now. It is handed to
                // whichever consumer needs it -- the CSS parser, the media store, the font
                // loader -- each of which used to fetch the same URL a second time over its
                // own blocking client because these bytes were dropped on the floor.
                .with_streaming(false)
                .with_auto_decode(true)
                .build();

            // A stylesheet goes to this parse's own channel; everything else is announced in
            // the global hand-off, where the media store and the font loader look for it.
            let is_stylesheet = matches!(hint.kind, crate::net::types::ResourceKind::Stylesheet);
            let is_script = scripts_run && matches!(hint.kind, crate::net::types::ResourceKind::Script { .. });
            let sheet_tx = if is_stylesheet {
                let (tx, rx) = tokio::sync::oneshot::channel();
                sheet_bodies_for_closure.lock().insert(sub_url.to_string(), rx);
                Some(tx)
            } else if is_script {
                let (tx, rx) = tokio::sync::oneshot::channel();
                // behind the one of an earlier element with the same src, not in its place
                script_bodies_for_closure
                    .lock()
                    .entry(sub_url.to_string())
                    .or_default()
                    .push_back(rx);
                Some(tx)
            } else {
                if let Some(scope) = nav_scope {
                    gosub_shared::subresource::begin(scope, sub_url.as_str());
                }
                None
            };

            let io_tx_cloned = io_tx.clone();
            let parent_cancel_cloned = parent_cancel.clone();
            let child_handles = child_handles_for_closure.clone();
            let child_tasks = child_tasks_for_closure.clone();

            // Parent cancelled, so there is no fetch to make -- but this resource has just
            // been announced, and an announcement that goes unanswered is worse than never
            // making one: the entry stays in flight, and every later consumer of that URL
            // waits out the full timeout for bytes nobody is bringing.
            if parent_cancel_cloned.is_cancelled() {
                deliver(sheet_tx, nav_scope, &sub_url, None);
                return;
            }

            let join_handle = spawn_named("html-sub-resource", async move {
                match submit_to_io(zone_id, Some(tab_id), sub_req, io_tx_cloned, Some(parent_cancel_cloned)).await {
                    Ok((child_handle, rx)) => {
                        child_handles.lock().push(child_handle);

                        let delivered = match rx.await {
                            Ok(FetchResult::Buffered { meta, body }) if meta.status == 200 && !body.is_empty() => {
                                Some(Fetched {
                                    url: meta.final_url.to_string(),
                                    content_type: meta.content_type.clone(),
                                    bytes: body.to_vec(),
                                    opaque: meta.tainting == gosub_sonar::ResponseTainting::Opaque,
                                })
                            }
                            // Anything else -- a non-200, an empty body, a stream we did not
                            // ask for, a cancellation -- leaves nothing to hand on. Say so
                            // rather than staying silent, or a consumer waits out the timeout
                            // for bytes that are never coming.
                            _ => None,
                        };
                        deliver(sheet_tx, nav_scope, &sub_url, delivered);
                    }
                    Err(e) => {
                        log::warn!("Failed to submit discovered resource request: {:?}", e);
                        deliver(sheet_tx, nav_scope, &sub_url, None);
                    }
                }
            });

            child_tasks.lock().push(join_handle);
        };

        let gate = Arc::new(ParseSheetGate {
            bodies: sheet_bodies.clone(),
            scripts: script_bodies,
            runtime: tokio::runtime::Handle::current(),
            zone_id,
            tab_id,
            io_tx: io_tx.clone(),
            parent_ref,
            parent_cancel: parent_cancel.clone(),
            headers: sub_headers.clone(),
            referrer: doc_url.clone(),
            referrer_policy: settled_policy,
            header_policy,
            image_decoder: self.image_decoder.clone(),
        });
        if scripts_run {
            cfg.script_sources = Some(gate.clone());
            cfg.page_fetch = Some(crate::html::PageFetcher(gate.page_fetch()));
        }
        cfg.stylesheets = Some(gate);

        let was_cancelled = handle.cancel.is_cancelled();

        let _doc_timer = timing_guard!(gosub_shared::timing::Timing::HtmlDocument, meta.final_url.as_str());
        let res = parse_main_document_stream(
            meta.final_url, // This is the base URL
            reader,
            handle.cancel.clone(),
            cfg,
            &mut on_discover,
        )
        .await;

        // Put the linked stylesheets in place. This runs *before* the cancellation below,
        // which would otherwise take the fetches down with it -- and before the document is
        // handed on, so what the tab receives is complete, exactly as it was when the parser
        // fetched the sheets itself.
        let res = match res {
            Ok((mut doc, source, referrer_policy)) => {
                let sheets = SubFetch {
                    zone_id,
                    tab_id,
                    io_tx: &io_tx,
                    parent_ref,
                    parent_cancel: &parent_cancel,
                    headers: &sub_headers,
                    referrer: &doc_url,
                    referrer_policy,
                };
                resolve_pending_stylesheets::<C>(&mut doc, &sheet_bodies, &sheets).await;
                // Fonts are declared in CSS, so they can only be known once the sheets are.
                // Registered before the document is handed on, which is what keeps the first
                // layout from measuring text in a fallback face and having to do it again. The
                // ones kept back under a media condition are not waited for.
                self.deferred_fonts = super::webfonts::load_web_fonts::<C>(
                    &doc,
                    &doc_url,
                    &self.font_system,
                    self.media_environment,
                    &sheets,
                    timing_scope,
                )
                .await;
                Ok((doc, source, referrer_policy))
            }
            Err(e) => Err(e),
        };

        // A navigation that failed or was abandoned takes its subresource fetches with it:
        // nothing is going to consume them. Cancelling the parent cancels every child token,
        // including ones the spawned submission tasks have not created yet.
        //
        // A navigation that *succeeded* does not. Those fetches are the images the document
        // is about to be laid out with, and cancelling them here meant almost every image on
        // a page was reported cancelled, only for the media store to fetch it all over again
        // through its own blocking client -- a second connection, a second transfer, and
        // neither of them visible in the network panel. They finish on their own now, or the
        // next navigation cancels them.
        if was_cancelled || res.is_err() {
            parent_cancel.cancel();

            let joins: Vec<JoinHandle<()>> = {
                let mut g = child_tasks.lock();
                std::mem::take(&mut *g)
            };

            for jh in joins {
                let _ = jh.await;
            }
        }

        res.map(|(doc, source, referrer_policy)| ParsedDocument::Parsed {
            doc: Box::new(doc),
            source,
            referrer_policy,
        })
        .map_err(|e| anyhow!("Failed to parse HTML document: {:?}", e))
    }
}

#[async_trait]
impl<C: RenderConfiguration> HtmlPipeline<C> for HtmlPipelineImpl<C> {
    async fn parse_stream(
        &mut self,
        request: FetchRequest,
        handle: FetchHandle,
        meta: FetchResultMeta,
        peek_buf: PeekBuf,
        shared: Arc<SharedBody>,
    ) -> anyhow::Result<ParsedDocument<C>> {
        // Lossless: a document the parser falls behind on waits for it, not cut short.
        let reader = SharedBody::combined_reader_lossless(peek_buf, shared);
        self.parse_with_reader(request, handle, meta, reader).await
    }

    async fn parse_bytes(
        &mut self,
        request: FetchRequest,
        handle: FetchHandle,
        meta: FetchResultMeta,
        body: &[u8],
    ) -> anyhow::Result<ParsedDocument<C>> {
        // parsing bytes is just creating a stream of those bytes and passing it to the stream reader
        let stream = stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(body))]);
        let reader = StreamReader::new(stream);
        self.parse_with_reader(request, handle, meta, reader).await
    }

    fn take_deferred_fonts(&mut self) -> super::webfonts::DeferredFonts {
        std::mem::take(&mut self.deferred_fonts)
    }
}

/// Serves stylesheets to a parse that has stopped at a script and cannot go on without them.
///
/// Holds everything needed to answer from a thread that is not the runtime's: the receivers
/// for the fetches already in flight, and the means to start one for a link the document scan
/// did not see.
#[derive(Debug)]
struct ParseSheetGate {
    bodies: SheetBodies,
    /// The external scripts in flight, for a parse that runs them.
    scripts: ScriptBodies,
    runtime: tokio::runtime::Handle,
    zone_id: ZoneId,
    tab_id: TabId,
    io_tx: IoChannel,
    parent_ref: gosub_sonar::RequestReference,
    parent_cancel: tokio_util::sync::CancellationToken,
    headers: http::HeaderMap,
    referrer: url::Url,
    /// The document's referrer policy, settled before the parse that asks this starts.
    referrer_policy: Arc<std::sync::OnceLock<gosub_sonar::ReferrerPolicy>>,
    /// The response header's policy, should the document's never have been settled.
    header_policy: gosub_sonar::ReferrerPolicy,
    /// Where the size of a script's image is read; `None` reads it here, as layout does then.
    image_decoder: Option<Arc<dyn gosub_interface::media_decoder::ImageDecoder>>,
}

impl ParseSheetGate {
    /// The body of `url`: the fetch already in flight for it, or a new one for a URL the
    /// document scan did not see.
    async fn body(
        &self,
        waiting: Option<tokio::sync::oneshot::Receiver<SheetBody>>,
        url: &str,
        kind: crate::net::types::ResourceKind,
    ) -> SheetBody {
        self.body_at(waiting, url, kind, crate::net::types::Priority::High, None)
            .await
    }

    /// [`Self::body`], a new fetch going at `priority`, under the element's referrer `policy`
    /// if it has one, else the document's.
    async fn body_at(
        &self,
        waiting: Option<tokio::sync::oneshot::Receiver<SheetBody>>,
        url: &str,
        kind: crate::net::types::ResourceKind,
        priority: crate::net::types::Priority,
        policy: Option<ReferrerPolicy>,
    ) -> SheetBody {
        match waiting {
            Some(rx) => rx.await.ok().flatten(),
            None => {
                fetch_subresource_at(
                    url,
                    kind,
                    priority,
                    &SubFetch {
                        zone_id: self.zone_id,
                        tab_id: self.tab_id,
                        io_tx: &self.io_tx,
                        parent_ref: self.parent_ref,
                        parent_cancel: &self.parent_cancel,
                        headers: &self.headers,
                        referrer: &self.referrer,
                        referrer_policy: policy
                            .or_else(|| self.referrer_policy.get().copied())
                            .unwrap_or(self.header_policy),
                    },
                )
                .await
            }
        }
    }
}

impl gosub_html5::parser::StylesheetSource for ParseSheetGate {
    fn fetch_blocking(&self, urls: &[String]) -> Vec<Option<(String, Vec<u8>)>> {
        // `block_on` from the parse's thread: the document's script thread, or a
        // `spawn_blocking` one when it has none. Allowed precisely because neither is a
        // runtime worker: this thread is meant to sit still. The same call from a worker
        // would deadlock the runtime it is waiting on.
        self.runtime.block_on(async {
            let mut out = Vec::with_capacity(urls.len());
            for url in urls {
                let waiting = self.bodies.lock().remove(url);
                let body = self
                    .body(waiting, url, crate::net::types::ResourceKind::Stylesheet)
                    .await;
                out.push(body.map(|fetched| (fetched.url, fetched.bytes)));
            }
            out
        })
    }
}

impl gosub_html5::parser::ScriptSource for ParseSheetGate {
    fn fetch_blocking(&self, url: &str) -> Option<FetchedScript> {
        // on the parse's thread, which is no runtime worker, like the stylesheets above
        let waiting = self.scripts.lock().get_mut(url).and_then(|fetches| fetches.pop_front());
        let fetched = self.runtime.block_on(self.body(
            waiting,
            url,
            crate::net::types::ResourceKind::Script { blocking: true },
        ))?;

        Some(fetched_script(&fetched))
    }

    fn image_size_blocking(&self, url: &str, referrer_policy: &str) -> Option<(u32, u32)> {
        // on a fetch thread of the script host, which is no runtime worker either; at the
        // priority layout fetches images at, and under the policy the image's own fetch has
        let fetched = self.runtime.block_on(self.body_at(
            None,
            url,
            crate::net::types::ResourceKind::Image { imageset: false },
            crate::net::types::Priority::Low,
            crate::html::policy_token(referrer_policy),
        ))?;
        image_size(
            self.image_decoder.as_deref(),
            fetched.content_type.as_deref(),
            &fetched.bytes,
        )
    }
}

/// The most bytes of a response a page's script gets; a longer one is a network error.
const PAGE_RESPONSE_MAX_BYTES: usize = 16 * 1024 * 1024;

impl ParseSheetGate {
    /// Makes a request of the page's scripts with the document's cookies and referrer,
    /// blocking. Only to the document's own origin over http(s), redirects included: no CORS
    /// yet, so anything else is a network error and is not sent. A method a script may not
    /// use refuses the request; a header it may not set is dropped.
    fn request_blocking(&self, request: &gosub_interface::script::PageRequest) -> Option<PageResponse> {
        use gosub_sonar::net::cors::{is_forbidden_method, is_forbidden_request_header_value};

        let url = url::Url::parse(&request.url).ok()?;
        if !matches!(url.scheme(), "http" | "https") || url.origin() != self.referrer.origin() {
            log::info!(
                "refusing a script's request for {url} from {}: not same-origin",
                self.referrer
            );
            return None;
        }
        let method = Method::from_bytes(request.method.as_bytes()).ok()?;
        if is_forbidden_method(&method) {
            return None;
        }
        let mut headers = self.headers.clone();
        for (name, value) in &request.headers {
            let (Ok(name), Ok(value)) = (
                http::HeaderName::from_bytes(name.as_bytes()),
                http::HeaderValue::from_str(value),
            ) else {
                return None;
            };
            if !is_forbidden_request_header_value(&name, &value) {
                headers.append(name, value);
            }
        }

        let kind = crate::net::types::ResourceKind::Fetch;
        let req_id = RequestId::new();
        REF_REGISTRY.register_request(req_id, kind, Initiator::Script);
        let mut req = FetchRequest::builder(method, url)
            .with_req_id(req_id)
            .with_reference(self.parent_ref)
            .with_priority(crate::net::types::Priority::High)
            .with_initiator(Initiator::Script.to_net())
            .with_kind(kind.to_net())
            .with_headers(headers)
            .subresource_of(
                &self.referrer,
                self.referrer_policy.get().copied().unwrap_or(self.header_policy),
                kind,
            )
            // sonar refuses a hop off the origin, a redirect too
            .with_mode(gosub_sonar::RequestMode::SameOrigin)
            .with_max_bytes(PAGE_RESPONSE_MAX_BYTES)
            .with_streaming(false)
            .with_auto_decode(true);
        if let Some(body) = &request.body {
            req = req.with_body(crate::net::types::RequestBody::bytes(body.clone()));
        }
        let req = req.build();

        // on a fetch thread of the script host, which is no runtime worker
        let started = std::time::Instant::now();
        let result = self.runtime.block_on(async {
            match submit_to_io(
                self.zone_id,
                Some(self.tab_id),
                req,
                self.io_tx.clone(),
                Some(self.parent_cancel.clone()),
            )
            .await
            {
                Ok((_handle, rx)) => rx.await.ok(),
                Err(_) => None,
            }
        });
        crate::telemetry::net_load(&request.url, Some(self.tab_id), started, result.as_ref());
        match result {
            Some(FetchResult::Buffered { meta, body }) => Some(PageResponse {
                url: meta.final_url.to_string(),
                status: meta.status,
                status_text: meta.status_text.clone(),
                headers: meta
                    .readable_headers(false)
                    .iter()
                    .filter_map(|(name, value)| Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned())))
                    .collect(),
                body: body.to_vec(),
            }),
            _ => None,
        }
    }

    /// [`Self::request_blocking`] for the page's script host.
    pub(crate) fn page_fetch(self: &Arc<Self>) -> gosub_interface::script::PageFetch {
        let gate = Arc::clone(self);
        Arc::new(move |request| gate.request_blocking(request))
    }
}

/// A script as it came. One from another origin has its errors muted, a `crossorigin` one
/// too: no script is fetched with CORS yet.
pub(crate) fn fetched_script(fetched: &Fetched) -> FetchedScript {
    FetchedScript {
        source: script_text(&fetched.bytes),
        muted_errors: fetched.opaque,
    }
}

/// The bytes of a script as text: UTF-8, without a byte order mark. A `charset` on the
/// element or the response is not looked at.
fn script_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);

    String::from_utf8_lossy(bytes).into_owned()
}

/// The natural width and height of an image of type `content_type`, for its `img` element's
/// `load` event; `None` for bytes no decoder of layout takes, which is its `error`. Read where
/// layout decodes: in `decoder`, the decoder process, when there is one, else here with the
/// decoders layout uses. A raster image's size comes from its header when that can be read;
/// an SVG is parsed, and a dimension it does not give is 0.
pub(crate) fn image_size(
    decoder: Option<&dyn gosub_interface::media_decoder::ImageDecoder>,
    content_type: Option<&str>,
    bytes: &[u8],
) -> Option<(u32, u32)> {
    use gosub_interface::media_decoder::BrokeredDecode;
    use gosub_render_pipeline::common::media::{DecodedMedia, MediaDecoderRegistry, RasterDecoder, SvgDecoder};

    let px = |length: Option<f32>| length.map_or(0, |length| length.round() as u32);
    if let Some(decoder) = decoder {
        if let Ok(size) = decoder.dimensions(content_type, bytes) {
            return Some(size);
        }
        // the child answers the size of no SVG, nor of a raster whose header it cannot read
        let BrokeredDecode::Raster(image) = decoder.decode(content_type, bytes).ok()?;
        return Some(match image.natural {
            Some(natural) => (px(natural.width), px(natural.height)),
            None => (image.intrinsic_width, image.intrinsic_height),
        });
    }

    static DECODERS: std::sync::OnceLock<MediaDecoderRegistry> = std::sync::OnceLock::new();
    let decoders = DECODERS.get_or_init(|| {
        let mut registry = MediaDecoderRegistry::new();
        registry.register(Box::new(RasterDecoder));
        // fonts only matter to `<text>`, which is not drawn here
        registry.register(Box::new(SvgDecoder::without_system_fonts()));
        registry
    });
    if let Some(size) = decoders.dimensions(content_type, bytes) {
        return Some(size);
    }
    match decoders.decode(content_type, bytes).ok()? {
        DecodedMedia::Raster(image) => Some((image.intrinsic_width(), image.intrinsic_height())),
        DecodedMedia::Vector(_, natural) => Some((px(natural.width), px(natural.height))),
    }
}

/// What the post-parse stages need to fetch something the document scan missed.
pub(crate) struct SubFetch<'a> {
    pub(crate) zone_id: ZoneId,
    pub(crate) tab_id: TabId,
    pub(crate) io_tx: &'a IoChannel,
    pub(crate) parent_ref: gosub_sonar::RequestReference,
    pub(crate) parent_cancel: &'a tokio_util::sync::CancellationToken,
    pub(crate) headers: &'a http::HeaderMap,
    pub(crate) referrer: &'a url::Url,
    /// The document's referrer policy.
    pub(crate) referrer_policy: gosub_sonar::ReferrerPolicy,
}

impl SubFetch<'_> {
    /// The same, owning what it borrows, for a fetch that outlives the parse.
    pub(crate) fn to_owned(&self) -> OwnedSubFetch {
        OwnedSubFetch {
            zone_id: self.zone_id,
            tab_id: self.tab_id,
            io_tx: self.io_tx.clone(),
            parent_ref: self.parent_ref,
            parent_cancel: self.parent_cancel.clone(),
            headers: self.headers.clone(),
            referrer: self.referrer.clone(),
            referrer_policy: self.referrer_policy,
        }
    }
}

/// A [`SubFetch`] that owns its parts, so a spawned task can hold it.
pub(crate) struct OwnedSubFetch {
    zone_id: ZoneId,
    tab_id: TabId,
    io_tx: IoChannel,
    parent_ref: gosub_sonar::RequestReference,
    parent_cancel: tokio_util::sync::CancellationToken,
    headers: http::HeaderMap,
    referrer: url::Url,
    referrer_policy: gosub_sonar::ReferrerPolicy,
}

impl OwnedSubFetch {
    pub(crate) fn as_sub_fetch(&self) -> SubFetch<'_> {
        SubFetch {
            zone_id: self.zone_id,
            tab_id: self.tab_id,
            io_tx: &self.io_tx,
            parent_ref: self.parent_ref,
            parent_cancel: &self.parent_cancel,
            headers: &self.headers,
            referrer: &self.referrer,
            referrer_policy: self.referrer_policy,
        }
    }
}

/// Fetch and parse the stylesheets the parser recorded, and slot them into the cascade.
///
/// The parser records a `<link rel=stylesheet>` and moves on; this is where the sheet
/// actually arrives. Nearly all of them are already in flight -- the document scan submits
/// every link it can see before the parse even starts -- so this is usually a wait on a
/// fetch that is nearly done, not the start of one.
///
/// A sheet that fails to load leaves no gap and no error: the document renders without it,
/// which is what a browser does and what this code did when the parser fetched them itself.
async fn resolve_pending_stylesheets<C: RenderConfiguration>(
    doc: &mut EngineDocument<C>,
    bodies: &SheetBodies,
    fetch: &SubFetch<'_>,
) {
    use gosub_interface::document::{Document as _, PendingStylesheet};

    let mut pending = doc.take_pending_stylesheets();
    if pending.is_empty() {
        return;
    }
    // Ascending, so the running offset below is correct.
    pending.sort_by_key(|sheet| sheet.position);

    let mut inserted = 0usize;
    for PendingStylesheet { position, url, media } in pending {
        // Taken before the await: holding the guard across it would make this future
        // non-Send, and the whole pipeline with it.
        let waiting = bodies.lock().remove(&url);
        let body = match waiting {
            // Already in flight from the document scan: wait for the bytes.
            Some(rx) => rx.await.ok().flatten(),
            // The scan did not see this link -- it reads raw HTML with a regex, and a
            // `<link>` can be written in ways it does not match. Fetch it now, through the
            // same path, rather than reaching for a client of our own.
            None => fetch_subresource(&url, crate::net::types::ResourceKind::Stylesheet, fetch).await,
        };
        // Everything already slotted in sat at or before this position, so each one
        // shifts this sheet one place further along.
        if insert_fetched_sheet::<C>(doc, position + inserted, &url, media.as_deref(), body) {
            inserted += 1;
        }
    }
}

/// [`resolve_pending_stylesheets`] for a caller with no runtime to await on: a renderer
/// process, whose every fetch is a blocking round trip to the broker.
#[cfg(all(feature = "process-isolation", target_os = "linux"))]
pub(crate) fn resolve_pending_stylesheets_blocking<C: RenderConfiguration>(
    doc: &mut EngineDocument<C>,
    fetch: &dyn Fn(&str) -> SheetBody,
) {
    use gosub_interface::document::{Document as _, PendingStylesheet};

    let mut pending = doc.take_pending_stylesheets();
    pending.sort_by_key(|sheet| sheet.position);

    let mut inserted = 0usize;
    for PendingStylesheet { position, url, media } in pending {
        if insert_fetched_sheet::<C>(doc, position + inserted, &url, media.as_deref(), fetch(&url)) {
            inserted += 1;
        }
    }
}

/// Parse a fetched stylesheet and put it at `position` in the cascade, under the `media`
/// attribute of the link that asked for it. `false` when there was nothing usable to put there.
///
/// `url` is the one the link asked for; the sheet is parsed as the one it came from in the end.
///
/// A sheet that fails to load leaves no gap and no error: the document renders without it,
/// which is what a browser does and what this code did when the parser fetched them itself.
fn insert_fetched_sheet<C: RenderConfiguration>(
    doc: &mut EngineDocument<C>,
    position: usize,
    url: &str,
    media: Option<&str>,
    body: SheetBody,
) -> bool {
    use gosub_interface::css3::{CssOrigin, CssSystem};
    use gosub_interface::document::Document as _;

    let Some(Fetched {
        url,
        content_type,
        bytes,
        ..
    }) = body
    else {
        log::warn!("Could not load external stylesheet from {url}");
        return false;
    };
    let url = url.as_str();
    match content_type {
        Some(ref ct) if !ct.starts_with("text/css") => {
            log::warn!("External stylesheet has unexpected content type: {ct}");
        }
        None => log::warn!("External stylesheet has no content type: {url}"),
        _ => {}
    }
    let Ok(css) = String::from_utf8(bytes) else {
        log::warn!("External stylesheet from {url} is not valid UTF-8");
        return false;
    };

    let config = gosub_shared::config::ParserConfig {
        source: Some(url.to_string()),
        ignore_errors: true,
        ..Default::default()
    };
    match <C::CssSystem as CssSystem>::parse_str(&css, config, CssOrigin::Author, url) {
        Ok(mut sheet) => {
            <C::CssSystem as CssSystem>::set_stylesheet_fetched(&mut sheet);
            if let Some(media) = media {
                <C::CssSystem as CssSystem>::set_stylesheet_media(&mut sheet, media);
            }
            doc.insert_stylesheet(position, sheet);
            true
        }
        Err(err) => {
            log::warn!("Error while parsing CSS stylesheet from {url}: {err}");
            false
        }
    }
}

/// Fetch one subresource through the zone's fetcher and wait for it.
pub(crate) async fn fetch_subresource(
    url: &str,
    kind: crate::net::types::ResourceKind,
    fetch: &SubFetch<'_>,
) -> SheetBody {
    fetch_subresource_at(url, kind, crate::net::types::Priority::High, fetch).await
}

/// [`fetch_subresource`] at `priority`: lower for what the page does not need yet.
pub(crate) async fn fetch_subresource_at(
    url: &str,
    kind: crate::net::types::ResourceKind,
    priority: crate::net::types::Priority,
    fetch: &SubFetch<'_>,
) -> SheetBody {
    let parsed = url::Url::parse(url).ok()?;
    // The same refusal the document scan applies: a page from the network does not get to
    // read the disk because it named the file somewhere the scanner could not see.
    if parsed.scheme() == "file" && fetch.referrer.scheme() != "file" {
        log::warn!(
            "refusing file:// subresource {parsed} for remote document {}",
            fetch.referrer
        );
        return None;
    }

    let req_id = RequestId::new();
    REF_REGISTRY.register_request(req_id, kind, Initiator::Parser);
    let req = FetchRequest::builder(Method::GET, parsed)
        .with_req_id(req_id)
        .with_reference(fetch.parent_ref)
        .with_priority(priority)
        .with_initiator(Initiator::Parser.to_net())
        .with_kind(kind.to_net())
        .with_headers(fetch.headers.clone())
        .subresource_of(fetch.referrer, fetch.referrer_policy, kind)
        .with_streaming(false)
        .with_auto_decode(true)
        .build();

    let started = std::time::Instant::now();
    let result = match submit_to_io(
        fetch.zone_id,
        Some(fetch.tab_id),
        req,
        fetch.io_tx.clone(),
        Some(fetch.parent_cancel.clone()),
    )
    .await
    {
        Ok((_handle, rx)) => rx.await.ok(),
        Err(_) => None,
    };
    crate::telemetry::net_load(url, Some(fetch.tab_id), started, result.as_ref());
    match result {
        Some(FetchResult::Buffered { meta, body }) if meta.status == 200 && !body.is_empty() => Some(Fetched {
            url: meta.final_url.to_string(),
            content_type: meta.content_type.clone(),
            bytes: body.to_vec(),
            opaque: meta.tainting == gosub_sonar::ResponseTainting::Opaque,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::events::IoCommand;
    use crate::html::DefaultRenderConfig;
    use crate::net::req_ref_tracker::RequestReference;
    use crate::net::types::{Priority, ResourceKind};
    use crate::NavigationId;
    use std::time::Duration;
    use tokio::sync::mpsc;
    use tokio::time::sleep;
    use url::Url;

    #[test]
    fn an_image_size_comes_from_the_decoders_layout_uses() {
        let mut png = Vec::new();
        image::RgbaImage::new(3, 2)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode");
        assert_eq!(image_size(None, Some("image/png"), &png), Some((3, 2)));
        // the content type is a hint only
        assert_eq!(image_size(None, Some("text/plain"), &png), Some((3, 2)));
        let svg = |root: &str| format!("<svg xmlns='http://www.w3.org/2000/svg' {root}></svg>").into_bytes();
        assert_eq!(
            image_size(None, Some("image/svg+xml"), &svg("width='24' height='12.4px'")),
            Some((24, 12))
        );
        assert_eq!(image_size(None, None, &svg("width='1in' height='2em'")), Some((96, 32)));
        // only a viewBox: loaded, without a natural size
        assert_eq!(image_size(None, None, &svg("viewBox='0 0 10 10'")), Some((0, 0)));
        assert_eq!(
            image_size(
                None,
                Some("text/html"),
                b"<!DOCTYPE html><p>gone</p><svg width='3' height='3'></svg>"
            ),
            None
        );
        assert_eq!(image_size(None, None, b""), None);
    }

    /// A decoder process that answers the size of no SVG, as the real one.
    #[derive(Debug)]
    struct Child;

    impl gosub_interface::media_decoder::ImageDecoder for Child {
        fn decode(
            &self,
            _mime: Option<&str>,
            bytes: &[u8],
        ) -> Result<gosub_interface::media_decoder::BrokeredDecode, gosub_interface::media_decoder::DecodeError>
        {
            use gosub_interface::media_decoder::{BrokeredDecode, DecodeError, NaturalSize, RasterImage};
            if !bytes.starts_with(b"<svg") {
                return Err(DecodeError::Unsupported("not an image".into()));
            }
            Ok(BrokeredDecode::Raster(RasterImage {
                width: 1,
                height: 1,
                intrinsic_width: 300,
                intrinsic_height: 150,
                natural: Some(NaturalSize {
                    width: Some(24.0),
                    height: None,
                    ratio: None,
                }),
                rgba: bytes::Bytes::from_static(&[0; 4]),
            }))
        }

        fn dimensions(
            &self,
            _mime: Option<&str>,
            bytes: &[u8],
        ) -> Result<(u32, u32), gosub_interface::media_decoder::DecodeError> {
            match bytes {
                b"raster" => Ok((5, 6)),
                _ => Err(gosub_interface::media_decoder::DecodeError::Unsupported(
                    "no size".into(),
                )),
            }
        }
    }

    #[test]
    fn with_a_decoder_process_an_image_size_is_read_there() {
        // bytes this process could not read: the answer is the child's
        assert_eq!(image_size(Some(&Child), Some("image/png"), b"raster"), Some((5, 6)));
        // an SVG: the child decodes it and says what it gives of its own size
        assert_eq!(image_size(Some(&Child), None, b"<svg width='24'/>"), Some((24, 0)));
        assert_eq!(image_size(Some(&Child), None, b"neither"), None);
        // a PNG this process reads is still asked of the child
        let mut png = Vec::new();
        image::RgbaImage::new(3, 2)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode");
        assert_eq!(image_size(Some(&Child), None, &png), None);
    }

    // Minimal HTML that triggers 3 resource discoveries: link/script/img + a title.
    const HTML_WITH_RESOURCES: &str = r#"
        <html>
          <head>
            <title> Hello World </title>
            <link rel="stylesheet" href="/style.css">
          </head>
          <body>
            <script src="app.js"></script>
            <img src="images/logo.png">
          </body>
        </html>
    "#;

    /// A `<link media=print>` sheet arrives under its link's condition, not as a plain sheet.
    #[test]
    fn a_fetched_sheet_is_put_under_its_link_media() {
        use gosub_css3::media_query::MediaEnvironment;
        use gosub_interface::document::Document as _;

        let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>("<p>x</p>");
        let body = Some(Fetched {
            url: "https://example.org/p.css".into(),
            content_type: Some("text/css".to_string()),
            bytes: b"p { color: red; }".to_vec(),
            opaque: false,
        });
        assert!(insert_fetched_sheet::<DefaultRenderConfig>(
            &mut doc,
            0,
            "https://example.org/p.css",
            Some("print"),
            body
        ));
        let rule = &doc.stylesheets()[0].rules[0];
        assert!(!rule.media_matches(&MediaEnvironment::default()));
    }

    /// A fetched sheet is marked so, so a relative `url()` in it resolves against its own URL.
    #[test]
    fn a_fetched_sheet_is_its_own_url_base() {
        use gosub_interface::document::Document as _;

        let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>("<p>x</p>");
        let body = Some(Fetched {
            url: "https://example.org/p.css".into(),
            content_type: Some("text/css".to_string()),
            bytes: b"p { color: red; }".to_vec(),
            opaque: false,
        });
        assert!(insert_fetched_sheet::<DefaultRenderConfig>(
            &mut doc,
            0,
            "https://example.org/p.css",
            None,
            body
        ));
        assert!(doc.stylesheets()[0].fetched);
    }

    fn test_meta(base: &str) -> FetchResultMeta {
        let mut meta = FetchResultMeta::synthetic(Url::parse(base).expect("valid url"));
        meta.has_body = true;
        meta
    }

    fn test_request(base: &str) -> (FetchRequest, FetchHandle) {
        let req = FetchRequest::builder(Method::GET, Url::parse(base).unwrap())
            .with_req_id(RequestId::new())
            .with_reference(REF_REGISTRY.to_net(RequestReference::Navigation(NavigationId::new())))
            .with_priority(Priority::High)
            .with_kind(ResourceKind::Document.to_net())
            .with_initiator(Initiator::Parser.to_net())
            .with_streaming(true)
            .with_auto_decode(true)
            .build();

        let handle = FetchHandle {
            req_id: req.req_id,
            cancel: tokio_util::sync::CancellationToken::new(),
        };

        (req, handle)
    }

    /// Helper: start a dummy IO receiver that records child handles and immediately drops reply_tx.
    fn start_dummy_io() -> (IoChannel, Arc<Mutex<Vec<FetchHandle>>>) {
        let (tx, mut rx) = mpsc::unbounded_channel::<IoCommand>();
        let seen_children: Arc<Mutex<Vec<FetchHandle>>> = Arc::new(Mutex::new(vec![]));
        let seen_children_clone = seen_children.clone();

        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    IoCommand::Fetch {
                        zone_id: _,
                        tab_id: _,
                        req: _,
                        handle,
                        reply_tx,
                    } => {
                        // record the child handle so tests can inspect cancellation state later
                        seen_children_clone.lock().push(handle);
                        // drop the sender to unblock the pipeline's `rx.await` without crafting a FetchResult
                        drop(reply_tx);
                    }
                    IoCommand::SetTopLevel { .. }
                    | IoCommand::StartNavigation { .. }
                    | IoCommand::CommitDocument { .. }
                    | IoCommand::SetCacheDisabled { .. }
                    | IoCommand::RegisterZone { .. }
                    | IoCommand::DnsSettingsChanged
                    | IoCommand::DnsFilesChanged => { /* not used here */ }
                    IoCommand::ShutdownZone { reply_tx, .. }
                    | IoCommand::ClearDnsCache { reply_tx }
                    | IoCommand::DnsPromptChanged { reply_tx } => {
                        let _ = reply_tx.send(());
                    }
                    #[cfg(feature = "process-isolation")]
                    IoCommand::AuditNet { reply_tx } => {
                        let _ = reply_tx.send(None);
                    }
                    #[cfg(feature = "process-isolation")]
                    IoCommand::NetPid { reply_tx } => {
                        let _ = reply_tx.send(None);
                    }
                }
            }
        });

        (tx, seen_children)
    }

    /// An IO receiver that answers `/style.css`, `/imp.css` and `deep.css` (wherever it is asked
    /// for) with a stylesheet, the first two from `https://cdn.example.com/assets/` as if
    /// redirected there, and records every URL asked for.
    fn start_redirecting_io() -> (IoChannel, Arc<Mutex<Vec<String>>>) {
        let (tx, mut rx) = mpsc::unbounded_channel::<IoCommand>();
        let asked: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let recorded = asked.clone();

        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    IoCommand::Fetch { req, reply_tx, .. } => {
                        recorded.lock().push(req.url.to_string());
                        let (final_url, css) = match req.url.path() {
                            "/style.css" => ("https://cdn.example.com/assets/style.css", "p { color: red }"),
                            "/imp.css" => ("https://cdn.example.com/assets/imp.css", r#"@import "deep.css";"#),
                            path if path.ends_with("/deep.css") => (req.url.as_str(), "p { color: blue }"),
                            _ => continue,
                        };
                        let mut meta = test_meta(final_url);
                        meta.content_type = Some("text/css".into());
                        let _ = reply_tx.send(FetchResult::Buffered {
                            meta,
                            body: bytes::Bytes::from(css),
                        });
                    }
                    IoCommand::ShutdownZone { reply_tx, .. } => {
                        let _ = reply_tx.send(());
                    }
                    _ => {}
                }
            }
        });

        (tx, asked)
    }

    /// A gate for `https://example.com/dir/page` whose IO answers every request with a 404 and
    /// `Set-Cookie`, on a runtime of its own; the requests that reach the IO are kept.
    fn page_gate() -> (
        tokio::runtime::Runtime,
        Arc<ParseSheetGate>,
        Arc<Mutex<Vec<FetchRequest>>>,
    ) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel::<IoCommand>();
        let asked: Arc<Mutex<Vec<FetchRequest>>> = Arc::default();
        let recorded = Arc::clone(&asked);
        runtime.spawn(async move {
            while let Some(cmd) = rx.recv().await {
                if let IoCommand::Fetch { req, reply_tx, .. } = cmd {
                    let mut meta = test_meta(req.url.as_str());
                    meta.status = 404;
                    meta.status_text = "Not Found".into();
                    meta.headers.insert("x-a", http::HeaderValue::from_static("1"));
                    meta.headers.insert("set-cookie", http::HeaderValue::from_static("s=1"));
                    recorded.lock().push(req);
                    let _ = reply_tx.send(FetchResult::Buffered {
                        meta,
                        body: Bytes::from_static(b"gone"),
                    });
                }
            }
        });
        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::ACCEPT_LANGUAGE, http::HeaderValue::from_static("nl"));
        let gate = Arc::new(ParseSheetGate {
            bodies: Arc::default(),
            scripts: Arc::default(),
            runtime: runtime.handle().clone(),
            zone_id: ZoneId::new(),
            tab_id: TabId::new(),
            io_tx: tx,
            parent_ref: REF_REGISTRY.to_net(RequestReference::Navigation(NavigationId::new())),
            parent_cancel: tokio_util::sync::CancellationToken::new(),
            headers,
            referrer: Url::parse("https://example.com/dir/page").unwrap(),
            referrer_policy: Arc::new(std::sync::OnceLock::new()),
            header_policy: ReferrerPolicy::NoReferrer,
            image_decoder: None,
        });
        (runtime, gate, asked)
    }

    fn page_request(method: &str, url: &str, headers: &[(&str, &str)]) -> gosub_interface::script::PageRequest {
        gosub_interface::script::PageRequest {
            method: method.to_owned(),
            url: url.to_owned(),
            headers: headers
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect(),
            body: None,
        }
    }

    /// A script's request goes out as the page's: its referrer, policy and reference (for the
    /// cookies), same-origin mode so no redirect leaves the origin, and a cap on the body. The
    /// answer has any status and no `Set-Cookie`.
    #[test]
    fn a_page_request_goes_out_as_the_documents_and_comes_back_with_its_status() {
        let (_runtime, gate, asked) = page_gate();
        let mut request = page_request(
            "POST",
            "https://example.com/vote?id=1",
            &[("X-B", "2"), ("content-type", "a/b")],
        );
        request.body = Some(b"how=up".to_vec());

        let response = gate.page_fetch()(&request).expect("an answer");
        assert_eq!(response.status, 404);
        assert_eq!(response.status_text, "Not Found");
        assert_eq!(response.url, "https://example.com/vote?id=1");
        assert_eq!(response.body, b"gone");
        assert_eq!(response.headers, [("x-a".to_owned(), "1".to_owned())]);

        let asked = asked.lock();
        let req = &asked[0];
        assert_eq!(req.method, Method::POST);
        assert_eq!(
            req.referrer.as_ref().map(Url::as_str),
            Some("https://example.com/dir/page")
        );
        assert_eq!(req.referrer_policy, ReferrerPolicy::NoReferrer);
        assert_eq!(req.reference, gate.parent_ref);
        assert_eq!(req.mode, gosub_sonar::RequestMode::SameOrigin);
        assert_eq!(req.max_bytes, Some(PAGE_RESPONSE_MAX_BYTES));
        assert_eq!(req.headers.get("x-b").unwrap(), "2");
        assert_eq!(req.headers.get("content-type").unwrap(), "a/b");
        assert_eq!(req.headers.get("accept-language").unwrap(), "nl");
        assert_eq!(
            req.body.as_ref().and_then(|b| b.as_bytes()).map(|b| &b[..]),
            Some(&b"how=up"[..])
        );
    }

    /// What a script may not ask for is not sent: another origin, another scheme, a forbidden
    /// method. A header it may not set is dropped from a request that is sent.
    #[test]
    fn a_page_request_stays_on_the_documents_origin() {
        let (_runtime, gate, asked) = page_gate();
        let fetch = gate.page_fetch();

        for url in [
            "https://other.example/x",
            "http://example.com/x",
            "https://example.com:8443/x",
            "file:///etc/passwd",
            "data:text/plain,x",
            "about:blank",
            "not a url",
        ] {
            assert_eq!(fetch(&page_request("GET", url, &[])), None, "{url}");
        }
        for method in ["CONNECT", "trace", "TRACK", "not a method"] {
            assert_eq!(
                fetch(&page_request(method, "https://example.com/x", &[])),
                None,
                "{method}"
            );
        }
        assert!(asked.lock().is_empty(), "nothing was sent");

        let sent = fetch(&page_request(
            "GET",
            "https://example.com/x",
            &[
                ("Cookie", "a=1"),
                ("Host", "evil"),
                ("Referer", "https://evil/"),
                ("Sec-X", "1"),
                ("X-Ok", "1"),
            ],
        ));
        assert!(sent.is_some());
        let asked = asked.lock();
        let headers = &asked[0].headers;
        assert_eq!(headers.get("x-ok").unwrap(), "1");
        for name in ["cookie", "host", "referer", "sec-x"] {
            assert!(headers.get(name).is_none(), "{name} was sent");
        }
    }

    /// A redirected stylesheet is the stylesheet at the URL it was redirected to: its relative
    /// URLs, and the `@import`s in it, resolve against that one. Through the document scan, a
    /// script that waits for the sheets before it, and an `@import`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_redirected_stylesheet_resolves_against_where_it_came_from() {
        for html in [
            r#"<link rel="stylesheet" href="/style.css"><p>x</p>"#,
            r#"<link rel="stylesheet" href="/style.css"><script>1</script><p>x</p>"#,
            r#"<style>@import "/imp.css";</style><p>x</p>"#,
        ] {
            let (io_tx, asked) = start_redirecting_io();
            let mut pipeline = HtmlPipelineImpl::<DefaultRenderConfig>::new(
                ZoneId::new(),
                TabId::new(),
                io_tx,
                None,
                10 * 1024 * 1024,
                Arc::new(Mutex::new(Default::default())),
                false,
            );
            let (req, handle) = test_request("https://example.com/page.html");
            let meta = test_meta("https://example.com/page.html");
            let (doc, _, _) =
                HtmlPipeline::<DefaultRenderConfig>::parse_bytes(&mut pipeline, req, handle, meta, html.as_bytes())
                    .await
                    .expect("parses")
                    .into_parts();
            let doc = doc.expect("parsed in-process");

            if html.contains("@import") {
                let asked = asked.lock().clone();
                assert!(
                    asked.iter().any(|url| url == "https://cdn.example.com/assets/deep.css"),
                    "{html}: asked for {asked:?}"
                );
            } else {
                use gosub_interface::document::Document as _;
                let urls: Vec<String> = doc
                    .stylesheets()
                    .iter()
                    .filter(|sheet| sheet.fetched)
                    .map(|sheet| sheet.url.to_string())
                    .collect();
                assert_eq!(urls, ["https://cdn.example.com/assets/style.css"], "{html}");
            }
        }
    }

    /// The errors of a script whose response is opaque are muted: for one the document scan
    /// fetched, and for one a script asks for later.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_script_from_another_origin_is_run_muted() {
        use crate::engine::script::{DocumentScripts, ScriptThread};
        use gosub_interface::script::{
            Lent, ScriptError, ScriptFetch, ScriptHost, ScriptOrigin, ScriptTerminator, ScriptValue,
        };

        type Seen = Arc<Mutex<Vec<(String, bool)>>>;

        struct Recording(Seen);
        impl ScriptHost for Recording {
            fn execute_with(
                &mut self,
                _: &str,
                origin: &ScriptOrigin,
                _: Lent<'_>,
            ) -> Result<ScriptValue, ScriptError> {
                self.0.lock().push((origin.url.clone(), origin.muted_errors));
                Ok(ScriptValue::Undefined)
            }
            fn microtask_checkpoint_with(&mut self, _: Lent<'_>) -> Result<(), ScriptError> {
                Ok(())
            }
            fn fetch_scripts_with(&mut self, fetch: ScriptFetch) {
                for url in ["https://example.com/late.js", "https://other.test/late.js"] {
                    let script = fetch(url).expect("fetched");
                    self.0.lock().push((url.to_owned(), script.muted_errors));
                }
            }
            fn terminator(&self) -> ScriptTerminator {
                ScriptTerminator::noop()
            }
        }

        let (io_tx, mut rx) = mpsc::unbounded_channel::<IoCommand>();
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                if let IoCommand::Fetch { req, reply_tx, .. } = cmd {
                    let mut meta = test_meta(req.url.as_str());
                    if req.url.host_str() != Some("example.com") {
                        meta.tainting = gosub_sonar::ResponseTainting::Opaque;
                    }
                    let body = Bytes::from_static(b";");
                    let _ = reply_tx.send(FetchResult::Buffered { meta, body });
                }
            }
        });

        let seen = Seen::default();
        let host_seen = Arc::clone(&seen);
        let scripts = DocumentScripts {
            thread: Arc::new(ScriptThread::new(
                Box::new(move || Ok(Box::new(Recording(host_seen)) as Box<dyn ScriptHost>)),
                crate::engine::page_lender::<DefaultRenderConfig>(),
                Arc::default(),
            )),
            scripts_run: true,
            limit: std::time::Duration::from_secs(30),
            on_error: Arc::new(|_| {}),
        };
        let mut pipeline = HtmlPipelineImpl::<DefaultRenderConfig>::new(
            ZoneId::new(),
            TabId::new(),
            io_tx,
            None,
            10 * 1024 * 1024,
            Arc::new(Mutex::new(Default::default())),
            false,
        )
        .scripts(Some(Arc::new(scripts)));
        let (req, handle) = test_request("https://example.com/page.html");
        let meta = test_meta("https://example.com/page.html");
        let html = b"<script src=/own.js></script><script src=https://other.test/a.js></script>";
        HtmlPipeline::<DefaultRenderConfig>::parse_bytes(&mut pipeline, req, handle, meta, html)
            .await
            .expect("parses");

        let expected = [
            ("https://example.com/late.js", false),
            ("https://other.test/late.js", true),
            ("https://example.com/own.js", false),
            ("https://other.test/a.js", true),
        ];
        assert_eq!(*seen.lock(), expected.map(|(url, muted)| (url.to_owned(), muted)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn parse_bytes_discovers_and_submits_subresources() {
        // Arrange
        let (io_tx, seen_children) = start_dummy_io();
        let zone_id = ZoneId::new();
        let mut pipeline = HtmlPipelineImpl::<DefaultRenderConfig>::new(
            zone_id,
            TabId::new(),
            io_tx,
            None,
            10 * 1024 * 1024,
            Arc::new(Mutex::new(Default::default())),
            false,
        );

        let (req, handle) = test_request("https://example.com/path/index.html");
        let meta = test_meta("https://example.com/path/index.html");
        let body = HTML_WITH_RESOURCES.as_bytes();

        // Act
        let (doc, _source, _policy) =
            HtmlPipeline::<DefaultRenderConfig>::parse_bytes(&mut pipeline, req, handle, meta, body)
                .await
                .expect("parse_bytes should succeed")
                .into_parts();
        let doc = doc.expect("parsed in-process");

        // Allow spawned tasks to submit to IO and be recorded
        sleep(Duration::from_millis(10)).await;

        // Assert: title extracted from DOM
        assert_eq!(crate::html::document_title(&doc).as_deref(), Some("Hello World"));

        // Assert: 3 subresources were submitted (stylesheet, script, image)
        let count = seen_children.lock().len();
        assert_eq!(count, 3, "expected 3 subresource fetches, saw {}", count);
    }

    /// The response's `Referrer-Policy` header is the document's policy until a
    /// `<meta name="referrer">` changes it, and each subresource is requested under the policy in
    /// effect where its element sits. Both tiers end up with the same document policy.
    #[tokio::test(flavor = "current_thread")]
    async fn subresources_carry_the_documents_referrer_policy() {
        let html = r#"<html><head>
            <img src="/before.png">
            <meta name="referrer" content="origin">
            <img src="/after.png">
        </head></html>"#;
        let url = "https://example.com/index.html";
        let mut meta = test_meta(url);
        meta.headers.insert("referrer-policy", "no-referrer".parse().unwrap());

        let (io_tx, mut rx) = mpsc::unbounded_channel::<IoCommand>();
        let pipeline = |source_only: bool| {
            HtmlPipelineImpl::<DefaultRenderConfig>::new(
                ZoneId::new(),
                TabId::new(),
                io_tx.clone(),
                None,
                10 * 1024 * 1024,
                Arc::new(Mutex::new(Default::default())),
                false,
            )
            .source_only(source_only)
        };

        let (req, handle) = test_request(url);
        let (_, _, policy) = HtmlPipeline::<DefaultRenderConfig>::parse_bytes(
            &mut pipeline(false),
            req,
            handle,
            meta.clone(),
            html.as_bytes(),
        )
        .await
        .expect("parse_bytes should succeed")
        .into_parts();
        assert_eq!(policy, ReferrerPolicy::Origin);

        let mut seen = HashMap::new();
        while seen.len() < 2 {
            let Some(IoCommand::Fetch { req, .. }) = rx.recv().await else {
                continue;
            };
            seen.insert(req.url.path().to_string(), req.referrer_policy);
        }
        assert_eq!(seen["/before.png"], ReferrerPolicy::NoReferrer);
        assert_eq!(seen["/after.png"], ReferrerPolicy::Origin);

        let (req, handle) = test_request(url);
        let (doc, _, policy) =
            HtmlPipeline::<DefaultRenderConfig>::parse_bytes(&mut pipeline(true), req, handle, meta, html.as_bytes())
                .await
                .expect("parse_bytes should succeed")
                .into_parts();
        assert!(doc.is_none(), "a renderer process parses this one");
        assert_eq!(policy, ReferrerPolicy::Origin);
    }

    /// The rule this replaces was "cancel every subresource when the parse ends", which read
    /// as tidiness and behaved as waste: an image still in flight was cancelled and then
    /// fetched all over again by the media store, on a second connection, out of sight of
    /// the network panel. On a page whose images are slower than its HTML -- which is most
    /// pages -- that was nearly all of them.
    #[tokio::test(flavor = "current_thread")]
    async fn parse_bytes_leaves_subresource_fetches_running_when_the_parse_succeeds() {
        // Arrange
        let (io_tx, seen_children) = start_dummy_io();
        let zone_id = ZoneId::new();
        let mut pipeline = HtmlPipelineImpl::<DefaultRenderConfig>::new(
            zone_id,
            TabId::new(),
            io_tx,
            None,
            10 * 1024 * 1024,
            Arc::new(Mutex::new(Default::default())),
            false,
        );

        let (req, handle) = test_request("https://example.com/");
        let meta = test_meta("https://example.com/");
        let body = HTML_WITH_RESOURCES.as_bytes();

        // Act
        let _ = HtmlPipeline::<DefaultRenderConfig>::parse_bytes(&mut pipeline, req, handle, meta, body)
            .await
            .expect("parse ok");

        // Give the pipeline a tick to do anything it means to do after the parse.
        sleep(Duration::from_millis(10)).await;

        // Assert: the fetches are still alive, because the document is about to be laid out
        // with what they bring back.
        let children = seen_children.lock();
        assert!(!children.is_empty(), "expected subresource children to be recorded");
        for h in children.iter() {
            assert!(
                !h.cancel.is_cancelled(),
                "a subresource fetch should outlive a parse that succeeded"
            );
        }
    }

    /// The other half of the rule: a navigation nobody is waiting for takes its fetches with
    /// it. Cancelled before the parse begins, so nothing is submitted at all.
    #[tokio::test(flavor = "current_thread")]
    async fn parse_bytes_submits_nothing_for_an_abandoned_navigation() {
        let (io_tx, seen_children) = start_dummy_io();
        let zone_id = ZoneId::new();
        let mut pipeline = HtmlPipelineImpl::<DefaultRenderConfig>::new(
            zone_id,
            TabId::new(),
            io_tx,
            None,
            10 * 1024 * 1024,
            Arc::new(Mutex::new(Default::default())),
            false,
        );

        let (req, handle) = test_request("https://example.com/");
        handle.cancel.cancel();
        let meta = test_meta("https://example.com/");

        let result = HtmlPipeline::<DefaultRenderConfig>::parse_bytes(
            &mut pipeline,
            req,
            handle,
            meta,
            HTML_WITH_RESOURCES.as_bytes(),
        )
        .await;

        assert!(result.is_err(), "an abandoned navigation should not produce a document");
        sleep(Duration::from_millis(10)).await;
        assert!(
            seen_children.lock().is_empty(),
            "an abandoned navigation should not fetch subresources"
        );
    }
}
