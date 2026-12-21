use cow_utils::CowUtils;
pub use gosub_sonar::net::types::{
    BodyStream, FetchRequest, FetchRequestBuilder, FetchResult, FetchResultMeta, NetError, Priority, RequestBody,
};

/// Engine-side handle for an in-flight fetch.
///
/// gosub-sonar 0.2.0 removed its public `FetchHandle` (the request-coalescing key is
/// internal to the fetcher now; `Fetcher::submit` takes a bare `CancellationToken`).
/// The engine keeps its own handle carrying what its pipelines actually use: the
/// request id for bookkeeping and the token that cancels the fetch and its children.
#[derive(Debug, Clone)]
pub struct FetchHandle {
    pub req_id: gosub_sonar::types::RequestId,
    pub cancel: tokio_util::sync::CancellationToken,
}

/// What kind of resource is being fetched.
///
/// gosub-sonar only distinguishes coarse categories (`Primary`/`Asset`/`Other`), so the
/// engine keeps this richer classification for its own events and pipelines and maps it
/// down via [`ResourceKind::to_net`] when building a `FetchRequest`. The original rich
/// value is kept per request in the
/// [`REF_REGISTRY`](crate::net::req_ref_tracker::REF_REGISTRY) so fetcher callbacks can
/// recover it.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ResourceKind {
    Document,
    Stylesheet,
    Script {
        blocking: bool,
    },
    /// `imageset` when the `<img>` uses `srcset` or `<picture>`: Fetch's initiator, which Mixed
    /// Content treats differently.
    Image {
        imageset: bool,
    },
    Font,
    Media,
    Xhr,
    Fetch,
    WebSocket,
    Other,
}

impl ResourceKind {
    /// The `Accept` request-header value a browser sends for this resource kind. Only image types
    /// the engine decodes are named: a server negotiating formats would otherwise pick one it
    /// cannot show. The raster decoder has no AVIF support, and `image/*` and `*/*` would still
    /// match `image/avif`, so it is refused outright with `q=0` (RFC 9110 §12.5.1: the more
    /// specific range wins).
    pub fn accept_header(self) -> &'static str {
        match self {
            ResourceKind::Document => {
                "text/html,application/xhtml+xml,application/xml;q=0.9,image/webp,image/avif;q=0,*/*;q=0.8"
            }
            ResourceKind::Stylesheet => "text/css,*/*;q=0.1",
            ResourceKind::Image { .. } => "image/webp,image/apng,image/svg+xml,image/*,image/avif;q=0,*/*;q=0.8",
            _ => "*/*",
        }
    }

    /// Map to the coarse classification the gosub-sonar fetcher understands.
    pub fn to_net(self) -> gosub_sonar::net::types::ResourceKind {
        match self {
            ResourceKind::Document => gosub_sonar::net::types::ResourceKind::Primary,
            ResourceKind::Other => gosub_sonar::net::types::ResourceKind::Other,
            _ => gosub_sonar::net::types::ResourceKind::Asset,
        }
    }

    /// What happens to this kind of subresource when a secure document asks for it over plain
    /// `http` (Mixed Content 4.1, "upgrade a mixed content request to a potentially trustworthy
    /// URL, if appropriate"): an image is upgraded to `https`, with no fallback, unless its host
    /// is an IP address; everything else is blockable and refused, an image chosen through
    /// `srcset` or `<picture>` included (its initiator is `imageset`).
    ///
    /// The image rule is sonar's: `Block` upgrades a request with destination `image` on a
    /// domain host, at every redirect hop, so a plain image goes out with that destination (see
    /// [`ResourceKind::destination`]). `Media` is upgraded on an IP host too, which 4.1 does
    /// not do: its destination is audio or video, the kind does not say which, and without one
    /// sonar's rule would block it on every host.
    pub fn mixed_content(self) -> gosub_sonar::MixedContentPolicy {
        match self {
            ResourceKind::Media => gosub_sonar::MixedContentPolicy::Upgrade,
            _ => gosub_sonar::MixedContentPolicy::Block,
        }
    }

    /// The Fetch destination the fetcher is told, which `Sec-Fetch-Dest` and the mixed-content
    /// check go by; `None` leaves it `empty`. An `imageset` image gets none: sonar cannot tell
    /// it from a plain image and would upgrade it, where Mixed Content blocks it.
    pub fn destination(self) -> Option<gosub_sonar::RequestDestination> {
        match self {
            ResourceKind::Image { imageset: false } => Some(gosub_sonar::RequestDestination::Image),
            _ => None,
        }
    }

    /// The kind of an image the media store asks for.
    pub fn image(initiator: gosub_render_pipeline::common::media::MediaInitiator) -> Self {
        ResourceKind::Image {
            imageset: initiator == gosub_render_pipeline::common::media::MediaInitiator::ImageSet,
        }
    }

    /// Best-effort mapping back from the coarse net-side classification. Only used as a
    /// fallback when the rich value was not registered for the request.
    pub fn from_net(kind: gosub_sonar::net::types::ResourceKind) -> Self {
        match kind {
            gosub_sonar::net::types::ResourceKind::Primary => ResourceKind::Document,
            gosub_sonar::net::types::ResourceKind::Asset | gosub_sonar::net::types::ResourceKind::Other => {
                ResourceKind::Other
            }
        }
    }
}

/// A request made on a document's behalf.
pub trait SubresourceOf {
    /// This request as a subresource of `document`, used as `kind`: the document's origin, which
    /// the fetcher judges mixed content and `Sec-Fetch-Site` by at every hop and without which
    /// neither applies; the document as referrer, under `policy`, the document's referrer
    /// policy, which decides how much of it the `Referer` shows; and the mixed-content handling
    /// and destination `kind` gets.
    fn subresource_of(self, document: &url::Url, policy: gosub_sonar::ReferrerPolicy, kind: ResourceKind) -> Self;
}

impl SubresourceOf for FetchRequestBuilder {
    fn subresource_of(self, document: &url::Url, policy: gosub_sonar::ReferrerPolicy, kind: ResourceKind) -> Self {
        let builder = self
            .with_origin(document.origin())
            .with_referrer(document.clone())
            .with_referrer_policy(policy)
            .with_mixed_content(kind.mixed_content());
        match kind.destination() {
            Some(destination) => builder.with_destination(destination),
            None => builder,
        }
    }
}

/// Who or what triggered the fetch.
///
/// Same story as [`ResourceKind`]: richer than gosub-sonar's `User`/`Application`/`Other`,
/// mapped down at the fetch boundary.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
pub enum Initiator {
    /// Initiated by the user, UI, or link click
    Navigation,
    /// HTML Parser resource
    Parser,
    /// Initiated by a JS script (or Lua script) (fetch, XHR)
    Script,
    /// CSS @import, font-face
    CSS,
    /// Other undefined type of initiator
    Other,
}

impl Initiator {
    /// Map to the coarse classification the gosub-sonar fetcher understands.
    pub fn to_net(self) -> gosub_sonar::net::types::Initiator {
        match self {
            Initiator::Navigation => gosub_sonar::net::types::Initiator::User,
            Initiator::Parser | Initiator::Script | Initiator::CSS => gosub_sonar::net::types::Initiator::Application,
            Initiator::Other => gosub_sonar::net::types::Initiator::Other,
        }
    }

    /// Best-effort mapping back from the coarse net-side classification. Only used as a
    /// fallback when the rich value was not registered for the request.
    pub fn from_net(initiator: gosub_sonar::net::types::Initiator) -> Self {
        match initiator {
            gosub_sonar::net::types::Initiator::User => Initiator::Navigation,
            gosub_sonar::net::types::Initiator::Application => Initiator::Parser,
            gosub_sonar::net::types::Initiator::Other => Initiator::Other,
        }
    }
}

/// What the server said about a response, in the engine's own vocabulary.
///
/// Same story as [`ResourceKind`] and [`Initiator`]: the network layer's `FetchResultMeta`
/// comes from the external gosub-sonar crate, and putting it in a public event would pin the
/// engine's API to that crate's struct layout. This is the engine-owned shape, built from it
/// at the event boundary. Headers are a plain list rather than a `HeaderMap`, matching
/// [`ResourceEvent::Headers`](crate::events::ResourceEvent::Headers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseInfo {
    /// Final URL, after any redirects.
    pub final_url: url::Url,
    /// HTTP status code.
    pub status: u16,
    /// HTTP status reason phrase.
    pub status_text: String,
    /// Response headers, in the order received. Names are as served; use
    /// [`header`](Self::header) for case-insensitive lookup.
    pub headers: Vec<(String, String)>,
    /// `Content-Length`, when the server gave one.
    pub content_length: Option<u64>,
    /// `Content-Type`, without parameters stripped.
    pub content_type: Option<String>,
    /// Whether a body follows (a `HEAD` response has none).
    pub has_body: bool,
}

impl ResponseInfo {
    /// Case-insensitive header lookup, returning the first match.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Whether `Content-Disposition` marks this as an attachment - i.e. the server asked for
    /// it to be saved rather than displayed.
    pub fn is_attachment(&self) -> bool {
        self.header("content-disposition")
            .is_some_and(|v| v.cow_to_ascii_lowercase().contains("attachment"))
    }

    /// The filename to offer when saving: `Content-Disposition`'s `filename` when present,
    /// otherwise the URL's last path segment, otherwise `"download"`. Never a path - any
    /// directory components are stripped - and never `.` or `..`. Control characters and
    /// the invisible formatting ones are dropped: a right-to-left override would show
    /// `invoice\u{202E}fdp.exe` in a save dialog as `invoiceexe.pdf`.
    pub fn suggested_filename(&self) -> String {
        let from_disposition = self.header("content-disposition").and_then(|v| {
            v.split(';').find_map(|part| {
                let part = part.trim();
                part.strip_prefix("filename=")
                    .map(|f| f.trim_matches('"').to_string())
                    .filter(|f| !f.is_empty())
            })
        });
        let name = from_disposition.or_else(|| {
            self.final_url
                .path_segments()
                .and_then(|mut segments| segments.next_back())
                .filter(|segment| !segment.is_empty())
                .map(|segment| {
                    percent_encoding::percent_decode_str(segment)
                        .decode_utf8_lossy()
                        .into_owned()
                })
        });
        let name = name.unwrap_or_default();
        let name: String = name
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .chars()
            .filter(|&c| !c.is_control() && !is_invisible_format(c))
            .collect();
        let name = name.trim();
        if name.is_empty() || name == "." || name == ".." {
            "download".to_string()
        } else {
            name.to_string()
        }
    }
}

/// A character that changes how a name displays without being seen: the bidi
/// embeddings, overrides, isolates and marks, the zero-width ones, and the line
/// and paragraph separators, which break a name across lines. Not
/// `char::is_control`, which covers only C0 and C1.
fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

impl From<&FetchResultMeta> for ResponseInfo {
    fn from(meta: &FetchResultMeta) -> Self {
        Self {
            final_url: meta.final_url.clone(),
            status: meta.status,
            status_text: meta.status_text.clone(),
            headers: meta
                .headers
                .iter()
                .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or_default().to_string()))
                .collect(),
            content_length: meta.content_length,
            content_type: meta.content_type.clone(),
            has_body: meta.has_body,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use bytes::Bytes;

    use tokio::io::AsyncReadExt;
    use url::Url;

    fn dummy_meta() -> FetchResultMeta {
        let mut meta = FetchResultMeta::synthetic(Url::parse("https://example.org/").unwrap());
        meta.has_body = true;
        meta
    }

    mod response_info {
        use super::super::ResponseInfo;
        use url::Url;

        fn info(url: &str, headers: &[(&str, &str)]) -> ResponseInfo {
            ResponseInfo {
                final_url: Url::parse(url).unwrap(),
                status: 200,
                status_text: "OK".into(),
                headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                content_length: None,
                content_type: None,
                has_body: true,
            }
        }

        #[test]
        fn header_lookup_ignores_case() {
            let i = info("https://example.org/", &[("Content-Disposition", "attachment")]);
            assert_eq!(i.header("content-disposition"), Some("attachment"));
            assert_eq!(i.header("CONTENT-DISPOSITION"), Some("attachment"));
            assert_eq!(i.header("content-type"), None);
        }

        #[test]
        fn attachment_detection_ignores_case() {
            assert!(info(
                "https://example.org/",
                &[("content-disposition", "ATTACHMENT; filename=\"a\"")]
            )
            .is_attachment());
            assert!(!info("https://example.org/", &[("content-disposition", "inline")]).is_attachment());
            assert!(!info("https://example.org/", &[]).is_attachment());
        }

        #[test]
        fn filename_prefers_disposition_then_url_then_fallback() {
            assert_eq!(
                info(
                    "https://example.org/x.bin",
                    &[("content-disposition", "attachment; filename=\"real.pdf\"")]
                )
                .suggested_filename(),
                "real.pdf"
            );
            assert_eq!(info("https://example.org/dir/x.bin", &[]).suggested_filename(), "x.bin");
            // No usable path segment and no disposition.
            assert_eq!(info("https://example.org/", &[]).suggested_filename(), "download");
        }

        #[test]
        fn filename_is_percent_decoded_from_the_url() {
            assert_eq!(
                info("https://example.org/my%20file%20(1).txt", &[]).suggested_filename(),
                "my file (1).txt"
            );
        }

        /// A hostile `Content-Disposition` must not escape the directory the embedder picked.
        #[test]
        fn filename_never_carries_path_separators() {
            for hostile in [
                "attachment; filename=\"../../etc/passwd\"",
                "attachment; filename=\"/etc/passwd\"",
                "attachment; filename=\"..\\\\windows\\\\system32\\\\evil.dll\"",
            ] {
                let name = info("https://example.org/x", &[("content-disposition", hostile)]).suggested_filename();
                assert!(!name.contains('/'), "{hostile} -> {name}");
                assert!(!name.contains('\\'), "{hostile} -> {name}");
            }
        }

        /// A right-to-left override shows `invoice\u{202E}fdp.exe` as `invoiceexe.pdf`;
        /// the name offered is what the file is called.
        #[test]
        fn filename_drops_bidi_and_control_characters() {
            assert_eq!(
                info("https://example.org/invoice%E2%80%AEfdp.exe", &[]).suggested_filename(),
                "invoicefdp.exe"
            );
            assert_eq!(
                info(
                    "https://example.org/x",
                    &[(
                        "content-disposition",
                        "attachment; filename=\"a\u{2067}b\u{200B}c\u{FEFF}.txt\""
                    )]
                )
                .suggested_filename(),
                "abc.txt"
            );
            assert_eq!(
                info("https://example.org/a%0Ab%1B%7Fc.txt", &[]).suggested_filename(),
                "abc.txt"
            );
        }

        /// U+2028 and U+2029 are separators, neither control nor format characters,
        /// and break the name across lines in a dialog.
        #[test]
        fn filename_drops_line_and_paragraph_separators() {
            for (encoded, raw) in [("%E2%80%A8", '\u{2028}'), ("%E2%80%A9", '\u{2029}')] {
                let from_url = info(&format!("https://example.org/a{encoded}b.txt"), &[]).suggested_filename();
                assert_eq!(from_url, "ab.txt", "{raw:?} from the URL");
                let header = format!("attachment; filename=\"a{raw}b.txt\"");
                let from_header =
                    info("https://example.org/x", &[("content-disposition", &header)]).suggested_filename();
                assert_eq!(from_header, "ab.txt", "{raw:?} from Content-Disposition");
            }
        }

        #[test]
        fn filename_is_never_a_dot_directory() {
            for hostile in ["..", ".", " .. ", ".\u{202E}."] {
                let header = format!("attachment; filename=\"{hostile}\"");
                let name = info("https://example.org/x", &[("content-disposition", &header)]).suggested_filename();
                assert_eq!(name, "download", "{hostile:?}");
            }
            assert_eq!(
                info("https://example.org/a/%2E%2E", &[]).suggested_filename(),
                "download"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bodystream_from_bytes_reads_all() {
        let data = Bytes::from_static(b"hello world");
        let mut s = BodyStream::from_bytes(data.clone());
        assert_eq!(s.len, Some(11));
        assert!(s.is_seekable);
        assert!(s.clonable);

        let mut out = Vec::new();
        s.read_to_end(&mut out).await.unwrap();
        assert_eq!(&out[..], &data[..]);

        let n = s.read(&mut [0u8; 8]).await.unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn fetchresult_debug_and_clone() {
        let meta = dummy_meta();
        let body = Bytes::from_static(b"DATA");
        let r1 = FetchResult::Buffered {
            meta: meta.clone(),
            body: body.clone(),
        };

        let dbg = format!("{r1:?}");
        assert!(dbg.contains("FetchResult::Buffered"));
        assert!(dbg.contains("body_len: 4"));
        assert!(dbg.contains("status: 200"));

        let r2 = r1.clone();
        match r2 {
            FetchResult::Buffered { meta: m, body: b } => {
                assert_eq!(m.status, 200);
                assert_eq!(&b[..], b"DATA");
            }
            _ => panic!("expected buffered"),
        }
    }

    /// Only media is upgraded whatever its host. An image's upgrade is sonar's `Block` rule, by
    /// destination; the rest is blockable (Mixed Content, "upgrade a mixed content request").
    #[test]
    fn only_media_is_upgraded_as_mixed_content() {
        use gosub_sonar::MixedContentPolicy::{Block, Upgrade};
        for (kind, policy) in [
            (ResourceKind::Image { imageset: false }, Block),
            (ResourceKind::Image { imageset: true }, Block),
            (ResourceKind::Media, Upgrade),
            (ResourceKind::Stylesheet, Block),
            (ResourceKind::Font, Block),
            (ResourceKind::Script { blocking: true }, Block),
            (ResourceKind::Other, Block),
        ] {
            assert_eq!(kind.mixed_content(), policy, "{kind:?}");
        }
    }

    /// What the media store asks for keeps its initiator, which is what decides the destination,
    /// and with it the upgrade.
    #[test]
    fn an_imageset_request_from_the_media_store_is_blockable() {
        use gosub_render_pipeline::common::media::MediaInitiator;
        let imageset = ResourceKind::image(MediaInitiator::ImageSet);
        assert_eq!(imageset.mixed_content(), gosub_sonar::MixedContentPolicy::Block);
        assert_eq!(imageset.destination(), None);
        assert_eq!(
            ResourceKind::image(MediaInitiator::Plain).destination(),
            Some(gosub_sonar::RequestDestination::Image)
        );
    }

    /// A subresource carries its document's origin (without which no mixed-content check runs),
    /// the document as referrer under its referrer policy, and its kind's mixed-content policy
    /// and destination.
    #[test]
    fn a_subresource_carries_its_document() {
        let doc = Url::parse("https://site.test/page").unwrap();
        let req = FetchRequest::builder(http::Method::GET, Url::parse("http://cdn.test/a.png").unwrap())
            .subresource_of(
                &doc,
                gosub_sonar::ReferrerPolicy::NoReferrer,
                ResourceKind::Image { imageset: false },
            )
            .build();
        assert_eq!(req.origin, Some(doc.origin()));
        assert_eq!(req.referrer, Some(doc));
        assert_eq!(req.referrer_policy, gosub_sonar::ReferrerPolicy::NoReferrer);
        assert_eq!(req.mixed_content, Some(gosub_sonar::MixedContentPolicy::Block));
        assert_eq!(req.destination, gosub_sonar::RequestDestination::Image);
    }

    /// The verdict the fetcher reaches for a subresource request at a hop to `hop`: it checks
    /// every hop with the request's own policy, origin and destination.
    fn mixed_content_verdict(
        document: &str,
        kind: ResourceKind,
        hop: &str,
    ) -> gosub_sonar::net::mixed_content::MixedContentAction {
        let req = FetchRequest::builder(http::Method::GET, Url::parse("https://first.test/a").unwrap())
            .subresource_of(
                &Url::parse(document).unwrap(),
                gosub_sonar::ReferrerPolicy::default(),
                kind,
            )
            .build();
        gosub_sonar::net::mixed_content::evaluate_for(
            req.mixed_content.expect("a subresource names its policy"),
            req.origin.as_ref(),
            &Url::parse(hop).unwrap(),
            req.destination,
        )
    }

    /// Mixed Content 4.1: a secure page's `<img>` over `http` is upgraded on a domain host and,
    /// on an IP host, left alone and so blocked (4.4); at a redirect hop as at the first.
    #[test]
    fn an_image_on_an_ip_host_is_blocked_not_upgraded() {
        use gosub_sonar::net::mixed_content::MixedContentAction::{Allow, Block, Upgrade};
        let plain = ResourceKind::Image { imageset: false };
        let imageset = ResourceKind::Image { imageset: true };
        let up = |u: &str| Upgrade(Url::parse(u).unwrap());
        for (document, kind, hop, verdict) in [
            (
                "https://site.test/",
                plain,
                "http://cdn.test/a.png",
                up("https://cdn.test/a.png"),
            ),
            (
                "https://site.test/",
                plain,
                "http://cdn.test:8080/a.png",
                up("https://cdn.test:8080/a.png"),
            ),
            ("https://site.test/", plain, "http://10.1.2.3/a.png", Block),
            ("https://site.test/", plain, "http://93.184.216.34:8080/a.png", Block),
            ("https://site.test/", plain, "http://[2001:db8::1]/a.png", Block),
            ("https://site.test/", plain, "https://10.1.2.3/a.png", Allow),
            ("https://site.test/", plain, "http://127.0.0.1/a.png", Allow),
            ("https://site.test/", plain, "http://localhost/a.png", Allow),
            ("http://site.test/", plain, "http://10.1.2.3/a.png", Allow),
            ("file:///home/me/page.html", plain, "http://10.1.2.3/a.png", Allow),
            ("https://site.test/", imageset, "http://cdn.test/a.png", Block),
            ("https://site.test/", imageset, "http://10.1.2.3/a.png", Block),
            (
                "https://site.test/",
                ResourceKind::Stylesheet,
                "http://cdn.test/a.css",
                Block,
            ),
            (
                "https://site.test/",
                ResourceKind::Stylesheet,
                "http://10.1.2.3/a.css",
                Block,
            ),
            (
                "https://site.test/",
                ResourceKind::Script { blocking: false },
                "http://10.1.2.3/a.js",
                Block,
            ),
            (
                "https://site.test/",
                ResourceKind::Font,
                "http://cdn.test/a.woff2",
                Block,
            ),
        ] {
            assert_eq!(
                mixed_content_verdict(document, kind, hop),
                verdict,
                "{kind:?} at {hop} from {document}"
            );
        }
    }

    /// Every `Accept` header with a wildcard that matches AVIF refuses it: nothing decodes it, so
    /// a server that negotiates would send an image the engine then fails to show.
    #[test]
    fn accept_refuses_a_format_the_engine_cannot_decode() {
        for kind in [ResourceKind::Document, ResourceKind::Image { imageset: false }] {
            let header = kind.accept_header();
            let avif: Vec<&str> = header.split(',').filter(|r| r.starts_with("image/avif")).collect();
            assert_eq!(avif, ["image/avif;q=0"], "{kind:?}");
        }
    }
}
