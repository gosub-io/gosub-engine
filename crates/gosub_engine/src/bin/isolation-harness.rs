//! Drives the network process end to end, from a binary that dispatches child
//! roles the way a real embedder does.

use gosub_interface::font_system::{Confinement, FontSystem};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

/// [`BODY`] with a long tail, for scrolling a remotely rendered page.
const TALL_BODY: &str = "<html><head><title>through the net process</title></head>\
<body style=\"margin:0\"><a href=\"https://example.test/target\" \
style=\"display:block;width:400px;height:200px\">a link to hover</a>\
<div style=\"height:12000px;background:#ddd\">tall</div></body></html>";

const BODY: &str = "<html><head><title>through the net process</title></head>\
<body style=\"margin:0\"><a href=\"https://example.test/target\" \
style=\"display:block;width:400px;height:200px\">a link to hover</a></body></html>";

/// The harness's render configuration: null backend and compositor (nothing
/// composites here), the scenario-selected font system - and, behind the
/// `cairo-tiles` feature, the Cairo CPU rasterizer for forked renderers.
struct TileConfig<F, B = gosub_render_pipeline::render::backends::null::NullBackend>(std::marker::PhantomData<(F, B)>);

impl<F, B> Clone for TileConfig<F, B> {
    fn clone(&self) -> Self {
        Self(std::marker::PhantomData)
    }
}
impl<F, B> std::fmt::Debug for TileConfig<F, B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TileConfig")
    }
}
impl<F, B> PartialEq for TileConfig<F, B> {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl<F: FontSystem + Default, B: HarnessBackend> gosub_interface::config::ModuleConfiguration for TileConfig<F, B> {
    type CssSystem = gosub_css3::system::Css3System;
    type Document = gosub_html5::document::document_impl::DocumentImpl<Self>;
    type HtmlParser = gosub_html5::parser::Html5Parser<'static, Self>;
}

/// A backend a harness configuration can carry.
trait HarnessBackend: gosub_render_pipeline::render::backend::RenderBackend + Send + Sync + 'static {}
impl<T> HarnessBackend for T where T: gosub_render_pipeline::render::backend::RenderBackend + Send + Sync + 'static {}

impl<F: FontSystem + Default, B: HarnessBackend> gosub_engine::html::RenderConfiguration for TileConfig<F, B> {
    type RenderBackend = B;
    type CompositorSink = gosub_render_pipeline::render::DefaultCompositor;
    type FontSystem = F;

    fn forked_tile_rasterizer(
        font_system: std::sync::Arc<parking_lot::Mutex<dyn FontSystem>>,
    ) -> Option<Box<dyn gosub_render_pipeline::rasterizer::Rasterable + Send + Sync>> {
        #[cfg(feature = "cairo-tiles")]
        {
            Some(Box::new(gosub_renderer_cairo::CairoRasterizer::with_font_system(
                font_system,
            )))
        }
        #[cfg(not(feature = "cairo-tiles"))]
        {
            let _ = font_system;
            None
        }
    }
}

/// The null backend, saying it presents a GPU texture as Vello does: a tab
/// on such a backend renders in-process whether or not there is a renderer
/// process.
struct GpuTextureNull(gosub_render_pipeline::render::backends::null::NullBackend);

impl gosub_render_pipeline::render::backend::RenderBackend for GpuTextureNull {
    fn name(&self) -> &'static str {
        "GpuTextureNull"
    }
    fn create_surface(
        &self,
        size: gosub_render_pipeline::render::backend::SurfaceSize,
        present: gosub_render_pipeline::render::backend::PresentMode,
    ) -> anyhow::Result<Box<dyn gosub_render_pipeline::render::backend::ErasedSurface + Send>> {
        self.0.create_surface(size, present)
    }
    fn render(
        &self,
        context: &mut dyn gosub_render_pipeline::render::render_context::RenderContext,
        surface: &mut dyn gosub_render_pipeline::render::backend::ErasedSurface,
    ) -> anyhow::Result<()> {
        self.0.render(context, surface)
    }
    fn snapshot(
        &self,
        surface: &mut dyn gosub_render_pipeline::render::backend::ErasedSurface,
        max_dim: u32,
    ) -> anyhow::Result<gosub_render_pipeline::render::backend::RgbaImage> {
        self.0.snapshot(surface, max_dim)
    }
    fn external_handle(
        &self,
        surface: &mut dyn gosub_render_pipeline::render::backend::ErasedSurface,
    ) -> anyhow::Result<gosub_render_pipeline::render::backend::ExternalHandle> {
        self.0.external_handle(surface)
    }
    fn renders_to_gpu_texture(&self) -> bool {
        true
    }
}

/// Run a font scenario against the font system named by argv[2].
macro_rules! with_font_backend {
    ($scenario:ident) => {{
        let backend = std::env::args().nth(2).unwrap_or_else(|| "parley".into());
        // Spawned children (the fork server) inherit this, which is how a
        // re-exec - where type parameters cannot travel - ends up dispatching
        // with the same font system the scenario is testing. A production
        // embedder has no such indirection: it names its one font system in
        // `dispatch_with` directly.
        std::env::set_var("GOSUB_HARNESS_FONT_BACKEND", &backend);
        match backend.as_str() {
            "parley" => $scenario::<gosub_fontmanager::ParleyFontSystem>(),
            "cosmic" => $scenario::<gosub_fontmanager::CosmicFontSystem>(),
            #[cfg(feature = "pango-fonts")]
            "pango" => $scenario::<gosub_fontmanager::PangoFontSystem>(),
            #[cfg(feature = "skia-fonts")]
            "skia" => $scenario::<gosub_fontmanager::SkiaFontSystem>(),
            other => {
                eprintln!(
                    "font backend {other:?} is not compiled into this harness; \
                     'parley' and 'cosmic' are always available, 'pango' and 'skia' \
                     need the engine features 'pango-fonts' / 'skia-fonts'"
                );
                2
            }
        }
    }};
}

fn main() {
    // First statement, exactly as the docs require of an embedder: in a child
    // this runs the role and exits, so nothing below executes there. Skipping it
    // is the mistake the `guard` scenario reproduces.
    if std::env::var_os("GOSUB_HARNESS_SKIP_DISPATCH").is_none() {
        match std::env::var("GOSUB_HARNESS_FONT_BACKEND").as_deref() {
            Ok("cosmic") => {
                gosub_engine::child_process::dispatch_with::<TileConfig<gosub_fontmanager::CosmicFontSystem>>()
            }
            #[cfg(feature = "pango-fonts")]
            Ok("pango") => {
                gosub_engine::child_process::dispatch_with::<TileConfig<gosub_fontmanager::PangoFontSystem>>()
            }
            #[cfg(feature = "skia-fonts")]
            Ok("skia") => gosub_engine::child_process::dispatch_with::<TileConfig<gosub_fontmanager::SkiaFontSystem>>(),
            _ => gosub_engine::child_process::dispatch_with::<TileConfig<gosub_fontmanager::ParleyFontSystem>>(),
        }
    }

    let scenario = std::env::args().nth(1).unwrap_or_default();
    // The servers of the scenarios are on this machine, not behind its proxy. Those of these two
    // are on the internet.
    if !matches!(scenario.as_str(), "engine-soak" | "engine-stress") {
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
        ] {
            std::env::remove_var(name);
        }
    }

    // The engine scenarios run as an embedder would: the broker confined,
    // here before any thread. Writes go to the temp dir, which is where every
    // scenario puts what it writes.
    if scenario.starts_with("engine-") {
        gosub_engine::child_process::lock_down_broker(&[]);
    }
    let code = match scenario.as_str() {
        "direct" => direct(),
        "net-events" => net_events(),
        "engine-net-events" => engine_net_events(),
        "engine-net-settings" => engine_net_settings(),
        "engine-gopher" => engine_gopher(),
        "engine-gopher-override" => engine_gopher_override(),
        "engine-proxy" => engine_proxy(),
        "engine-dns-live" => engine_dns_live(),
        "engine-dns-cache" => engine_dns_cache(),
        "engine-dns-ask" => engine_dns_ask(),
        "engine-gemini" => engine_gemini(),
        "engine-security" => engine_security(),
        "oversized" => oversized(),
        "resolve" => resolve(),
        "resolve-existing" => resolve_existing(),
        #[cfg(target_os = "linux")]
        "quiet-start" => quiet_start(),
        "nameservers" => nameservers(),
        "dns-live" => dns_live(),
        "doh" => doh(),
        "dns-proxy" => dns_proxy(),
        "engine-dns-proxy" => engine_dns_proxy(),
        "untrusted" => untrusted(),
        "decode" => decode(),
        "decode-garbage" => decode_garbage(),
        "decode-many" => decode_many(),
        "fonts-under-lockdown" => with_font_backend!(fonts_under_lockdown),
        "webfont-under-lockdown" => with_font_backend!(webfont_under_lockdown),
        "fonts-under-font-readable-lockdown" => with_font_backend!(fonts_under_font_readable_lockdown),
        "webfont-under-font-readable-lockdown" => with_font_backend!(webfont_under_font_readable_lockdown),
        "fork-server" => with_font_backend!(fork_server_roundtrip),
        "render-under-lockdown" => with_font_backend!(render_under_lockdown),
        "engine-renderer-process" => with_font_backend!(engine_renderer_process),
        "exec-renderer" => with_font_backend!(exec_renderer_roundtrip),
        "render-file" => with_font_backend!(render_file),
        "render-file-locked" => with_font_backend!(render_file_locked),
        "renderer-lifecycle" => with_font_backend!(renderer_lifecycle),
        "renderer-document-media" => with_font_backend!(renderer_document_media),
        "renderer-scroll-window" => with_font_backend!(renderer_scroll_window),
        "renderer-hover" => with_font_backend!(renderer_hover),
        "renderer-input" => with_font_backend!(renderer_input),
        "engine-remote-input" => with_font_backend!(engine_remote_input),
        "engine-remote-scripts" => with_font_backend!(engine_remote_scripts),
        "engine-remote-controls" => with_font_backend!(engine_remote_controls),
        "engine-remote-media" => with_font_backend!(engine_remote_media),
        "engine-remote-scroll-clamp" => with_font_backend!(engine_remote_scroll_clamp),
        "engine-remote-scroll-clamp-lost" => with_font_backend!(engine_remote_scroll_clamp_lost),
        "renderer-input-tall" => with_font_backend!(renderer_input_tall),
        "renderer-resize" => with_font_backend!(renderer_resize),
        "renderer-input-retained" => with_font_backend!(renderer_input_retained),
        "renderer-input-hostile" => with_font_backend!(renderer_input_hostile),
        "engine-remote-latency" => with_font_backend!(engine_remote_latency),
        "renderer-crash" => with_font_backend!(renderer_crash),
        "engine-renderer-crash" => with_font_backend!(engine_renderer_crash),
        "engine-renderer-slow-image" => with_font_backend!(engine_renderer_slow_image),
        "engine-renderer-large-image" => with_font_backend!(engine_renderer_large_image),
        "engine-renderer-cache-disabled" => with_font_backend!(engine_renderer_cache_disabled),
        "engine-renderer-reload-media" => with_font_backend!(engine_renderer_reload_media),
        "engine-remote-title" => with_font_backend!(engine_remote_title),
        "engine-remote-stand-in-title" => with_font_backend!(engine_remote_stand_in_title),
        "engine-internal-pages" => with_font_backend!(engine_internal_pages),
        "engine-gpu-backend-parses" => with_font_backend!(engine_gpu_backend_parses),
        "renderer-soak" => with_font_backend!(renderer_soak),
        "engine-soak" => with_font_backend!(engine_soak),
        "escape-audit" => with_font_backend!(escape_audit),
        "engine-stress" => with_font_backend!(engine_stress),
        "storage" => storage(),
        "engine-storage-service" => engine_storage_service(),
        "vault" => vault(),
        "engine-cookie-vault" => engine_cookie_vault(),
        "stream" => stream(),
        "engine" => engine(),
        "engine-cache-mode" => engine_cache_mode(),
        "engine-cache-disabled" => engine_cache_disabled(),
        "guard" => guard(),
        other => {
            eprintln!("unknown scenario {other:?}; see the match above for the scenario names");
            2
        }
    };
    std::process::exit(code);
}

/// An embedder that never dispatched: re-exec landed here, in `main`, rather
/// than in a component role. Spawning from this state would repeat the mistake
/// for every generation, so it must be refused.
fn guard() -> i32 {
    use gosub_engine::net::process::client::NetProcess;

    if !gosub_engine::child_process::is_child_process() {
        eprintln!("the guard scenario must be run with the child-role flag");
        return 2;
    }

    match NetProcess::spawn(None, gosub_engine::net::FetcherSettings::default()) {
        Ok(_) => {
            eprintln!("spawning should have been refused: an undispatched child must not spawn more");
            1
        }
        Err(e) => {
            // The message has to name the omission, or whoever hits this cannot
            // act on it.
            if e.to_string().contains("dispatch()") {
                0
            } else {
                eprintln!("refused, but not for the documented reason: {e}");
                1
            }
        }
    }
}

/// A one-shot HTTP server on an ephemeral port, serving [`BODY`].
fn serve_once() -> std::io::Result<(u16, std::thread::JoinHandle<()>)> {
    serve_once_with(BODY)
}

/// A one-shot HTTP server on an ephemeral port, serving `body`.
fn serve_once_with(body: &'static str) -> std::io::Result<(u16, std::thread::JoinHandle<()>)> {
    serve_once_bytes(body.as_bytes().to_vec(), "text/html")
}

/// A one-shot HTTP server on an ephemeral port, serving `body` in small
/// writes with pauses, the way a body arrives over a real network.
fn serve_once_bytes(body: Vec<u8>, content_type: &'static str) -> std::io::Result<(u16, std::thread::JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();

    let handle = std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        for chunk in body.chunks(32 * 1024) {
            if stream.write_all(chunk).is_err() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    });

    Ok((port, handle))
}

/// Real hostname resolution inside the sandboxed network process. `127.0.0.1`
/// never reaches NSS, which is how two syscall denials (`mmap(PROT_EXEC)` from
/// `dlopen`ing NSS modules, `sendmmsg` from the resolver) survived every test
/// until an example hit a live URL. A reserved `.invalid` name exercises the
/// whole resolver path without needing the network: the fetch must fail, and
/// the process must *survive* it and still serve. The strict fetcher (a
/// subresource of a public page) must then refuse the loopback test server,
/// and the permissive one must still reach it.
fn resolve() -> i32 {
    use gosub_engine::net::process::client::NetProcess;
    use gosub_engine::net::process::protocol::FetchOutcome;
    use gosub_engine::net::ssrf::AddressSpace;

    let Ok((port, server)) = serve_once() else {
        eprintln!("could not start the test server");
        return 1;
    };
    let net = match NetProcess::spawn(None, gosub_engine::net::FetcherSettings::default()) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("could not spawn the network process: {e}");
            return 1;
        }
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        eprintln!("could not start a runtime");
        return 1;
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let fetch = |url: String, reach: AddressSpace| {
        let out = gosub_engine::net::process::client::Outbound {
            reach,
            ..gosub_engine::net::process::client::Outbound::get(url)
        };
        runtime.block_on(net.fetch(out, &cancel, None)).outcome
    };

    // 1. A name that cannot exist (RFC 2606), through the permissive fetcher.
    match fetch("http://gosub-hostname-probe.invalid/".into(), AddressSpace::Loopback) {
        FetchOutcome::Ok { status, .. } | FetchOutcome::Streaming { status, .. } => {
            eprintln!("a .invalid name must not resolve, got status {status}");
            net.shutdown();
            return 1;
        }
        FetchOutcome::Error(e)
        | FetchOutcome::Failed { message: e, .. }
        | FetchOutcome::CertificateChanged { message: e, .. }
        | FetchOutcome::IdentityAsked { message: e, .. } => {
            println!("resolution failed as it should: {e}")
        }
        FetchOutcome::TooLarge { max } => {
            eprintln!("a .invalid name must not resolve, got a body over {max} bytes");
            net.shutdown();
            return 1;
        }
    }

    // 2. The strict fetchers classify the loopback literal at the hop: neither
    // a public document nor one from the local network reaches loopback.
    for reach in [AddressSpace::Public, AddressSpace::Local] {
        match fetch(format!("http://127.0.0.1:{port}/"), reach) {
            FetchOutcome::Ok { .. } | FetchOutcome::Streaming { .. } => {
                eprintln!("the {reach:?} fetcher reached loopback");
                net.shutdown();
                return 1;
            }
            FetchOutcome::Error(e) if e.contains("blocked") || e.contains("policy") => {
                println!("{reach:?} fetcher refused loopback: {e}");
            }
            FetchOutcome::Error(e)
            | FetchOutcome::Failed { message: e, .. }
            | FetchOutcome::CertificateChanged { message: e, .. }
            | FetchOutcome::IdentityAsked { message: e, .. } => {
                eprintln!("{reach:?} fetcher failed for the wrong reason: {e}");
                net.shutdown();
                return 1;
            }
            FetchOutcome::TooLarge { max } => {
                eprintln!("{reach:?} fetcher reached loopback, for a body over {max} bytes");
                net.shutdown();
                return 1;
            }
        }
    }

    // 3. The process is still alive and serving.
    let outcome = fetch(format!("http://127.0.0.1:{port}/"), AddressSpace::Loopback);
    net.shutdown();
    drop(server);
    match outcome {
        FetchOutcome::Ok { status: 200, body, .. } if body == BODY.as_bytes() => {
            println!("network process survived resolution and still serves");
            0
        }
        other => {
            eprintln!("the network process did not survive: {other:?}");
            1
        }
    }
}

/// `resolve-existing <name>`: the first lookup of a network process, in `system` mode, is for a
/// name that exists. A server on this machine is reached by it, so it has to be this machine's.
/// Nothing here is skipped: a name that does not resolve outside
/// the sandbox either is a failure, with its own message.
fn resolve_existing() -> i32 {
    use gosub_engine::net::process::client::{NetProcess, Outbound};
    use gosub_engine::net::process::protocol::FetchOutcome;
    use gosub_engine::net::ssrf::AddressSpace;

    let Some(name) = std::env::args().nth(2) else {
        eprintln!("resolve-existing wants a name");
        return 2;
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        eprintln!("could not start a runtime");
        return 1;
    };
    // Outside the sandbox first: a failure after this is the sandbox's.
    let found = match runtime.block_on(gosub_dns::lookup(&gosub_dns::System, &name, gosub_dns::Purpose::Page)) {
        Ok(answer) if answer.source == gosub_dns::Source::System => answer.addrs,
        other => {
            eprintln!("the system's resolver does not answer {name} outside the sandbox: {other:?}");
            return 1;
        }
    };
    println!("outside the sandbox {name} is {found:?}");
    let Some(listener) = found.iter().find_map(|addr| TcpListener::bind(addr).ok()) else {
        eprintln!("no address of {name} can be listened on: {found:?}");
        return 1;
    };
    let Ok(addr) = listener.local_addr() else {
        eprintln!("the test server has no address");
        return 1;
    };
    let port = addr.port();
    serve_tagged(listener, BODY);

    let net = match NetProcess::spawn(None, gosub_engine::net::FetcherSettings::default()) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("could not spawn the network process: {e}");
            return 1;
        }
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let out = Outbound {
        reach: AddressSpace::Loopback,
        ..Outbound::get(format!("http://{name}:{port}/"))
    };
    let outcome = runtime.block_on(net.fetch(out, &cancel, None)).outcome;
    net.shutdown();
    match outcome {
        FetchOutcome::Ok { status: 200, .. } => {
            println!("{name} resolved in the sandbox");
            0
        }
        other => {
            eprintln!("{name} did not load through the network process: {other:?}");
            1
        }
    }
}

/// The network process starts and serves without asking a nameserver anything: a UDP socket
/// would end it.
#[cfg(target_os = "linux")]
fn quiet_start() -> i32 {
    use gosub_engine::net::process::client::{NetProcess, Outbound};
    use gosub_engine::net::process::protocol::FetchOutcome;
    use gosub_engine::net::ssrf::AddressSpace;

    gosub_sandbox::selftest::kill_on_udp_socket();
    let Ok((port, _server)) = serve_once() else {
        eprintln!("could not start the test server");
        return 1;
    };
    let net = match NetProcess::spawn(None, gosub_engine::net::FetcherSettings::default()) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("could not spawn the network process: {e}");
            return 1;
        }
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        eprintln!("could not start a runtime");
        return 1;
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let out = Outbound {
        reach: AddressSpace::Loopback,
        ..Outbound::get(format!("http://127.0.0.1:{port}/"))
    };
    let outcome = runtime.block_on(net.fetch(out, &cancel, None)).outcome;
    net.shutdown();
    match outcome {
        FetchOutcome::Ok { status: 200, .. } => 0,
        other => {
            eprintln!("the network process did not serve: {other:?}");
            1
        }
    }
}

/// A DNS server on loopback, UDP and TCP on one port, answering `dns.test` with 127.0.0.1
/// and every other name with NXDOMAIN. With `truncate_udp` an answer over UDP is truncated and
/// empty, so the client has to ask again over TCP. Records the names asked, with "udp" or "tcp".
fn dns_server(truncate_udp: bool) -> std::io::Result<(u16, Arc<parking_lot::Mutex<Vec<String>>>)> {
    // UDP and TCP on the same free port: try again when the TCP one is taken.
    let (udp, tcp) = loop {
        let udp = std::net::UdpSocket::bind("127.0.0.1:0")?;
        if let Ok(tcp) = TcpListener::bind(udp.local_addr()?) {
            break (udp, tcp);
        }
    };
    let port = udp.local_addr()?.port();
    let asked: Arc<parking_lot::Mutex<Vec<String>>> = Arc::default();

    let seen = Arc::clone(&asked);
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok((len, from)) = udp.recv_from(&mut buf) {
            if let Some(reply) = dns_reply(&buf[..len], truncate_udp, "udp", &seen) {
                let _ = udp.send_to(&reply, from);
            }
        }
    });
    let seen = Arc::clone(&asked);
    std::thread::spawn(move || {
        for stream in tcp.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let seen = Arc::clone(&seen);
            std::thread::spawn(move || loop {
                let mut len = [0u8; 2];
                if stream.read_exact(&mut len).is_err() {
                    return;
                }
                let mut query = vec![0u8; usize::from(u16::from_be_bytes(len))];
                if stream.read_exact(&mut query).is_err() {
                    return;
                }
                let Some(reply) = dns_reply(&query, false, "tcp", &seen) else {
                    return;
                };
                let Ok(len) = u16::try_from(reply.len()) else {
                    return;
                };
                if stream.write_all(&len.to_be_bytes()).is_err() || stream.write_all(&reply).is_err() {
                    return;
                }
            });
        }
    });
    Ok((port, asked))
}

/// The answer to one DNS query, built by hand: the header, the question copied, and an A
/// record for `dns.test`.
fn dns_reply(
    query: &[u8],
    truncate: bool,
    transport: &str,
    asked: &parking_lot::Mutex<Vec<String>>,
) -> Option<Vec<u8>> {
    // The question: labels up to the root, then type and class.
    let mut at = 12;
    let mut labels = Vec::new();
    loop {
        let len = usize::from(*query.get(at)?);
        at += 1;
        if len == 0 {
            break;
        }
        labels.push(String::from_utf8_lossy(query.get(at..at + len)?).into_owned());
        at += len;
    }
    let kind = u16::from_be_bytes([*query.get(at)?, *query.get(at + 1)?]);
    let question = query.get(12..at + 4)?;
    let name = labels.join(".");
    asked.lock().push(format!("{name} {transport}"));

    let known = name == "dns.test";
    let answer = known && kind == 1 && !truncate;
    let mut reply = Vec::new();
    reply.extend_from_slice(query.get(0..2)?); // id
    let mut flags: u16 = 0x8180; // a response, recursion desired and available
    if truncate {
        flags |= 0x0200;
    }
    if !known {
        flags |= 3; // NXDOMAIN
    }
    reply.extend_from_slice(&flags.to_be_bytes());
    reply.extend_from_slice(&[0, 1, 0, u8::from(answer), 0, 0, 0, 0]);
    reply.extend_from_slice(question);
    if answer {
        // The name as a pointer to the question, A, IN, a TTL of 60, four bytes of address.
        reply.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 127, 0, 0, 1]);
    }
    Some(reply)
}

/// `nameservers` mode inside the sandboxed network process: the child asks a nameserver
/// itself, over UDP (`udp`) or over TCP after a truncated answer (`tcp`), and answers from the
/// hosts file the broker read (`hosts`). The hosts file is one the child cannot open: it only
/// has the contents in its settings.
fn nameservers() -> i32 {
    use gosub_engine::net::process::client::NetProcess;
    use gosub_engine::net::process::protocol::FetchOutcome;
    use gosub_engine::net::ssrf::AddressSpace;

    let variant = std::env::args().nth(2).unwrap_or_default();
    let (host, truncate, hosts_file) = match variant.as_str() {
        "udp" => ("dns.test", false, false),
        "tcp" => ("dns.test", true, false),
        "hosts" => ("hosts.test", false, true),
        other => {
            eprintln!("unknown variant {other:?}; one of udp, tcp, hosts");
            return 2;
        }
    };
    let Ok((dns_port, asked)) = dns_server(truncate) else {
        eprintln!("could not start the DNS server");
        return 1;
    };
    let Ok((port, server)) = serve_once() else {
        eprintln!("could not start the test server");
        return 1;
    };
    let nameserver = format!("127.0.0.1:{dns_port}");
    let dns = gosub_dns::DnsConfig::from_settings_and_files(
        |key| {
            match key {
                "dns.mode" => "nameservers",
                "dns.remote.nameservers" => nameserver.as_str(),
                "dns.remote.timeout" => "2",
                "dns.remote.retries" => "1",
                "dns.remote.use_hosts_file" if hosts_file => "true",
                "dns.remote.use_hosts_file" | "dns.local.enabled" => "false",
                _ => "",
            }
            .to_string()
        },
        // No real file is read: only what the broker gives the child. With nameservers given
        // the hosts file is the only file asked for, at whatever path the platform has.
        |_| Ok(b"127.0.0.1 hosts.test\n".to_vec()),
    );
    if !dns.errors().is_empty() {
        eprintln!("the DNS settings have errors: {:?}", dns.errors());
        return 1;
    }
    let settings = gosub_engine::net::FetcherSettings {
        dns,
        ..gosub_engine::net::FetcherSettings::default()
    };
    let net = match NetProcess::spawn(None, settings) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("could not spawn the network process: {e}");
            return 1;
        }
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        eprintln!("could not start a runtime");
        return 1;
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let out = gosub_engine::net::process::client::Outbound {
        reach: AddressSpace::Loopback,
        ..gosub_engine::net::process::client::Outbound::get(format!("http://{host}:{port}/"))
    };
    let outcome = runtime.block_on(net.fetch(out, &cancel, None)).outcome;
    net.shutdown();
    drop(server);
    let asked = asked.lock().clone();
    println!("the DNS server was asked: {asked:?}");
    match outcome {
        FetchOutcome::Ok { status: 200, body, .. } if body == BODY.as_bytes() => {}
        other => {
            eprintln!("{host} did not load through the network process: {other:?}");
            return 1;
        }
    }
    let ok = match variant.as_str() {
        "udp" => asked.iter().any(|a| a == "dns.test udp") && !asked.iter().any(|a| a.ends_with(" tcp")),
        "tcp" => asked.iter().any(|a| a == "dns.test tcp"),
        _ => asked.is_empty(),
    };
    if !ok {
        eprintln!("the DNS server was not asked as expected for {variant}");
        return 1;
    }
    println!("{host} resolved in the network process ({variant})");
    0
}

/// Listeners on one port, at 127.0.0.1 and at ::1, both bound before either is handed out.
/// `None` on a machine without an IPv6 loopback: the scenario is skipped there.
fn loopback_pair() -> Result<Option<(TcpListener, TcpListener)>, String> {
    let mut last = String::new();
    for _ in 0..8 {
        let v4 = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("cannot listen on 127.0.0.1: {e}"))?;
        let port = v4.local_addr().map_err(|e| e.to_string())?.port();
        match TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, port)) {
            Ok(v6) => return Ok(Some((v4, v6))),
            // Another process holds the port on ::1: try another.
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => last = e.to_string(),
            Err(e) if no_ipv6_loopback(&e) => {
                println!("skipped: no IPv6 loopback ({e})");
                return Ok(None);
            }
            Err(e) => return Err(format!("cannot listen on ::1: {e}")),
        }
    }
    Err(format!("no port free on both 127.0.0.1 and ::1: {last}"))
}

/// Whether `e`, from listening on ::1, says the machine has no IPv6 loopback, rather than
/// that this one listen failed (out of descriptors, say).
fn no_ipv6_loopback(e: &std::io::Error) -> bool {
    #[cfg(unix)]
    let unsupported = e.raw_os_error() == Some(libc::EAFNOSUPPORT);
    // WSAEAFNOSUPPORT
    #[cfg(windows)]
    let unsupported = e.raw_os_error() == Some(10047);
    #[cfg(not(any(unix, windows)))]
    let unsupported = false;
    unsupported || e.kind() == std::io::ErrorKind::AddrNotAvailable
}

/// An HTTP server on `listener` that answers every request with `body` and keeps the
/// connection open for the next, as a server the fetcher pools a connection to. Counts the
/// requests for `/`: a navigation's favicon can come in after the navigation finished.
fn serve_tagged(listener: TcpListener, body: &'static str) -> Arc<std::sync::atomic::AtomicUsize> {
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let counter = Arc::clone(&counter);
            std::thread::spawn(move || loop {
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                if head.starts_with(b"GET / ") {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                if stream.write_all(reply.as_bytes()).is_err() {
                    return;
                }
            });
        }
    });
    requests
}

/// A gopher server on `listener` that answers every selector with one line. Counts them.
#[cfg(feature = "gopher")]
fn serve_gopher(listener: TcpListener) -> Arc<std::sync::atomic::AtomicUsize> {
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let served = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = stream.write_all(b"iHello\t\t\t\r\n.\r\n");
        }
    });
    requests
}

/// The address the DNS servers behind a proxy are given at. Nothing answers there (RFC 5737).
const AWAY: std::net::Ipv4Addr = std::net::Ipv4Addr::new(192, 0, 2, 53);

/// A SOCKS5 and http proxy on loopback. A SOCKS connection or `CONNECT` is relayed to the port
/// asked for on 127.0.0.1, or to `dns_port` when it is for [`AWAY`]; any other http request is
/// answered with `body`. Records the hosts asked for.
fn serve_proxy(body: &'static str, dns_port: u16) -> std::io::Result<(u16, Arc<parking_lot::Mutex<Vec<String>>>)> {
    fn relay(mut client: std::net::TcpStream, port: u16, connected: &[u8]) -> std::io::Result<()> {
        let mut server = std::net::TcpStream::connect(("127.0.0.1", port))?;
        client.write_all(connected)?;
        let (mut from, mut to) = (client.try_clone()?, server.try_clone()?);
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut from, &mut to);
            let _ = to.shutdown(std::net::Shutdown::Write);
        });
        std::io::copy(&mut server, &mut client)?;
        client.shutdown(std::net::Shutdown::Write)
    }

    fn serve(
        mut client: std::net::TcpStream,
        body: &str,
        dns_port: u16,
        asked: &parking_lot::Mutex<Vec<String>>,
    ) -> std::io::Result<()> {
        let mut first = [0u8; 1];
        client.read_exact(&mut first)?;
        if first[0] != 5 {
            // `GET http://<host>/ HTTP/1.1`
            let mut head = first.to_vec();
            let mut buf = [0u8; 4096];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match client.read(&mut buf)? {
                    0 => return Ok(()),
                    n => head.extend_from_slice(&buf[..n]),
                }
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            let target = head.split(' ').nth(1).unwrap_or_default();
            if let Some((host, port)) = target.rsplit_once(':').filter(|_| head.starts_with("CONNECT ")) {
                let away = host.parse() == Ok(AWAY);
                asked.lock().push(match host.parse::<std::net::Ipv4Addr>() {
                    Ok(ip) => format!("the address {:?}", ip.octets()),
                    Err(_) => host.to_string(),
                });
                let port = if away { dns_port } else { port.parse().unwrap_or(0) };
                return relay(client, port, b"HTTP/1.1 200 OK\r\n\r\n");
            }
            let host = target.trim_start_matches("http://").split([':', '/']).next();
            asked.lock().push(host.unwrap_or_default().to_string());
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            return client.write_all(reply.as_bytes());
        }
        let mut methods = [0u8; 1];
        client.read_exact(&mut methods)?;
        client.read_exact(&mut vec![0u8; methods[0] as usize])?;
        client.write_all(&[5, 0])?;
        let mut head = [0u8; 4];
        client.read_exact(&mut head)?;
        let mut away = false;
        let host = if head[3] == 3 {
            let mut len = [0u8; 1];
            client.read_exact(&mut len)?;
            let mut name = vec![0u8; len[0] as usize];
            client.read_exact(&mut name)?;
            String::from_utf8_lossy(&name).into_owned()
        } else {
            let mut ip = vec![0u8; if head[3] == 1 { 4 } else { 16 }];
            client.read_exact(&mut ip)?;
            away = ip == AWAY.octets();
            format!("the address {ip:?}")
        };
        asked.lock().push(host);
        let mut port = [0u8; 2];
        client.read_exact(&mut port)?;
        let port = if away { dns_port } else { u16::from_be_bytes(port) };
        relay(client, port, &[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
    }

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let asked: Arc<parking_lot::Mutex<Vec<String>>> = Arc::default();
    let seen = Arc::clone(&asked);
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(client) = client else { return };
            let seen = Arc::clone(&seen);
            std::thread::spawn(move || serve(client, body, dns_port, &seen));
        }
    });
    Ok((port, asked))
}

/// The proxy named in the environment, with the network process on, or off when the variant ends
/// in `-in-process`. The names of the pages go to the proxy: the nameserver, which knows none of
/// them, is not asked. Each page loads a stylesheet from another host, `css.test`, and tries for
/// a server on `localhost`. Before that, unless the proxy is unusable, http and gopher to a name
/// blocked in `dns.local.table` are refused, and reach no proxy, server or nameserver.
/// - `socks`: `ALL_PROXY` is a `socks5://` proxy, which carries http and gopher; a host in
///   `NO_PROXY` is reached directly, and a respawned process uses the proxy too;
/// - `socks-localhost`: the proxy is given as `localhost`, and `localhost` is in `NO_PROXY`: the
///   stylesheet loads, and the page does not get to the server;
/// - `socks-short-address`: the same with the proxy given as `127.1`;
/// - `http`: `HTTP_PROXY` carries http, and gopher goes direct;
/// - `http-named`: the same for a proxy given by a name that leads to this machine;
/// - `http-user`: the same for a proxy with a user name and no password;
/// - `system`: as `http-named`, with the proxy in the system's settings; an address in their
///   exceptions list is reached directly, a name in it is not;
/// - `system-set-aside`: as `http`, with another proxy in the system's settings: the variable
///   counts;
/// - `unusable`: `ALL_PROXY` names no usable proxy: nothing loads, and nothing connects;
/// - `unusable-host`: the same for a proxy whose host is no ASCII name;
/// - `unusable-http`: `HTTP_PROXY` names no usable proxy: http does not load, gopher does;
/// - `unusable-placeholder`: the same for a value the http client skips without an error;
/// - `unusable-system`: the same for the HTTP proxy in the system's settings.
#[cfg(feature = "gopher")]
fn engine_proxy() -> i32 {
    use gosub_config::settings::Setting;
    use gosub_engine::net::system_proxy::{stand_in, Value};
    use std::sync::atomic::Ordering;

    const SYSTEM: &str = "the system's HTTP proxy";
    let variant = std::env::args().nth(2).unwrap_or_default();
    let servers = (|| -> std::io::Result<_> {
        let listen = || -> std::io::Result<(u16, TcpListener)> {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            Ok((listener.local_addr()?.port(), listener))
        };
        let (http, gopher, private) = (listen()?, listen()?, listen()?);
        let page: &'static str = Box::leak(
            format!(
                "<img src='http://localhost:{}/'><link rel=stylesheet href='http://css.test:{}/a.css'>",
                private.0, http.0
            )
            .into_boxed_str(),
        );
        Ok((http, gopher, private.1, page, serve_proxy(page, 0)?, dns_server(false)?))
    })();
    let ((http_port, http), (gopher_port, gopher), private, page, (proxy, asked), (dns_port, looked_up)) = match servers
    {
        Ok(servers) => servers,
        Err(e) => {
            eprintln!("could not start the servers: {e}");
            return 1;
        }
    };
    let (http, gopher, private) = (
        serve_tagged(http, page),
        serve_gopher(gopher),
        serve_tagged(private, "private"),
    );

    let (kind, isolated) = match variant.strip_suffix("-in-process") {
        Some(kind) => (kind, false),
        None => (variant.as_str(), true),
    };
    let kind = kind.to_string();
    let (name, value) = match kind.as_str() {
        "socks" => ("ALL_PROXY", format!("socks5://127.0.0.1:{proxy}")),
        "socks-localhost" => ("ALL_PROXY", format!("socks5://localhost:{proxy}")),
        "socks-short-address" => ("ALL_PROXY", format!("socks5://127.1:{proxy}")),
        "http" => ("HTTP_PROXY", format!("http://127.0.0.1:{proxy}")),
        "http-user" => ("HTTP_PROXY", format!("http://token@127.0.0.1:{proxy}")),
        "http-named" => ("HTTP_PROXY", format!("http://proxy.test:{proxy}")),
        "system" => (SYSTEM, "proxy.test".to_string()),
        "system-set-aside" => ("HTTP_PROXY", format!("http://127.0.0.1:{proxy}")),
        "unusable-system" => (SYSTEM, "${PROXY_HOST}".to_string()),
        "unusable" => ("ALL_PROXY", format!("socks://127.0.0.1:{proxy}")),
        "unusable-host" => ("ALL_PROXY", format!("socks5://b\u{fc}cher.test:{proxy}")),
        "unusable-http" => ("HTTP_PROXY", format!("socks://127.0.0.1:{proxy}")),
        "unusable-placeholder" => ("HTTP_PROXY", format!("http://${{PROXY_HOST}}:{proxy}")),
        other => {
            eprintln!(
                "unknown variant {other:?}; one of socks, socks-localhost, socks-short-address, \
                 http, http-named, http-user, system, system-set-aside, unusable, unusable-host, \
                 unusable-http, unusable-placeholder, unusable-system, each with -in-process or not"
            );
            return 2;
        }
    };
    let system = |host: &str, port: u16| {
        stand_in(vec![
            ("HTTPEnable", Value::Number(1)),
            ("HTTPProxy", Value::Text(host.into())),
            ("HTTPPort", Value::Number(port.into())),
            (
                "ExceptionsList",
                Value::List(vec!["*.named.test".into(), "127.*".into()]),
            ),
        ]);
    };
    if name == SYSTEM {
        system(&value, proxy);
    } else {
        std::env::set_var(name, value);
    }
    if kind == "system-set-aside" {
        system("127.0.0.1", 9);
    }
    if variant.starts_with("socks") {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    }

    let runtime = match engine_runtime() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    exit_code(runtime.block_on(async move {
        let (mut engine, mut events) = start_engine([
            ("security.network_process", Setting::Bool(isolated)),
            // The engine loads the page's subresources itself, whatever this was built with.
            ("security.renderer_process", Setting::Bool(false)),
            ("dns.local.table", Setting::Map(vec![
                "proxy.test=127.0.0.1".into(),
                "blocked.test=".into(),
                "a.named.test=127.0.0.1".into(),
            ])),
            ("dns.mode", Setting::String("nameservers".into())),
            (
                "dns.remote.nameservers",
                Setting::Map(vec![format!("127.0.0.1:{dns_port}")]),
            ),
            ("dns.remote.use_hosts_file", Setting::Bool(false)),
        ])
        .await?;
        net_process_is(&engine, isolated).await?;
        let mut zone = engine
            .zone_builder()
            .create()
            .map_err(|_| "could not create a zone".to_string())?;
        let tab = zone
            .tab_builder()
            .create()
            .await
            .map_err(|_| "could not create a tab".to_string())?;
        let mut visit = async |url: String| -> Result<(), String> {
            tab.navigate(url.clone())
                .await
                .map_err(|e| format!("navigate {url}: {e:?}"))?;
            finished(&mut events, &url).await
        };
        let http_at = |host: &str| format!("http://{host}:{http_port}/");
        let gopher_at = |host: &str| format!("gopher://{host}:{gopher_port}/1/");
        let direct = || (http.load(Ordering::SeqCst), gopher.load(Ordering::SeqCst));
        // The page's own requests come in after the navigation finished.
        let subresources_are_right = async || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !asked.lock().iter().any(|host| host == "css.test") {
                if std::time::Instant::now() > deadline {
                    return Err(format!(
                        "the stylesheet did not go through the proxy, which got {asked:?}"
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            // The image was asked for before the stylesheet. Give it time to get there.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            if private.load(Ordering::SeqCst) != 0 {
                return Err("a public page got to a server on localhost".to_string());
            }
            if asked.lock().iter().any(|host| host == "localhost") {
                return Err("a public page's request for localhost went to the proxy".to_string());
            }
            Ok(())
        };
        let result = async {
            if !kind.starts_with("unusable") {
                for url in [http_at("blocked.test"), gopher_at("blocked.test")] {
                    match visit(url.clone()).await {
                        Ok(()) => return Err(format!("{url} loaded, and its host is blocked")),
                        Err(why) if !why.contains("blocked by URL policy") => {
                            return Err(format!("{url} was not refused: {why}"))
                        }
                        Err(_) => {}
                    }
                }
                if direct() != (0, 0) || !asked.lock().is_empty() {
                    return Err(format!("a blocked host was asked for: {asked:?}, {:?}", direct()));
                }
            }
            match kind.as_str() {
                "http" | "http-named" | "http-user" | "system" | "system-set-aside" => {
                    visit(http_at("page.test")).await?;
                    subresources_are_right().await?;
                    visit(gopher_at("127.0.0.1")).await?;
                    if direct() != (0, 1) {
                        return Err(format!("the proxy got {asked:?}, the servers {:?}", direct()));
                    }
                    if kind == "system" {
                        visit(http_at("a.named.test")).await?;
                        if direct() != (0, 1) || !asked.lock().iter().any(|host| host == "a.named.test") {
                            return Err(format!("a.named.test went past the proxy, which got {asked:?}"));
                        }
                        visit(http_at("127.0.0.1")).await?;
                        if direct().0 == 0 {
                            return Err(format!("127.0.0.1 went to the proxy, which got {asked:?}"));
                        }
                    }
                }
                kind if kind.starts_with("unusable") => {
                    let gopher_loads = visit(gopher_at("127.0.0.1")).await.is_ok();
                    let expected = name != "ALL_PROXY";
                    match visit(http_at("127.0.0.1")).await {
                        Ok(()) => {
                            return Err(format!(
                                "http loaded with an unusable proxy; the proxy got {asked:?}, the servers (http, gopher) {:?}",
                                direct()
                            ))
                        }
                        Err(why) if !why.contains(name) => return Err(format!("{name} is not named: {why}")),
                        Err(_) => {}
                    }
                    if gopher_loads != expected || direct() != (0, usize::from(expected)) || !asked.lock().is_empty() {
                        return Err(format!(
                            "gopher loaded: {gopher_loads}; the proxy got {asked:?}, the servers {:?}",
                            direct()
                        ));
                    }
                }
                _ => {
                    visit(http_at("page.test")).await?;
                    subresources_are_right().await?;
                    visit(gopher_at("hole.test")).await?;
                    if !asked.lock().iter().any(|host| host == "hole.test") {
                        return Err(format!("gopher did not go through the proxy, which got {asked:?}"));
                    }
                    visit(http_at("127.0.0.1")).await?;
                    visit(gopher_at("127.0.0.1")).await?;
                    if asked.lock().iter().any(|host| host.starts_with("the address")) {
                        return Err("a host in NO_PROXY went to the proxy".to_string());
                    }
                    #[cfg(target_os = "linux")]
                    if let Some(pid) = engine.net_process_pid().await {
                        let _ = std::process::Command::new("kill")
                            .args(["-9", &pid.to_string()])
                            .status();
                        // A request sent before the broker noticed is lost: ask again.
                        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                        while visit(http_at("page.test")).await.is_err() {
                            if std::time::Instant::now() > deadline {
                                return Err("nothing loaded through the proxy after a respawn".to_string());
                            }
                        }
                        if engine.net_process_pid().await == Some(pid) {
                            return Err("the network process was not respawned".to_string());
                        }
                    }
                }
            }
            if !looked_up.lock().is_empty() {
                return Err(format!("the nameserver was asked for {looked_up:?}"));
            }
            // Still the same kind of engine: an unusable proxy does not end the network process.
            net_process_is(&engine, isolated).await
        }
        .await;
        engine.close_zone(zone).await;
        let _ = engine.shutdown().await;
        result.map(|()| format!("the proxy was used as {variant} says"))
    }))
}

#[cfg(not(feature = "gopher"))]
fn engine_proxy() -> i32 {
    eprintln!("this harness was built without the gopher feature");
    2
}

type EngineEvents = tokio::sync::broadcast::Receiver<gosub_engine::events::EngineEvent>;

/// An engine with `settings` set, started, and its events from before the start.
async fn start_engine(
    settings: impl IntoIterator<Item = (&'static str, gosub_config::settings::Setting)>,
) -> Result<(gosub_engine::GosubEngine, EngineEvents), String> {
    use gosub_render_pipeline::render::backends::null::NullBackend;
    use gosub_render_pipeline::render::DefaultCompositor;

    let mut engine: gosub_engine::GosubEngine = gosub_engine::GosubEngine::new(
        None,
        Arc::new(NullBackend::new()),
        Arc::new(DefaultCompositor::default()),
    );
    for (key, value) in settings {
        engine
            .settings()
            .set(key, value)
            .map_err(|e| format!("could not set {key}: {e}"))?;
    }
    let events = engine.subscribe_events();
    let run = engine.start().map_err(|_| "engine failed to start".to_string())?;
    tokio::spawn(run);
    Ok((engine, events))
}

/// Fails unless the network process runs (`on`) or does not.
async fn net_process_is(engine: &gosub_engine::GosubEngine, on: bool) -> Result<(), String> {
    if engine.net_process_pid().await.is_some() == on {
        Ok(())
    } else {
        Err(format!("the network process is not as asked (on: {on})"))
    }
}

/// A runtime for a scenario that runs an engine.
fn engine_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("could not build a runtime: {e}"))
}

/// A scenario's exit code: 0 for done, which is printed, 1 for the error, which is too.
fn exit_code(result: Result<String, String>) -> i32 {
    match result {
        Ok(done) => {
            println!("{done}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// Waits up to 15 s for the next navigation to finish: a failure is an error.
#[cfg(feature = "gopher")]
async fn finished(events: &mut EngineEvents, url: &str) -> Result<(), String> {
    use gosub_engine::events::{EngineEvent, NavigationEvent};
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    let done = |event: &EngineEvent| {
        matches!(
            event,
            EngineEvent::Navigation {
                event: NavigationEvent::Finished { .. },
                ..
            }
        )
    };
    next_engine_event(events, deadline, url, done).await.map(|_| ())
}

/// Whether the broker logged that the hosts file was cut for the network process.
struct HostsCut(std::sync::atomic::AtomicBool);

static HOSTS_CUT: HostsCut = HostsCut(std::sync::atomic::AtomicBool::new(false));

impl log::Log for HostsCut {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        if record.args().to_string().contains("the hosts file does not fit") {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn flush(&self) {}
}

/// The DoH settings of the network process scenarios, for a server at `url`, with no
/// fallback.
fn doh_config(url: &str) -> Result<gosub_dns::DnsConfig, String> {
    let dns = gosub_dns::DnsConfig::from_settings_and_files(
        |key| {
            match key {
                "dns.mode" => "doh",
                "dns.remote.doh.url" => url,
                "dns.remote.bootstrap" => "127.0.0.1",
                "dns.remote.fallback" => "off",
                "dns.remote.timeout" => "2",
                "dns.remote.retries" => "1",
                "dns.remote.use_hosts_file" | "dns.local.enabled" => "false",
                _ => "",
            }
            .to_string()
        },
        |_| Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
    );
    if dns.errors().is_empty() {
        Ok(dns)
    } else {
        Err(format!("the DNS settings have errors: {:?}", dns.errors()))
    }
}

/// The `dns.*` settings applied to a running network process (`NetProcess::set_dns`).
/// `a.test` is first in `dns.local.table` at 127.0.0.1, where a server keeps the
/// connection open; the same port on ::1 answers differently.
/// - `moved`: the table then points `a.test` at ::1, and the next request goes there, not
///   over the pooled connection;
/// - `blocked`: the table then blocks `a.test`, and the next request fails;
/// - `respawn`: the table points at ::1 and the process is ended; the respawned one keeps
///   the new table;
/// - `large`: as `moved`, with names behind `a.test`, and a hosts file, that are over the
///   message limit together. Names come from the hosts file too, the broker logs that it was
///   cut, and a respawned process is sent both again.
///   The process starts, and takes the new table without a respawn.
/// - `reset-fails <link>` (Linux): the trust store, a symlink that `SSL_CERT_FILE` names too,
///   is gone while the table moves `a.test`, so no fetcher can drop its connections. Once it
///   is back, the next request through each fetcher goes to the new address.
fn dns_live() -> i32 {
    use gosub_engine::net::process::client::{NetProcess, Outbound};
    use gosub_engine::net::process::protocol::FetchOutcome;
    use gosub_engine::net::ssrf::AddressSpace;

    let variant = std::env::args().nth(2).unwrap_or_default();
    let known = ["moved", "blocked", "respawn", "large"].contains(&variant.as_str());
    if !known && !(cfg!(target_os = "linux") && variant == "reset-fails") {
        eprintln!("unknown variant {variant:?}; one of moved, blocked, respawn, large, reset-fails");
        return 2;
    }
    let (v4, v6) = match loopback_pair() {
        Ok(Some(pair)) => pair,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let Ok(port) = v4.local_addr().map(|a| a.port()) else {
        return 1;
    };
    let first = serve_tagged(v4, "first");
    serve_tagged(v6, "second");
    let more: String = if variant == "large" {
        let rest = "a".repeat(190);
        (0..100_000).map(|i| format!(",{i:06}{rest}.test=")).collect()
    } else {
        String::new()
    };
    let hosts = match variant.as_str() {
        "large" => [
            b"127.0.0.1 h.test\n".as_slice(),
            // Comments: a long list of names takes a debug build too long to load.
            &b"# a comment line\n".repeat(8 * 1024 * 1024 / 17 - 1),
        ]
        .concat(),
        _ => Vec::new(),
    };
    let config = |table: &str| {
        gosub_dns::DnsConfig::from_settings_and_files(
            |key| match key {
                "dns.local.enabled" => "true".to_string(),
                "dns.local.table" => format!("{table}{more}"),
                "dns.mode" if variant == "large" => "nameservers".to_string(),
                "dns.remote.nameservers" if variant == "large" => "192.0.2.1".to_string(),
                "dns.remote.timeout" if variant == "large" => "2".to_string(),
                "dns.remote.retries" if variant == "large" => "1".to_string(),
                "dns.remote.use_hosts_file" if variant == "large" => "true".to_string(),
                _ => String::new(),
            },
            |_| Ok(hosts.clone()),
        )
    };
    if variant == "large" {
        let errors = config("a.test=127.0.0.1").errors().to_vec();
        if !errors.is_empty() {
            eprintln!("the DNS settings have errors: {errors:?}");
            return 1;
        }
        if log::set_logger(&HOSTS_CUT).is_err() {
            eprintln!("a logger is already installed");
            return 1;
        }
        log::set_max_level(log::LevelFilter::Warn);
    }
    let settings = gosub_engine::net::FetcherSettings {
        dns: config("a.test=127.0.0.1"),
        ..gosub_engine::net::FetcherSettings::default()
    };
    let net = match NetProcess::spawn(None, settings) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("could not spawn the network process: {e}");
            return 1;
        }
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        eprintln!("could not start a runtime");
        return 1;
    };
    let get_by = |net: &NetProcess, dns_cache: gosub_engine::zone::DnsCache| {
        let cancel = tokio_util::sync::CancellationToken::new();
        let out = Outbound {
            reach: AddressSpace::Loopback,
            dns_cache,
            ..Outbound::get(format!("http://a.test:{port}/"))
        };
        match runtime.block_on(net.fetch(out, &cancel, None)).outcome {
            FetchOutcome::Ok { status: 200, body, .. } => Ok(String::from_utf8_lossy(&body).into_owned()),
            other => Err(format!("{other:?}")),
        }
    };
    let get = |net: &NetProcess| get_by(net, gosub_engine::zone::DnsCache::Shared);

    let result = (|| -> Result<String, String> {
        if get(&net)? != "first" {
            return Err("the first request did not reach 127.0.0.1".into());
        }
        match variant.as_str() {
            "moved" => {
                net.set_dns(config("a.test=::1"));
                match get(&net)?.as_str() {
                    "second" => Ok(format!("a.test moved to ::1; 127.0.0.1 saw {first:?} requests")),
                    other => Err(format!("a.test still answered from 127.0.0.1 ({other})")),
                }
            }
            "large" => {
                let cut = || HOSTS_CUT.0.swap(false, std::sync::atomic::Ordering::Relaxed);
                if !cut() {
                    return Err("the cut at the start was not logged".into());
                }
                let pid = net.pid();
                net.set_dns(config("a.test=::1"));
                if !cut() {
                    return Err("the cut on the change was not logged".into());
                }
                let body = get(&net)?;
                if net.pid() != pid {
                    return Err("the network process was respawned".into());
                }
                if body != "second" {
                    return Err(format!("a.test still answered from 127.0.0.1 ({body})"));
                }
                let cancel = tokio_util::sync::CancellationToken::new();
                let out = Outbound {
                    reach: AddressSpace::Loopback,
                    ..Outbound::get(format!("http://h.test:{port}/"))
                };
                match runtime.block_on(net.fetch(out, &cancel, None)).outcome {
                    FetchOutcome::Ok { status: 200, .. } => {}
                    other => return Err(format!("h.test did not come from the hosts file: {other:?}")),
                }
                net.condemn();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while net.is_alive() {
                    if std::time::Instant::now() > deadline {
                        return Err("the broker did not notice the kill".into());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                net.ensure_alive();
                match get(&net)?.as_str() {
                    "second" => Ok("a.test moved to ::1 in a large table, also after a respawn".into()),
                    other => Err(format!("the respawned process went back to 127.0.0.1 ({other})")),
                }
            }
            "blocked" => {
                net.set_dns(config("a.test="));
                match get(&net) {
                    Err(e) => Ok(format!("a.test is blocked: {e}")),
                    Ok(body) => Err(format!("a blocked a.test still loaded ({body})")),
                }
            }
            #[cfg(target_os = "linux")]
            "reset-fails" => {
                use gosub_engine::zone::DnsCache::{Off, Shared};
                let expect = |dns_cache, body: &str, when: &str| match get_by(&net, dns_cache)? {
                    got if got == body => Ok(()),
                    got => Err(format!("{when}: {got} answered, not {body} ({dns_cache:?})")),
                };
                let link = std::env::args().nth(3).ok_or("no link to the trust store given")?;
                let io = |e: std::io::Error| format!("{link}: {e}");
                let store = std::fs::read_link(&link).map_err(io)?;
                let take_away = || std::fs::remove_file(&link).map_err(io);
                let put_back = || std::os::unix::fs::symlink(&store, &link).map_err(io);

                expect(Off, "first", "at the start")?;
                take_away()?;
                net.set_dns(config("a.test=::1"));
                expect(Shared, "first", "no trust store")?;
                expect(Shared, "first", "no trust store, second try")?;
                put_back()?;
                expect(Shared, "second", "the trust store is back")?;
                take_away()?;
                expect(Shared, "second", "nothing left to reset")?;
                expect(Off, "first", "no trust store, the other fetcher")?;
                put_back()?;
                expect(Off, "second", "the trust store is back, the other fetcher")?;
                take_away()?;
                net.set_dns(config("a.test=127.0.0.1"));
                expect(Shared, "second", "moved again, no trust store")?;
                put_back()?;
                expect(Shared, "first", "moved again, the trust store is back")?;
                net.set_dns(config("a.test=::1"));
                expect(Shared, "second", "moved with a trust store")?;
                expect(Off, "second", "moved with a trust store")?;
                Ok("every fetcher dropped its connections once it could".into())
            }
            _ => {
                net.set_dns(config("a.test=::1"));
                let Some(pid) = net.pid() else {
                    return Err("no network process to kill".into());
                };
                net.condemn();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while net.is_alive() {
                    if std::time::Instant::now() > deadline {
                        return Err("the broker did not notice the kill".into());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                net.ensure_alive();
                if net.pid().is_none_or(|new| new == pid) {
                    return Err("the network process was not respawned".into());
                }
                match get(&net)?.as_str() {
                    "second" => Ok("the respawned process kept a.test at ::1".into()),
                    other => Err(format!("the respawned process went back to 127.0.0.1 ({other})")),
                }
            }
        }
    })();
    net.shutdown();
    match result {
        Ok(done) => {
            println!("{done}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// `dns.*` changed through the settings store while the engine runs with its network process:
/// `a.test` is in `dns.local.table` at 127.0.0.1, and moved to ::1, where the same ports answer
/// differently. The next http navigation goes to ::1, not over the connection pooled to
/// 127.0.0.1, and so does a gopher one. After `clear_dns_cache` the network process still
/// loads. With `early`, the table is changed right after `start()`, while the I/O thread is
/// still starting: the first navigation goes to ::1.
#[cfg(feature = "gopher")]
fn engine_dns_live() -> i32 {
    use gosub_config::settings::Setting;
    use std::sync::atomic::Ordering;

    let early = std::env::args().nth(2).as_deref() == Some("early");
    let pairs = (loopback_pair(), loopback_pair());
    let ((http_v4, http_v6), (gopher_v4, gopher_v6)) = match pairs {
        // An error in either is not hidden by a skip in the other.
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("{e}");
            return 1;
        }
        (Ok(Some(http)), Ok(Some(gopher))) => (http, gopher),
        _ => return 0,
    };
    let (Ok(http_port), Ok(gopher_port)) = (http_v4.local_addr(), gopher_v4.local_addr()) else {
        return 1;
    };
    let (http_port, gopher_port) = (http_port.port(), gopher_port.port());
    let http = (serve_tagged(http_v4, "first"), serve_tagged(http_v6, "second"));
    let gopher = (serve_gopher(gopher_v4), serve_gopher(gopher_v6));

    let runtime = match engine_runtime() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    exit_code(runtime.block_on(async move {
        let (mut engine, mut events) = start_engine([
            ("security.network_process", Setting::Bool(true)),
            ("dns.local.table", Setting::Map(vec!["a.test=127.0.0.1".into()])),
        ])
        .await?;
        // While the I/O thread is still starting the network process.
        if early {
            engine
                .settings()
                .set("dns.local.table", Setting::Map(vec!["a.test=::1".into()]))
                .map_err(|e| format!("could not set dns.local.table: {e}"))?;
        }
        net_process_is(&engine, true).await?;
        let mut zone = engine
            .zone_builder()
            .create()
            .map_err(|_| "could not create a zone".to_string())?;
        let tab = zone
            .tab_builder()
            .create()
            .await
            .map_err(|_| "could not create a tab".to_string())?;
        let mut visit = async |url: String| -> Result<(), String> {
            tab.navigate(url.clone())
                .await
                .map_err(|e| format!("navigate {url}: {e:?}"))?;
            finished(&mut events, &url).await
        };
        let http_url = format!("http://a.test:{http_port}/");
        let result = async {
            if early {
                visit(http_url.clone()).await?;
                if http.1.load(Ordering::SeqCst) == 0 || http.0.load(Ordering::SeqCst) != 0 {
                    return Err("a change made while the engine started was lost".to_string());
                }
                return Ok(());
            }
            visit(http_url.clone()).await?;
            if http.0.load(Ordering::SeqCst) == 0 {
                return Err("the first navigation did not reach 127.0.0.1".to_string());
            }
            engine
                .settings()
                .set("dns.local.table", Setting::Map(vec!["a.test=::1".into()]))
                .map_err(|e| format!("could not set dns.local.table: {e}"))?;
            let before = http.0.load(Ordering::SeqCst);
            visit(http_url.clone()).await?;
            if http.1.load(Ordering::SeqCst) == 0 || http.0.load(Ordering::SeqCst) != before {
                return Err(format!(
                    "the navigation after the change did not go to ::1 (127.0.0.1: {}, ::1: {})",
                    http.0.load(Ordering::SeqCst),
                    http.1.load(Ordering::SeqCst)
                ));
            }
            visit(format!("gopher://a.test:{gopher_port}/1/")).await?;
            if gopher.1.load(Ordering::SeqCst) == 0 || gopher.0.load(Ordering::SeqCst) != 0 {
                return Err("the gopher navigation after the change did not go to ::1".to_string());
            }
            engine.clear_dns_cache().await;
            let before = http.1.load(Ordering::SeqCst);
            visit(http_url).await?;
            if http.1.load(Ordering::SeqCst) == before {
                return Err("nothing loaded after the DNS cache was cleared".to_string());
            }
            Ok(())
        }
        .await;
        engine.close_zone(zone).await;
        let _ = engine.shutdown().await;
        result.map(|()| "http and gopher followed a.test to ::1 in the network process".to_string())
    }))
}

#[cfg(not(feature = "gopher"))]
fn engine_dns_live() -> i32 {
    eprintln!("this harness was built without the gopher feature");
    2
}

/// The engine's DNS cache, with the network process on (`net`) or off (`in-process`): a zone
/// built with `DnsCache::Off` asks the nameserver for every navigation and leaves nothing for
/// a zone with the cache, which asks once, and again after `clear_dns_cache`. Over http and,
/// with the gopher feature, gopher, which the engine speaks itself. The navigations go to a
/// port nothing listens on: a failed connection is pooled nowhere, so each one looks the name
/// up.
fn engine_dns_cache() -> i32 {
    use gosub_config::settings::Setting;
    use gosub_engine::events::{EngineEvent, NavigationEvent};
    use gosub_engine::zone::DnsCache;

    let net = match std::env::args().nth(2).as_deref() {
        Some("net") => true,
        Some("in-process") => false,
        other => {
            eprintln!("unknown variant {other:?}; one of net, in-process");
            return 2;
        }
    };
    let Ok((dns_port, asked)) = dns_server(false) else {
        eprintln!("could not start the DNS server");
        return 1;
    };
    let Ok((_closed, port)) = gosub_dns::test_server::closed_port() else {
        eprintln!("could not hold a closed port");
        return 1;
    };
    let runtime = match engine_runtime() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    exit_code(runtime.block_on(async move {
        let (mut engine, mut events) = start_engine([
            ("security.network_process", Setting::Bool(net)),
            ("dns.mode", Setting::String("nameservers".into())),
            (
                "dns.remote.nameservers",
                Setting::Map(vec![format!("127.0.0.1:{dns_port}")]),
            ),
            ("dns.remote.use_hosts_file", Setting::Bool(false)),
        ])
        .await?;
        net_process_is(&engine, net).await?;
        let (Ok(mut off), Ok(mut shared)) = (
            engine.zone_builder().dns_cache(DnsCache::Off).create(),
            engine.zone_builder().create(),
        ) else {
            return Err("could not create the zones".to_string());
        };
        let (Ok(off_tab), Ok(shared_tab)) = (off.tab_builder().create().await, shared.tab_builder().create().await)
        else {
            return Err("could not create the tabs".to_string());
        };
        // The names the nameserver was asked for once the navigation to `url` ended either way.
        let mut visit = async |tab: &gosub_engine::tab::TabHandle, url: &str| -> Result<usize, String> {
            tab.navigate(url.to_string())
                .await
                .map_err(|e| format!("navigate {url}: {e:?}"))?;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
            let ended = |event: &EngineEvent| {
                matches!(
                    event,
                    EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. } | NavigationEvent::Failed { .. },
                        ..
                    }
                )
            };
            next_engine_event(&mut events, deadline, url, ended).await?;
            Ok(asked.lock().iter().filter(|a| a.starts_with("dns.test ")).count())
        };
        let mut urls = vec![format!("http://dns.test:{port}/")];
        if cfg!(feature = "gopher") {
            urls.push(format!("gopher://dns.test:{port}/"));
        }
        let result = async {
            let mut all = Vec::new();
            for url in &urls {
                // What the http round kept is not the gopher round's.
                engine.clear_dns_cache().await;
                let start = asked.lock().iter().filter(|a| a.starts_with("dns.test ")).count();
                let mut counts = vec![start];
                for tab in [&off_tab, &off_tab, &shared_tab, &shared_tab] {
                    counts.push(visit(tab, url).await?);
                }
                engine.clear_dns_cache().await;
                counts.push(visit(&shared_tab, url).await?);
                // How often each navigation asked. One may look the name up more than once;
                // with the cache only the first goes out.
                let added: Vec<usize> = counts.windows(2).map(|w| w[1] - w[0]).collect();
                let ok = matches!(added[..], [off, off_again, shared, 0, cleared]
                    if off > 0 && off_again == off && shared > 0 && cleared == shared);
                if !ok {
                    return Err(format!(
                        "{url}: the nameserver was asked {added:?} times by each navigation (off, off, \
                         shared, shared, shared after clearing)"
                    ));
                }
                all.push(added);
            }
            Ok(all)
        }
        .await;
        engine.close_zone(off).await;
        engine.close_zone(shared).await;
        let _ = engine.shutdown().await;
        result.map(|counts| format!("the DNS cache held for the shared zone only (net: {net}): {counts:?}"))
    }))
}

/// `doh` mode inside the sandboxed network process: the child asks a DoH server over HTTPS
/// and checks its certificate there. The server runs in the test; its port and the CA that
/// signed its certificate (hex DER) are the arguments. The certificate is for `dns.test`, and
/// the server answers every A query with 127.0.0.1.
fn doh() -> i32 {
    use gosub_engine::net::process::client::NetProcess;
    use gosub_engine::net::process::protocol::FetchOutcome;
    use gosub_engine::net::ssrf::AddressSpace;

    let args: Vec<String> = std::env::args().collect();
    let (Some(dns_port), Some(ca)) = (args.get(2), args.get(3)) else {
        eprintln!("usage: doh <DoH server port> <CA certificate as hex DER>");
        return 2;
    };
    let Some(dns_port) = dns_port.parse::<u16>().ok().filter(|&port| port != 0) else {
        eprintln!("'{dns_port}' is not a port");
        return 2;
    };
    let ca: Option<Vec<u8>> = (0..ca.len())
        .step_by(2)
        .map(|i| ca.get(i..i + 2).and_then(|byte| u8::from_str_radix(byte, 16).ok()))
        .collect();
    let Some(ca) = ca else {
        eprintln!("the CA certificate is not hex");
        return 2;
    };
    let Ok((port, server)) = serve_once() else {
        eprintln!("could not start the test server");
        return 1;
    };
    let mut dns = match doh_config(&format!("https://dns.test:{dns_port}/dns-query")) {
        Ok(dns) => dns,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    dns.trust_only(ca);
    let settings = gosub_engine::net::FetcherSettings {
        dns,
        ..gosub_engine::net::FetcherSettings::default()
    };
    let net = match NetProcess::spawn(None, settings) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("could not spawn the network process: {e}");
            return 1;
        }
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        eprintln!("could not start a runtime");
        return 1;
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let out = gosub_engine::net::process::client::Outbound {
        reach: AddressSpace::Loopback,
        ..gosub_engine::net::process::client::Outbound::get(format!("http://doh.test:{port}/"))
    };
    let outcome = runtime.block_on(net.fetch(out, &cancel, None)).outcome;
    net.shutdown();
    drop(server);
    match outcome {
        FetchOutcome::Ok { status: 200, body, .. } if body == BODY.as_bytes() => {
            println!("doh.test resolved over DoH in the network process");
            0
        }
        other => {
            eprintln!("doh.test did not load through the network process: {other:?}");
            1
        }
    }
}

/// The network process asks its DNS server through the proxy named in the environment. The
/// arguments: the mode (`doh`, `dot`), the proxy (`socks`, `http`, or `named`, with `doh` only:
/// a SOCKS proxy given by a name only the DNS server knows), and the server's port and CA as
/// for `doh`. The server answers every A query with 127.0.0.1.
///
/// `page.test` is in `NO_PROXY`, so the process looks it up itself, through the proxy. With
/// `named`, `proxy.test` is looked up directly, and `far.test` loads through the proxy.
fn dns_proxy() -> i32 {
    use gosub_engine::net::process::client::{NetProcess, Outbound};
    use gosub_engine::net::process::protocol::FetchOutcome;
    use gosub_engine::net::ssrf::AddressSpace;

    let args: Vec<String> = std::env::args().collect();
    let (Some(mode), Some(kind), Some(dns_port), Some(ca)) = (args.get(2), args.get(3), args.get(4), args.get(5))
    else {
        eprintln!(
            "usage: dns-proxy <doh|dot> <socks|http|named (doh only)> <DNS server port> <CA certificate as hex DER>"
        );
        return 2;
    };
    let Ok(dns_port) = dns_port.parse::<u16>() else {
        eprintln!("'{dns_port}' is not a port");
        return 2;
    };
    let ca = (0..ca.len())
        .step_by(2)
        .filter_map(|i| u8::from_str_radix(ca.get(i..i + 2)?, 16).ok())
        .collect();
    let servers = (|| -> std::io::Result<_> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        Ok((port, serve_tagged(listener, BODY), serve_proxy(BODY, dns_port)?))
    })();
    let (port, _pages, (proxy, asked)) = match servers {
        Ok(servers) => servers,
        Err(e) => {
            eprintln!("could not start the servers: {e}");
            return 1;
        }
    };
    let named = kind == "named";
    let (variable, value) = match kind.as_str() {
        "socks" => ("ALL_PROXY", format!("socks5://127.0.0.1:{proxy}")),
        "named" if mode == "dot" => {
            // The name is looked up directly, and a DoT server is always at port 853.
            eprintln!("named works with doh only");
            return 2;
        }
        "named" => ("ALL_PROXY", format!("socks5://proxy.test:{proxy}")),
        "http" if mode == "doh" => ("HTTPS_PROXY", format!("http://127.0.0.1:{proxy}")),
        "http" => ("ALL_PROXY", format!("http://127.0.0.1:{proxy}")),
        other => {
            eprintln!("unknown proxy {other:?}; one of socks, http, named");
            return 2;
        }
    };
    std::env::set_var(variable, value);
    std::env::set_var("NO_PROXY", "page.test");
    // The proxy's own name has to be found directly, so the server is on this machine then.
    let (address, url_port) = match named {
        true => ("127.0.0.1".to_string(), dns_port),
        false => (AWAY.to_string(), 443),
    };
    let mut dns = gosub_dns::DnsConfig::from_settings_and_files(
        |key| match key {
            "dns.mode" => mode.clone(),
            "dns.remote.doh.url" => format!("https://dns.test:{url_port}/dns-query"),
            "dns.remote.dot.server" => "dns.test".into(),
            "dns.remote.bootstrap" => address.clone(),
            "dns.remote.fallback" => "off".into(),
            "dns.remote.timeout" => "2".into(),
            "dns.remote.retries" => "1".into(),
            "dns.remote.use_hosts_file" | "dns.local.enabled" => "false".into(),
            _ => String::new(),
        },
        |_| Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
    );
    if !dns.errors().is_empty() {
        eprintln!("the DNS settings have errors: {:?}", dns.errors());
        return 1;
    }
    dns.trust_only(ca);
    let settings = gosub_engine::net::FetcherSettings {
        dns,
        ..gosub_engine::net::FetcherSettings::default()
    };
    let net = match NetProcess::spawn(None, settings) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("could not spawn the network process: {e}");
            return 1;
        }
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        eprintln!("could not start a runtime");
        return 1;
    };
    let hosts: &[&str] = if named {
        &["page.test", "far.test"]
    } else {
        &["page.test"]
    };
    for host in hosts {
        let out = Outbound {
            reach: AddressSpace::Loopback,
            ..Outbound::get(format!("http://{host}:{port}/"))
        };
        let cancel = tokio_util::sync::CancellationToken::new();
        match runtime.block_on(net.fetch(out, &cancel, None)).outcome {
            FetchOutcome::Ok { status: 200, body, .. } if body == BODY.as_bytes() => {}
            other => {
                eprintln!("{host} did not load: {other:?}; the proxy got {asked:?}");
                return 1;
            }
        }
    }
    net.shutdown();
    let mut asked = asked.lock().clone();
    asked.sort();
    asked.dedup();
    let wanted: &[&str] = match named {
        true => &["far.test", "the address [127, 0, 0, 1]"],
        false => &["the address [192, 0, 2, 53]"],
    };
    if asked != wanted {
        eprintln!("the proxy got {asked:?}, not {wanted:?}");
        return 1;
    }
    println!("{mode} went through the {kind} proxy");
    0
}

/// `nameservers` mode behind a SOCKS proxy, with the network process on (`net`) or off
/// (`in-process`): the query goes over TCP through the proxy, also after the DNS settings
/// changed.
fn engine_dns_proxy() -> i32 {
    use gosub_config::settings::Setting;
    use gosub_engine::events::{EngineEvent, NavigationEvent};
    use std::time::Duration;

    let isolated = std::env::args().nth(2).as_deref() != Some("in-process");
    let servers = (|| -> std::io::Result<_> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let (dns_port, looked_up) = dns_server(false)?;
        Ok((
            port,
            serve_tagged(listener, "page"),
            looked_up,
            serve_proxy("proxied", dns_port)?,
        ))
    })();
    let (port, pages, looked_up, (proxy, asked)) = match servers {
        Ok(servers) => servers,
        Err(e) => {
            eprintln!("could not start the servers: {e}");
            return 1;
        }
    };
    std::env::set_var("ALL_PROXY", format!("socks5://127.0.0.1:{proxy}"));
    std::env::set_var("NO_PROXY", "dns.test");
    let runtime = match engine_runtime() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    exit_code(runtime.block_on(async move {
        let (mut engine, mut events) = start_engine([
            ("security.network_process", Setting::Bool(isolated)),
            ("security.renderer_process", Setting::Bool(false)),
            ("dns.mode", Setting::String("nameservers".into())),
            ("dns.remote.nameservers", Setting::Map(vec![AWAY.to_string()])),
            ("dns.remote.use_hosts_file", Setting::Bool(false)),
        ])
        .await?;
        net_process_is(&engine, isolated).await?;
        let mut zone = engine
            .zone_builder()
            .create()
            .map_err(|_| "could not create a zone".to_string())?;
        let tab = zone
            .tab_builder()
            .create()
            .await
            .map_err(|_| "could not create a tab".to_string())?;
        let result = async {
            let url = format!("http://dns.test:{port}/");
            let mut visits = 0;
            for round in 1..=2 {
                // The second time until the changed settings reached the resolver: before that
                // its cache answers.
                let changed_by = std::time::Instant::now() + Duration::from_secs(10);
                let seen = loop {
                    tab.navigate(url.clone())
                        .await
                        .map_err(|e| format!("navigate {url}: {e:?}"))?;
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
                    next_engine_event(&mut events, deadline, &url, |event| {
                        matches!(
                            event,
                            EngineEvent::Navigation {
                                event: NavigationEvent::Finished { .. },
                                ..
                            }
                        )
                    })
                    .await?;
                    visits += 1;
                    let seen = std::mem::take(&mut *looked_up.lock());
                    if !seen.is_empty() || round == 1 || std::time::Instant::now() > changed_by {
                        break seen;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                };
                if seen.is_empty() || !seen.iter().all(|query| query == "dns.test tcp") {
                    return Err(format!("round {round}: the nameserver got {seen:?}"));
                }
                if round == 1 {
                    // Any change builds the resolver again, with an empty cache.
                    engine
                        .settings()
                        .set("dns.remote.retries", Setting::UInt(2))
                        .map_err(|e| e.to_string())?;
                }
            }
            let asked = asked.lock().clone();
            if asked.iter().any(|host| host != "the address [192, 0, 2, 53]") {
                return Err(format!("the proxy got {asked:?}"));
            }
            match pages.load(std::sync::atomic::Ordering::SeqCst) {
                served if served == visits => Ok(()),
                served => Err(format!("the page was served {served} times in {visits} visits")),
            }
        }
        .await;
        engine.close_zone(zone).await;
        let _ = engine.shutdown().await;
        result.map(|()| "the nameserver was asked through the proxy".to_string())
    }))
}

/// A server whose certificate no trust store has, reached from the sandboxed network process
/// with the platform's verifier: as the DoH server (`doh`) or as a page over HTTPS (`https`).
/// The verifier has to run there and refuse the certificate; a lookup or connection that ends
/// any other way (the verifier cannot run in the sandbox) fails the scenario. The server runs
/// in the test; its port is the argument.
fn untrusted() -> i32 {
    use gosub_engine::net::process::client::NetProcess;
    use gosub_engine::net::process::protocol::FetchOutcome;
    use gosub_engine::net::ssrf::AddressSpace;

    let args: Vec<String> = std::env::args().collect();
    let (Some(variant), Some(tls_port)) = (args.get(2), args.get(3)) else {
        eprintln!("usage: untrusted <doh|https> <TLS server port>");
        return 2;
    };
    let Some(tls_port) = tls_port.parse::<u16>().ok().filter(|&port| port != 0) else {
        eprintln!("'{tls_port}' is not a port");
        return 2;
    };
    let (dns, target) = match variant.as_str() {
        "doh" => {
            let dns = match doh_config(&format!("https://dns.test:{tls_port}/dns-query")) {
                Ok(dns) => dns,
                Err(e) => {
                    eprintln!("{e}");
                    return 1;
                }
            };
            // Never reached: the lookup fails first.
            (dns, "http://doh.test/".to_string())
        }
        "https" => (
            gosub_dns::DnsConfig::default(),
            format!("https://localhost:{tls_port}/"),
        ),
        other => {
            eprintln!("unknown variant {other:?}; one of doh, https");
            return 2;
        }
    };
    let settings = gosub_engine::net::FetcherSettings {
        dns,
        ..gosub_engine::net::FetcherSettings::default()
    };
    let net = match NetProcess::spawn(None, settings) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("could not spawn the network process: {e}");
            return 1;
        }
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        eprintln!("could not start a runtime");
        return 1;
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let out = gosub_engine::net::process::client::Outbound {
        reach: AddressSpace::Loopback,
        ..gosub_engine::net::process::client::Outbound::get(target.clone())
    };
    let outcome = runtime.block_on(net.fetch(out, &cancel, None)).outcome;
    net.shutdown();
    match outcome {
        // Not just any refusal: without trustd the verifier refuses every certificate, with
        // an internal error instead.
        FetchOutcome::Error(e) if e.contains("invalid peer certificate: UnknownIssuer") => {
            println!("{target} ({variant}): the platform's verifier refused the certificate: {e}");
            0
        }
        other => {
            eprintln!("{target} ({variant}) did not end on the certificate: {other:?}");
            1
        }
    }
}

/// `dns.remote.fallback = ask` with the network process on and its DoH server's port closed:
/// the navigation fails waiting for the answer and the embedder is asked. A settings change
/// replaces the process's resolver, which takes the question back, so the next name is asked
/// about at once. Once the embedder allows the system's resolver the tab's navigation starts
/// again, and then fails on that resolver (no resolver knows `b.invalid`) instead of waiting.
fn engine_dns_ask() -> i32 {
    use gosub_config::settings::Setting;
    use gosub_engine::events::{DnsFallbackAnswer, EngineEvent, NavigationEvent};

    // For https only, which nothing here asks for: the questions say a proxy is in use.
    std::env::set_var("HTTPS_PROXY", "http://127.0.0.1:9");
    let runtime = match engine_runtime() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    exit_code(runtime.block_on(async move {
        let (_closed, dns_port) =
            gosub_dns::test_server::closed_port().map_err(|e| format!("could not hold a closed port: {e}"))?;
        let (mut engine, mut events) = start_engine([
            ("security.network_process", Setting::Bool(true)),
            ("dns.mode", Setting::String("doh".into())),
            (
                "dns.remote.doh.url",
                Setting::String(format!("https://dns.test:{dns_port}/dns-query")),
            ),
            ("dns.remote.bootstrap", Setting::Map(vec!["127.0.0.1".into()])),
            ("dns.remote.fallback", Setting::String("ask".into())),
        ])
        .await?;
        net_process_is(&engine, true).await?;
        engine.set_dns_fallback_prompt(true).await;
        let mut zone = engine
            .zone_builder()
            .create()
            .map_err(|_| "could not create the zone".to_string())?;
        let tab = zone
            .tab_builder()
            .create()
            .await
            .map_err(|_| "could not create the tab".to_string())?;
        // Whether the next navigation of the tab that ends fails waiting for the answer, and
        // whether the question about `host` was told on the way; and the error it ended on.
        let mut ended = async |host: &str| -> Result<(bool, bool, String), String> {
            let mut asked = false;
            let waited = tokio::time::timeout(std::time::Duration::from_secs(15), async {
                loop {
                    match events.recv().await {
                        Ok(EngineEvent::DnsFallbackAsked(told)) if told.host == host && told.proxy => asked = true,
                        Ok(EngineEvent::Navigation {
                            tab_id,
                            event: NavigationEvent::Failed { error, .. },
                        }) if tab_id == tab.tab_id => {
                            return Ok(format!("{error:?}"));
                        }
                        Ok(EngineEvent::Navigation {
                            tab_id,
                            event: NavigationEvent::Finished { .. },
                        }) if tab_id == tab.tab_id => return Err("a.test loaded".to_string()),
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(e) => return Err(format!("event channel closed: {e}")),
                    }
                }
            })
            .await
            .unwrap_or_else(|_| Err("the navigation did not end".to_string()))?;
            Ok((waited.contains("waits for your answer"), asked, waited))
        };
        let result = async {
            tab.navigate("http://a.test/")
                .await
                .map_err(|e| format!("navigate: {e:?}"))?;
            let (waited, asked, _) = ended("a.test").await?;
            let first = (waited, asked);
            if first != (true, true) {
                return Err(format!(
                    "first navigation (waited, asked): {first:?}, want (true, true)"
                ));
            }
            engine
                .settings()
                .set("dns.remote.timeout", Setting::UInt(3))
                .map_err(|e| format!("could not set dns.remote.timeout: {e}"))?;
            // The change reaches the network process through the I/O thread. No lookup runs on
            // the resolver it replaces, which takes the question back.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while let Some(question) = engine.dns_fallback_question() {
                if std::time::Instant::now() > deadline {
                    return Err(format!(
                        "the question about {} is still out after the settings change",
                        question.host
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            let mut second = (false, false);
            for _ in 0..20 {
                tab.navigate("http://b.invalid/")
                    .await
                    .map_err(|e| format!("navigate: {e:?}"))?;
                let (waited, asked, _) = ended("b.invalid").await?;
                second = (waited, asked);
                if second.1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            if second != (true, true) {
                return Err(format!(
                    "after the settings change (waited, asked about b.invalid): {second:?}, want (true, true)"
                ));
            }
            let question = engine
                .dns_fallback_question()
                .ok_or("no question out after b.invalid was asked about")?;
            if question.host != "b.invalid" {
                return Err(format!("the question out is about {}, want b.invalid", question.host));
            }
            engine.answer_dns_fallback(question.token, DnsFallbackAnswer::UntilRecovered);
            // No navigation of our own: the engine starts the tab's again.
            let (waited, asked, error) = ended("b.invalid").await?;
            if (waited, asked) != (false, false) {
                return Err(format!(
                    "after the allow (waited, asked): {:?}, want (false, false)",
                    (waited, asked)
                ));
            }
            // The system's resolver answered the lookup started again; a no that reached the
            // network process instead would fail it on the DoH server. The error is the one the
            // system's resolver gives here, in the platform's words.
            let system = match gosub_dns::lookup(&gosub_dns::System, "b.invalid", gosub_dns::Purpose::Page).await {
                Ok(answer) => return Err(format!("the system's resolver knows b.invalid: {answer:?}")),
                Err(e) => e.to_string(),
            };
            if !error.contains(&system) {
                return Err(format!(
                    "after the allow, the system resolver did not answer: {error}, want {system}"
                ));
            }
            Ok(())
        }
        .await;
        engine.close_zone(zone).await;
        let _ = engine.shutdown().await;
        result.map(|()| {
            "the network process asked, took a question back, and an allow started the navigation again".to_string()
        })
    }))
}

/// A 2x2 RGBA PNG: red, green, blue, white.
const SAMPLE_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00,
    0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00, 0x00, 0x72, 0xB6, 0x0D, 0x24, 0x00, 0x00, 0x00, 0x12, 0x49,
    0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0xF0, 0x1F, 0x0C, 0x81, 0x34, 0x18, 0x00, 0x00, 0x49, 0xC8,
    0x09, 0xF7, 0xF9, 0xAB, 0xB6, 0x0D, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

/// The decode boundary: real image bytes go into a throwaway process and the
/// exact pixels come back.
fn decode() -> i32 {
    use gosub_engine::decoder_process::client::ProcessImageDecoder;
    use gosub_interface::media_decoder::{BrokeredDecode, ImageDecoder};

    match ProcessImageDecoder.decode(Some("image/png"), SAMPLE_PNG) {
        Ok(BrokeredDecode::Raster(image)) => {
            if (image.width, image.height) != (2, 2) {
                eprintln!("expected a 2x2 image, got {}x{}", image.width, image.height);
                return 1;
            }
            let expected: &[u8] = &[255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255];
            if image.rgba.as_ref() != expected {
                eprintln!("pixels did not survive the boundary: {:?}", image.rgba.as_ref());
                return 1;
            }
        }
        Err(e) => {
            eprintln!("decode in a separate process failed: {e}");
            return 1;
        }
    }

    // Header parsing runs in the child too.
    match ProcessImageDecoder.dimensions(Some("image/png"), SAMPLE_PNG) {
        Ok((2, 2)) => {}
        other => {
            eprintln!("expected 2x2 from the decoder's header parse, got {other:?}");
            return 1;
        }
    }

    // SVG comes back rasterized at its intrinsic size: the tree never leaves
    // the child. A logo-sized SVG (with text) must produce pixels, not a
    // dead decoder.
    match ProcessImageDecoder.decode(Some("image/svg+xml"), SAMPLE_SVG) {
        Ok(BrokeredDecode::Raster(image)) if image.natural.is_some() => {
            eprintln!("an SVG with a width and a height claimed {:?}", image.natural);
            return 1;
        }
        Ok(BrokeredDecode::Raster(image)) if image.width > 1 && image.height > 1 => {}
        Ok(BrokeredDecode::Raster(image)) => {
            eprintln!("an SVG rasterized to {}x{}", image.width, image.height);
            return 1;
        }
        Err(e) => {
            eprintln!("SVG decode in a separate process failed: {e}");
            return 1;
        }
    }

    // One without a size is still rasterized at some size, and says it gave none.
    let sizeless =
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 12"><rect width="24" height="12"/></svg>"#;
    match ProcessImageDecoder.decode(Some("image/svg+xml"), sizeless) {
        Ok(BrokeredDecode::Raster(image))
            if image
                .natural
                .is_some_and(|n| n.width.is_none() && n.height.is_none() && n.ratio == Some(2.0)) =>
        {
            0
        }
        Ok(BrokeredDecode::Raster(image)) => {
            eprintln!("a size-less SVG claimed {:?}", image.natural);
            1
        }
        Err(e) => {
            eprintln!("SVG decode in a separate process failed: {e}");
            1
        }
    }
}

/// A small SVG with a `<text>` element, so decoding it consults the fontdb.
const SAMPLE_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="18" height="18"><rect width="18" height="18" fill="#f60"/><text x="4" y="13" font-family="serif" font-size="10">Y</text></svg>"##;

/// The open question for a renderer process: can text be laid out by a process
/// confined the way a renderer must be?
fn fonts_under_lockdown<F: FontSystem + Default>() -> i32 {
    use gosub_interface::font_system::TextStyle;

    let mut fonts = F::default();
    println!("font backend: {}", std::any::type_name::<F>());

    // Warm-up. `families()` is documented to populate lazily-built databases, and
    // resolving plus shaping forces the actual file reads that follow.
    let families = fonts.families();
    println!("warm-up: {} families visible before lockdown", families.len());
    if families.is_empty() {
        eprintln!("no font families found; this host cannot answer the question");
        return 2;
    }
    // Exercise the trait hook rather than hand-rolled warm-up: this is what a
    // renderer will call, and it is the configured font system's own answer to
    // "get ready to be confined". Timed and measured, because the cost of that
    // answer is part of whether the strategy is usable. This scenario tests the
    // *full* lockdown, so any answer below `Full` ends it here - the tiered
    // scenarios cover the rest.
    let rss_before_mib = rss_mib();
    let start = std::time::Instant::now();
    match fonts.prepare_for_confinement() {
        Confinement::Full => {}
        other => {
            eprintln!("this font system does not support full confinement: {other:?}");
            return 3;
        }
    }
    println!(
        "prepare_for_confinement over {} families: {:?}, RSS {} -> {} MiB",
        families.len(),
        start.elapsed(),
        rss_before_mib,
        rss_mib()
    );

    gosub_sandbox::lock_down_renderer();

    // Text and a size never used above, so any per-face lazy load still pending
    // has to happen now - after the sandbox is in place.
    let cold_style = TextStyle::new("serif", 31.0);
    let (cold_w, cold_h) = fonts.measure("Text shaped only after the sandbox applied", &cold_style);
    if cold_w <= 0.0 || cold_h <= 0.0 {
        eprintln!("shaping under lockdown produced an empty box ({cold_w}x{cold_h})");
        return 1;
    }
    println!("shaped {cold_w:.1}x{cold_h:.1} under the renderer lockdown");

    // A real page runs hundreds of layouts before it first needs some face.
    // Parley prunes its source cache every layout (entries idle for 128
    // layouts go), so a warm-up that merely *loaded* every face is undone by
    // the time a long page reaches a face it has not used yet - and the
    // reload is a file read. Churn past that window, then ask for a face
    // nothing above has touched.
    let churn_style = TextStyle::new("sans-serif", 13.0);
    for i in 0..300 {
        let _ = fonts.measure(&format!("layout {i}"), &churn_style);
    }
    let mut late_style = TextStyle::new("serif", 27.0);
    late_style.weight = gosub_interface::font_system::FontWeight(700);
    late_style.style = gosub_interface::font::FontStyle::Italic;
    let (late_w, late_h) = fonts.measure("Bold italic serif, first used after 300 layouts", &late_style);
    if late_w <= 0.0 || late_h <= 0.0 {
        eprintln!("shaping a late face under lockdown produced an empty box ({late_w}x{late_h})");
        return 1;
    }
    println!("shaped a never-before-used face after 300 layouts under lockdown ({late_w:.1}x{late_h:.1})");
    0
}

/// The middle tier: can a font system that *cannot* be confined outright
/// (fontconfig consults the filesystem while shaping) run in a renderer that is
/// allowed to read font paths and nothing else?
fn fonts_under_font_readable_lockdown<F: FontSystem + Default>() -> i32 {
    use gosub_interface::font_system::TextStyle;

    let mut fonts = F::default();
    println!("font backend: {}", std::any::type_name::<F>());

    let families = fonts.families();
    println!("{} families visible before lockdown", families.len());
    if families.is_empty() {
        eprintln!("no font families found; this host cannot answer the question");
        return 2;
    }

    // A runtime guard rather than a cfg'd block, so the code below it is not
    // flagged unreachable on the platforms this returns on.
    if cfg!(not(target_os = "linux")) {
        eprintln!("the font-readable renderer tier exists only on Linux");
        return 2;
    }
    #[cfg(target_os = "linux")]
    {
        let paths = gosub_sandbox::font_filesystem_paths();
        if paths.is_empty() {
            eprintln!("no font paths exist on this host; the profile would test nothing");
            return 2;
        }
        println!(
            "font paths granted read-only: {}",
            paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let refs: Vec<(&std::path::Path, bool)> = paths.iter().map(|p| (p.as_path(), false)).collect();
        gosub_sandbox::scope_renderer_font_filesystem(&refs);
        gosub_sandbox::lock_down_renderer_with_font_access();
    }

    // Never shaped, never warmed: the match runs cold, under the profile.
    let cold_style = TextStyle::new("serif", 31.0);
    let (cold_w, cold_h) = fonts.measure("Text shaped only after the sandbox applied", &cold_style);
    if cold_w <= 0.0 || cold_h <= 0.0 {
        eprintln!("shaping under the font-readable lockdown produced an empty box ({cold_w}x{cold_h})");
        return 1;
    }
    println!("shaped {cold_w:.1}x{cold_h:.1} under the font-readable renderer lockdown");
    0
}

/// Web fonts under the middle tier - the follow-up that decides whether the
/// tier is actually usable, because `@font-face` is everywhere.
fn webfont_under_font_readable_lockdown<F: FontSystem + Default>() -> i32 {
    use gosub_interface::font_system::{FontQuery, TextStyle};

    let mut fonts = F::default();
    println!("font backend: {}", std::any::type_name::<F>());
    let _ = fonts.families();

    let Ok(resolved) = fonts.resolve(&FontQuery::new(&["sans-serif"])) else {
        eprintln!("no resolvable font on this host to use as sample bytes");
        return 2;
    };
    let downloaded: Vec<u8> = resolved.blob.data.as_ref().as_ref().to_vec();
    if downloaded.is_empty() {
        eprintln!("resolved font carried no bytes; the control is broken");
        return 2;
    }
    println!("holding {} bytes of font data before lockdown", downloaded.len());

    if cfg!(not(target_os = "linux")) {
        eprintln!("the font-readable renderer tier exists only on Linux");
        return 2;
    }
    #[cfg(target_os = "linux")]
    {
        let scratch = std::env::temp_dir().join(format!("gosub-webfont-scratch-{}", std::process::id()));
        if std::fs::create_dir_all(&scratch).is_err() {
            eprintln!("could not create the scratch directory; cannot set the tier up");
            return 2;
        }
        // Backends that stage fonts as files use the standard temp dir; point
        // it inside the ruleset so the write is scoped, not just allowed.
        std::env::set_var("TMPDIR", &scratch);

        let paths = gosub_sandbox::font_filesystem_paths();
        let mut refs: Vec<(&std::path::Path, bool)> = paths.iter().map(|p| (p.as_path(), false)).collect();
        refs.push((scratch.as_path(), true));
        gosub_sandbox::scope_renderer_font_filesystem(&refs);
        gosub_sandbox::lock_down_renderer_with_font_access();
    }

    if let Err(e) = fonts.register_font(downloaded, Some("gosub-webfont-test")) {
        eprintln!("registering a web font under the font-readable lockdown failed: {e:?}");
        return 1;
    }
    let (w, h) = fonts.measure(
        "Web font registered after the sandbox applied",
        &TextStyle::new(resolved.family.clone(), 24.0),
    );
    if w <= 0.0 || h <= 0.0 {
        eprintln!("shaping with the registered font produced an empty box ({w}x{h})");
        return 1;
    }
    println!("registered and shaped {w:.1}x{h:.1} under the font-readable renderer lockdown");
    0
}

/// The render pipeline under the renderer lockdown, in *this* process - the
/// same stages the forked renderer runs, minus the fork machinery, so a
/// pipeline-vs-sandbox failure can be debugged (and bisected) directly.
fn render_under_lockdown<F: FontSystem + Default>() -> i32 {
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::fork_server::renderer;

        let mut fonts = F::default();
        println!("font backend: {}", std::any::type_name::<F>());
        let _ = fonts.families();
        match fonts.prepare_for_confinement() {
            Confinement::Full => {}
            other => {
                eprintln!("this scenario needs a fully-confinable font system, got {other:?}");
                return 2;
            }
        }

        // SVG text goes through a system fontdb that loads face files lazily;
        // pin them before the lockdown, exactly as the fork server does.
        gosub_render_pipeline::common::media::SvgDecoder::pin_system_fonts();
        gosub_sandbox::preload_lazy_libraries();
        let media_store = std::sync::Arc::new(gosub_render_pipeline::common::media::MediaStore::new());

        gosub_sandbox::lock_down_renderer();

        let shared: std::sync::Arc<parking_lot::Mutex<dyn FontSystem>> =
            std::sync::Arc::new(parking_lot::Mutex::new(fonts));
        let (summary, baked, _hit_regions) = renderer::render_page::<TileConfig<F>>(
            renderer::PageRequest {
                html: "<html><body><h1>Under lockdown</h1><p>Rendered without a fork.</p></body></html>",
                page_url: "about:blank",
                viewport_width: 1280.0,
                viewport_height: 720.0,
                known_tiles: &Default::default(),
                hovered_node: None,
                dpr: 1.0,
                media: gosub_engine::fork_server::protocol::MediaPrefs::default(),
            },
            shared,
            media_store,
            std::sync::Arc::new(gosub_engine::net::resource_loader::NoResourceLoader),
        );
        if summary.page_height <= 0.0 || summary.paint_commands == 0 {
            eprintln!("implausible page under lockdown: {summary:?}");
            return 1;
        }
        // With a rasterizer compiled in, stage 6 must run under this sandbox
        // too, and produce pixels that are actually ink rather than zeroes.
        if cfg!(feature = "cairo-tiles") {
            let inked: u64 = baked
                .iter()
                .map(|tile| match tile {
                    renderer::RenderedTile::Fresh { tile, .. } => match &tile.pixels {
                        gosub_render_pipeline::common::texture::TilePixels::Cpu(bytes) => {
                            bytes.iter().filter(|&&b| b != 0).count() as u64
                        }
                        gosub_render_pipeline::common::texture::TilePixels::Gpu(_) => 0,
                    },
                    // Nothing was rasterized here (no broker memory in this
                    // scenario, so this cannot happen).
                    renderer::RenderedTile::Unchanged { .. } => 0,
                })
                .sum();
            if baked.is_empty() || inked == 0 {
                eprintln!("rasterization under lockdown produced no ink ({} tiles)", baked.len());
                return 1;
            }
            println!(
                "rasterized {} tiles under lockdown ({inked} non-zero bytes)",
                baked.len()
            );
        }
        println!(
            "rendered a {:.0}x{:.0} page under the renderer lockdown ({} paint commands)",
            summary.page_width, summary.page_height, summary.paint_commands
        );
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the renderer lockdown exists only on Linux");
        2
    }
}

/// The exec-fresh renderer, driven directly: spawn one throwaway
/// font-readable-confined renderer process, have it render the same
/// css+font+img page the fork-server scenario uses, and verify the brokered
/// loads and the streamed tiles - the `FontPathsReadable` tier's whole
/// render path, without an engine around it.
fn exec_renderer_roundtrip<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        let html = r#"
            <html><head>
            <link rel="stylesheet" href="/page.css">
            <style> body { margin: 0; } h1 { font-size: 32px; } </style></head>
            <body>
                <h1>Rendered in an exec'd renderer</h1>
                <div class="card"><p>One page, one process, gone.</p></div>
                <img src="/tile.png" width="64" height="64">
            </body></html>
        "#;
        let font_bytes = {
            use gosub_interface::font_system::FontQuery;
            let mut fonts = gosub_fontmanager::ParleyFontSystem::default();
            let _ = fonts.families();
            fonts
                .resolve(&FontQuery::new(&["sans-serif"]))
                .map(|resolved| resolved.blob.data.as_ref().as_ref().to_vec())
                .unwrap_or_default()
        };
        let loader = HarnessResourceLoader {
            font: font_bytes,
            ..Default::default()
        };

        match gosub_engine::render_process::client::render_page(
            html,
            "http://harness.invalid/index.html",
            "exec-harness-tab",
            (1280.0, 720.0),
            &loader,
            &Default::default(),
            None,
        ) {
            Ok(page) => {
                let (summary, tiles) = (page.summary, page.tiles);
                if summary.page_height < 300.0 || summary.paint_commands == 0 {
                    eprintln!("implausible page from the exec'd renderer: {summary:?}");
                    return 1;
                }
                if page.hit_regions.is_empty() {
                    eprintln!("the exec'd renderer shipped no hit-test geometry");
                    return 1;
                }
                let paths = loader.paths.lock().clone();
                for expected in ["/tile.png", "/page.css", "/face.ttf"] {
                    if !paths.iter().any(|p| p.ends_with(expected)) {
                        eprintln!("the exec'd renderer never requested {expected} (saw: {paths:?})");
                        return 1;
                    }
                }
                if cfg!(feature = "cairo-tiles") && tiles.is_empty() {
                    eprintln!("no tiles arrived from the exec'd renderer");
                    return 1;
                }
                println!(
                    "exec'd renderer rendered a {:.0}x{:.0} page: {} tiles, {} brokered requests",
                    summary.page_width,
                    summary.page_height,
                    tiles.len(),
                    paths.len()
                );
                0
            }
            Err(e) => {
                eprintln!("exec'd render failed: {e}");
                1
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the exec'd renderer exists only on Linux");
        2
    }
}

/// The engine-side wiring: `GosubEngine` itself spawns the fork server when
/// `security.renderer_process` is on, announces the tier, hands out the
/// handle, and tears it down at shutdown.
fn engine_renderer_process<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::fork_server::protocol::ConfinementTier;
        use gosub_engine::GosubEngine;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };

        runtime.block_on(async move {
            let compositor = Arc::new(DefaultCompositor::default());
            // The engine runs the same configuration the child dispatch uses,
            // so its (static) font-system tier decides the renderer mechanism.
            let mut engine: GosubEngine<TileConfig<F>> =
                GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::clone(&compositor));

            if let Err(e) = engine.settings().set("security.renderer_process", Setting::Bool(true)) {
                eprintln!("could not enable the renderer process: {e}");
                return 1;
            }

            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);

            // What the engine starts depends on the configured font system's
            // static tier: `Full` gets a warmed fork server, `FontPathsReadable`
            // gets exec-per-render mode (no long-lived process at all).
            match F::confinement() {
                Confinement::Full => {
                    let Some(tier) = engine.renderer_process_tier() else {
                        if !cfg!(feature = "cairo-tiles") {
                            eprintln!(
                                "no forked rasterizer compiled in (engine feature `cairo-tiles`); nothing to spawn"
                            );
                            return 2;
                        }
                        eprintln!("the engine did not start a renderer fork server");
                        return 1;
                    };
                    println!("engine renderer process tier: {tier:?}");
                    if !matches!(tier, ConfinementTier::Full) {
                        eprintln!("expected the Full tier, got {tier:?}");
                        return 1;
                    }
                    let Some(server) = engine.renderer_process() else {
                        eprintln!("tier announced but no handle exposed");
                        return 1;
                    };
                    let outcome = server.lock().render_page(
                        "<html><body><p>Rendered through the engine's fork server.</p></body></html>",
                        "http://harness.invalid/",
                        "fork-harness-tab",
                        (1280.0, 720.0),
                        &gosub_engine::net::resource_loader::NoResourceLoader,
                        &Default::default(),
                        None,
                    );
                    match outcome {
                        Ok(page) => {
                            let (summary, tiles) = (page.summary, page.tiles);
                            if summary.page_height <= 0.0 || summary.paint_commands == 0 {
                                eprintln!("implausible page through the engine handle: {summary:?}");
                                return 1;
                            }
                            println!(
                                "engine-held fork server rendered a {:.0}x{:.0} page ({} tiles over shm)",
                                summary.page_width,
                                summary.page_height,
                                tiles.len()
                            );
                        }
                        Err(e) => {
                            eprintln!("rendering through the engine handle failed: {e}");
                            return 1;
                        }
                    }
                }
                Confinement::FontPathsReadable => {
                    if engine.renderer_process_tier().is_some() {
                        eprintln!("a FontPathsReadable config must not spawn a fork server");
                        return 1;
                    }
                    println!("exec-per-render mode: no fork server spawned, renderers spawn per render");
                }
                Confinement::Unsupported(reason) => {
                    eprintln!("unexpected Unsupported tier: {reason}");
                    return 1;
                }
            }

            // The tab route: a real navigation whose frame is rendered
            // out-of-process - forked from the fork server (Full) or in a
            // throwaway exec'd renderer (FontPathsReadable). The tab worker
            // captures the document source, sends it out, and submits the
            // returned tiles to the compositor - the same code path an
            // embedder's window drives.
            {
                use gosub_engine::events::{NavigationEvent, TabCommand};

                use gosub_engine::zone::ZoneServices;
                use gosub_render_pipeline::render::backend::ExternalHandle;

                let Ok((port, _server)) = serve_once_with(TALL_BODY) else {
                    eprintln!("could not start the test server");
                    return 1;
                };
                let mut events = engine.subscribe_events();
                let services = ZoneServices::default();
                let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                    eprintln!("could not create a zone");
                    return 1;
                };
                let Ok(tab) = zone.tab_builder().create().await else {
                    eprintln!("could not create a tab");
                    return 1;
                };
                let _ = tab
                    .send(TabCommand::SetViewport {
                        x: 0,
                        y: 0,
                        width: 1280,
                        height: 720,
                    })
                    .await;
                if tab.navigate(format!("http://127.0.0.1:{port}/")).await.is_err() {
                    eprintln!("navigate failed");
                    return 1;
                }
                let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;

                // Wait for the navigation, then for a frame to reach the
                // compositor - both on a clock.
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
                loop {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        eprintln!("timed out waiting for the navigation to finish");
                        return 1;
                    }
                    match tokio::time::timeout(remaining, events.recv()).await {
                        Ok(Ok(gosub_engine::events::EngineEvent::Navigation {
                            event: NavigationEvent::Finished { .. },
                            ..
                        })) => break,
                        Ok(Ok(gosub_engine::events::EngineEvent::Navigation {
                            event: NavigationEvent::Failed { error, .. },
                            ..
                        })) => {
                            eprintln!("navigation failed: {error}");
                            return 1;
                        }
                        Ok(Ok(_)) => continue,
                        // A slow reader missed some events; the channel is fine,
                        // and the deadline still bounds the wait.
                        Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                        _ => {
                            eprintln!("event channel closed or timed out");
                            return 1;
                        }
                    }
                }

                let frame = loop {
                    if tokio::time::Instant::now() >= deadline {
                        eprintln!("timed out waiting for a remotely rendered frame");
                        return 1;
                    }
                    match compositor.frame_for(tab.tab_id) {
                        Some(handle @ ExternalHandle::TileCache { .. }) => break handle,
                        _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                    }
                };
                let ExternalHandle::TileCache { tiles, page_height, .. } = frame else {
                    eprintln!("expected a TileCache frame");
                    return 1;
                };
                if page_height <= 0.0 {
                    eprintln!("remotely rendered frame has no page height");
                    return 1;
                }
                if cfg!(feature = "cairo-tiles") && tiles.is_empty() {
                    eprintln!("remotely rendered frame carried no tiles");
                    return 1;
                }
                println!(
                    "tab frame rendered out-of-process: {} tiles, page height {page_height:.0}",
                    tiles.len()
                );

                // Hit testing on a remotely rendered page: the layer list is
                // process-local, so this can only work off the geometry the
                // renderer shipped. The served page is one big link, so a
                // move into it must raise HoverUrl with that href.
                let _ = tab.send(TabCommand::MouseMove { x: 50.0, y: 50.0 }).await;
                let hover_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                let mut hovered: Option<String> = None;
                while tokio::time::Instant::now() < hover_deadline {
                    let remaining = hover_deadline.saturating_duration_since(tokio::time::Instant::now());
                    match tokio::time::timeout(remaining, events.recv()).await {
                        Ok(Ok(gosub_engine::events::EngineEvent::HoverUrl { url: Some(url), .. })) => {
                            hovered = Some(url);
                            break;
                        }
                        Ok(Ok(_)) => continue,
                        Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                        _ => break,
                    }
                }
                match hovered {
                    Some(url) if url.contains("example.test/target") => {
                        println!("hit test on the remotely rendered page found the link: {url}");
                    }
                    Some(url) => {
                        eprintln!("hovered an unexpected url: {url}");
                        return 1;
                    }
                    None => {
                        eprintln!("no HoverUrl for a remotely rendered page: hit testing is not working");
                        return 1;
                    }
                }

                // Scrolling a remotely rendered page: the first frame carried
                // only a window of the tall page; scrolling far past it must
                // bring more tiles, delivered by a pass that ran while frames
                // kept flowing - so a later frame has to hold more tiles.
                let _ = tab
                    .send(TabCommand::MouseScroll {
                        delta_x: 0.0,
                        delta_y: 6000.0,
                        precise: false,
                    })
                    .await;
                let scroll_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
                let grown = loop {
                    if tokio::time::Instant::now() >= scroll_deadline {
                        break None;
                    }
                    match compositor.frame_for(tab.tab_id) {
                        Some(ExternalHandle::TileCache {
                            tiles: now, scroll_y, ..
                        }) if now.len() > tiles.len() => {
                            break Some((now.len(), scroll_y));
                        }
                        _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                    }
                };
                match grown {
                    Some((count, scroll_y)) if cfg!(feature = "cairo-tiles") => {
                        println!(
                            "scrolled to {scroll_y:.0}: frame grew from {} to {count} tiles via an async pass",
                            tiles.len()
                        );
                    }
                    Some(_) => {}
                    None if cfg!(feature = "cairo-tiles") => {
                        eprintln!("no frame with more tiles arrived after scrolling a tall remote page");
                        return 1;
                    }
                    None => {}
                }

                // Zooming a page a resident renderer retains: the renderer lays it out again at
                // the new scale, as for a resize, and the page is not built again (its scripts
                // would run again and what was typed would be gone). Tiles come back drawn at it.
                // Without a rasterizer the frames carry no tiles; the scale they are stamped with
                // and the passes that ran still say what happened.
                if matches!(F::confinement(), Confinement::Full) {
                    let mut telemetry = gosub_engine::telemetry::subscribe();
                    let _ = tab.send(TabCommand::SetDisplayScale { scale: 1.5 }).await;
                    let zoom_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
                    let zoomed = loop {
                        if tokio::time::Instant::now() >= zoom_deadline {
                            break None;
                        }
                        match compositor.frame_for(tab.tab_id) {
                            Some(ExternalHandle::TileCache { tiles, scale, .. })
                                if scale == 1.5
                                    && (!cfg!(feature = "cairo-tiles")
                                        || tiles.first().is_some_and(|t| t.width == 384)) =>
                            {
                                break Some(tiles.len());
                            }
                            _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                        }
                    };
                    let Some(count) = zoomed else {
                        eprintln!("no frame drawn at 1.5 arrived after zooming a remote page");
                        return 1;
                    };
                    let mut kinds = Vec::new();
                    while let Ok(event) = telemetry.try_recv() {
                        kinds.push(event.kind.clone());
                    }
                    if kinds.iter().any(|k| k == "remote.navigate") {
                        eprintln!("zooming built the page again in its renderer: {kinds:?}");
                        return 1;
                    }
                    if !kinds.iter().any(|k| k == "remote.resize") {
                        eprintln!("zooming did not lay the page out again in its renderer: {kinds:?}");
                        return 1;
                    }
                    println!("zoomed to 1.5 through a remote resize: {count} tiles");
                }

                engine.close_zone(zone).await;
            }

            if engine.shutdown().await.is_err() {
                eprintln!("engine shutdown failed");
                return 1;
            }
            0
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the renderer process exists only on Linux");
        2
    }
}

/// Answers a forked renderer's brokered subresource requests from memory,
/// recording them - the harness's stand-in for the engine's cookie-attaching
/// brokered loader. Serves an image, an external stylesheet (which declares a
/// layout-visible rule and an `@font-face`), and the font that face names.
#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
struct HarnessResourceLoader {
    served: std::sync::atomic::AtomicU64,
    /// Raw SFNT bytes served as `/face.ttf` (a real installed font, read
    /// broker-side where files are still reachable).
    font: Vec<u8>,
    /// Every path requested, in order - what the assertions read.
    paths: parking_lot::Mutex<Vec<String>>,
}

/// The stylesheet the renderer must fetch through the broker: one rule that
/// visibly moves layout (asserted via page height) and one `@font-face` whose
/// font must come back through the same channel.
#[cfg(target_os = "linux")]
const HARNESS_CSS: &str = r#"
    @font-face { font-family: "HarnessFace"; src: url("/face.ttf"); }
    .card { margin-top: 300px; font-family: "HarnessFace"; }
    h1:hover { background: #ff0000; }
"#;

#[cfg(target_os = "linux")]
impl gosub_engine::net::resource_loader::ResourceLoader for HarnessResourceLoader {
    fn load(
        &self,
        url: &url::Url,
        _kind: gosub_engine::net::types::ResourceKind,
    ) -> Result<gosub_engine::net::resource_loader::LoadedResource, gosub_engine::net::resource_loader::LoadError> {
        use gosub_engine::net::resource_loader::{LoadError, LoadedResource};
        self.served.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.paths.lock().push(url.path().to_string());
        match url.path() {
            path if path.ends_with("/tile.png") => Ok(LoadedResource {
                status: 200,
                content_type: Some("image/png".into()),
                body: bytes::Bytes::from_static(SAMPLE_PNG),
                final_url: None,
                opaque: false,
            }),
            path if path.ends_with("/page.css") => Ok(LoadedResource {
                status: 200,
                content_type: Some("text/css".into()),
                body: bytes::Bytes::from_static(HARNESS_CSS.as_bytes()),
                final_url: None,
                opaque: false,
            }),
            path if path.ends_with("/face.ttf") && !self.font.is_empty() => Ok(LoadedResource {
                status: 200,
                content_type: Some("font/ttf".into()),
                body: bytes::Bytes::from(self.font.clone()),
                final_url: None,
                opaque: false,
            }),
            _ => Err(LoadError::Failed(format!("harness does not serve {url}"))),
        }
    }
}

/// The whole phase-4 chain, end to end: the fork server consumes the
/// confinement answer and a forked renderer proves it was consumed correctly.
fn fork_server_roundtrip<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::fork_server::client::ForkServer;
        use gosub_engine::fork_server::protocol::ConfinementTier;

        let mut server = match ForkServer::spawn() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("could not spawn the fork server: {e}");
                return 1;
            }
        };
        println!("fork server ready, tier: {:?}", server.confinement());

        match server.confinement() {
            ConfinementTier::Unsupported(reason) => {
                eprintln!("this font system cannot run isolated ({reason}); nothing to fork");
                server.shutdown();
                return 1;
            }
            // No zygote for this tier: renderers are exec'd fresh, so the
            // correct behaviour is a refusal that says exactly that.
            ConfinementTier::FontPathsReadable => {
                let reply = server.prove_shaping();
                server.shutdown();
                return match reply {
                    Err(e) if e.to_string().contains("no use for a fork server") => {
                        println!("fork refused as designed: {e}");
                        0
                    }
                    Err(e) => {
                        eprintln!("expected the designed refusal, got: {e}");
                        1
                    }
                    Ok(_) => {
                        eprintln!("a FontPathsReadable fork server should refuse to fork, but forked");
                        1
                    }
                };
            }
            ConfinementTier::Full => {}
        }

        match server.prove_shaping() {
            Ok((w, h)) => {
                if w <= 0.0 || h <= 0.0 {
                    eprintln!("forked renderer shaped an empty box ({w}x{h})");
                    return 1;
                }
                println!("forked renderer shaped {w:.1}x{h:.1} under its tier sandbox");
            }
            Err(e) => {
                eprintln!("fork proof failed: {e}");
                return 1;
            }
        }

        // The renderer role proper: the whole pipeline (parse → style →
        // layout → layering → tiling → paint) over a real page, in a fresh
        // forked renderer, single-threaded, under the tier sandbox. The page
        // exercises CSS (inline <style>), block flow, enough text that a
        // dead font system could not fake the numbers - and an image, which
        // the renderer cannot fetch: its request must come back out through
        // the fork server and be answered by the loader below.
        let html = r#"
            <html><head>
            <link rel="stylesheet" href="/page.css">
            <style>
                body { margin: 0; }
                h1 { font-size: 32px; }
                .card { padding: 16px; background: #eee; }
            </style></head>
            <body>
                <h1>Rendered in a forked renderer</h1>
                <div class="card"><p>Laid out, layered, tiled and painted under the
                renderer sandbox, shaping through fonts inherited copy-on-write from
                the fork server. No file was opened past this point.</p></div>
                <img src="/tile.png" width="64" height="64">
            </body></html>
        "#;
        // Real font bytes for `/face.ttf`, read broker-side (files are still
        // reachable here) - the renderer must receive them over the channel,
        // never from disk.
        let font_bytes = {
            use gosub_interface::font_system::FontQuery;
            let mut fonts = gosub_fontmanager::ParleyFontSystem::default();
            let _ = fonts.families();
            fonts
                .resolve(&FontQuery::new(&["sans-serif"]))
                .map(|resolved| resolved.blob.data.as_ref().as_ref().to_vec())
                .unwrap_or_default()
        };
        let loader = HarnessResourceLoader {
            font: font_bytes,
            ..Default::default()
        };
        let mut memory = gosub_engine::fork_server::client::TileMemory::default();
        // Filled from the first render's hit regions; the hover pass below
        // needs node ids, and only the renderer knows them.
        let mut hit_region_nodes: Vec<u64>;
        match server.render_page(
            html,
            "http://harness.invalid/index.html",
            "fork-harness-tab",
            (1280.0, 720.0),
            &loader,
            &memory,
            None,
        ) {
            Ok(page) => {
                let (summary, tiles, hit_regions) = (page.summary, page.tiles, page.hit_regions);
                if summary.page_height <= 0.0 || summary.painted_tiles == 0 || summary.paint_commands == 0 {
                    eprintln!("the forked renderer produced an implausible page: {summary:?}");
                    return 1;
                }
                // Hit-test geometry must cross with the pixels: without it a
                // remotely rendered page cannot answer what is under the
                // pointer. The page has an <a>, so a link region must exist.
                if hit_regions.is_empty() {
                    eprintln!("the forked renderer shipped no hit-test geometry");
                    return 1;
                }
                println!("received {} hit regions for the page", hit_regions.len());
                memory.replace_with(tiles.iter().map(|t| {
                    let (hash, kept) = t.keep();
                    (hash, kept)
                }));
                hit_region_nodes = hit_regions.iter().map(|r| r.node_id).collect();
                println!(
                    "forked renderer rendered a {:.0}x{:.0} page: {} layers, {} tiles painted, {} paint commands",
                    summary.page_width,
                    summary.page_height,
                    summary.layer_count,
                    summary.painted_tiles,
                    summary.paint_commands
                );
                // With a rasterizer compiled in, the pixels must arrive as
                // mapped shared memory - and be ink, not zeroes: these are
                // the renderer's own pages, validated and sealed.
                if cfg!(feature = "cairo-tiles") {
                    let inked: u64 = tiles
                        .iter()
                        .map(|tile| tile.pixels().iter().filter(|&&b| b != 0).count() as u64)
                        .sum();
                    if tiles.is_empty() || inked == 0 {
                        eprintln!("no ink arrived over shared memory ({} tiles)", tiles.len());
                        return 1;
                    }
                    println!(
                        "received {} tiles over shared memory ({inked} non-zero bytes, zero-copy)",
                        tiles.len()
                    );

                    // The consumer side, end to end: convert to the
                    // compositor's `CachedTile` shape (asserting the pixels
                    // are still the mapped pages, not a copy) and present a
                    // frame through the production composite loop.
                    use gosub_render_pipeline::render::tile_composite::{composite_tiles, TileTarget};
                    let mapped_ptrs: Vec<*const u8> = tiles.iter().map(|t| t.pixels().as_ptr()).collect();
                    let cached: Vec<_> = tiles.into_iter().map(|t| t.into_cached_tile()).collect();
                    for (cached_tile, mapped_ptr) in cached.iter().zip(&mapped_ptrs) {
                        if cached_tile.data.as_ptr() != *mapped_ptr {
                            eprintln!("a tile was copied on its way into the compositor");
                            return 1;
                        }
                    }

                    const BACKGROUND: u32 = 0xFF00_00FF; // opaque blue: absent from the page
                    let (vw, vh) = (1280usize, 720usize);
                    let mut frame = vec![BACKGROUND; vw * vh];
                    let mut target = TileTarget {
                        buf: &mut frame,
                        stride: vw,
                        origin_x: 0,
                        origin_y: 0,
                        width: vw,
                        height: vh,
                    };
                    composite_tiles(&cached, 1.0, (0.0, 0.0), &mut target);
                    let presented = frame.iter().filter(|&&px| px != BACKGROUND).count();
                    if presented == 0 {
                        eprintln!("compositing the mapped tiles painted nothing over the background");
                        return 1;
                    }
                    println!("composited a {vw}x{vh} frame from the mapped tiles ({presented} pixels changed)");
                } else if !tiles.is_empty() {
                    eprintln!("received tiles without a rasterizer compiled in?");
                    return 1;
                }
                // The subresource inversion: the confined renderer cannot
                // fetch, so its <img>, its <link> stylesheet, and the
                // @font-face that stylesheet declares must all have arrived
                // here as brokered requests.
                let paths = loader.paths.lock().clone();
                for expected in ["/tile.png", "/page.css", "/face.ttf"] {
                    if !paths.iter().any(|p| p.ends_with(expected)) {
                        eprintln!("the renderer never requested {expected} (saw: {paths:?})");
                        return 1;
                    }
                }
                // The external stylesheet must have *applied*, not merely
                // loaded: its 300px margin puts the page height beyond what
                // the inline styles alone produce.
                if summary.page_height < 300.0 {
                    eprintln!(
                        "page height {:.0} does not reflect the brokered stylesheet's 300px margin",
                        summary.page_height
                    );
                    return 1;
                }
                println!(
                    "served {} brokered requests ({} paths: img, stylesheet, web font); stylesheet applied",
                    loader.served.load(std::sync::atomic::Ordering::Relaxed),
                    paths.len()
                );
            }
            Err(e) => {
                eprintln!("rendering in a forked renderer failed: {e}");
                return 1;
            }
        }

        // Incrementality: render the same page again, this time telling the
        // renderer which tiles we kept. Nothing about the page changed, so
        // every tile must come back as unchanged - no rasterization, no
        // pixels, no file descriptors. Needs a rasterizer to have produced
        // tiles in the first place.
        if cfg!(feature = "cairo-tiles") {
            use gosub_engine::fork_server::client::PageTile;
            match server.render_page(
                html,
                "http://harness.invalid/index.html",
                "fork-harness-tab",
                (1280.0, 720.0),
                &loader,
                &memory,
                None,
            ) {
                Ok(page) => {
                    let fresh = page
                        .tiles
                        .iter()
                        .filter(|t| matches!(t, PageTile::Fresh { .. }))
                        .count();
                    let reused = page.tiles.len() - fresh;
                    if reused == 0 || fresh != 0 {
                        eprintln!("re-render shipped {fresh} fresh and {reused} reused tiles; expected all reused");
                        return 1;
                    }
                    println!("re-render reused all {reused} tiles: nothing rasterized, nothing shipped");
                }
                Err(e) => {
                    eprintln!("re-render failed: {e}");
                    return 1;
                }
            }
        }

        // Hover repaint, out of process: the renderer re-parses per render and
        // has no hover state of its own, so the broker tells it which node is
        // under the pointer. With the tile memory in play, only the tiles
        // whose painted content actually changed come back - hovering the
        // <h1> (which the brokered stylesheet gives a :hover background)
        // must repaint some tiles while reusing the rest.
        if cfg!(feature = "cairo-tiles") {
            use gosub_engine::fork_server::client::PageTile;
            let mut hovered_changed = 0usize;
            let mut nodes: Vec<u64> = std::mem::take(&mut hit_region_nodes);
            nodes.sort_unstable();
            nodes.dedup();
            for node in nodes {
                let Ok(page) = server.render_page(
                    html,
                    "http://harness.invalid/index.html",
                    "fork-harness-tab",
                    (1280.0, 720.0),
                    &loader,
                    &memory,
                    Some(node),
                ) else {
                    eprintln!("hover render failed for node {node}");
                    return 1;
                };
                let fresh = page
                    .tiles
                    .iter()
                    .filter(|t| matches!(t, PageTile::Fresh { .. }))
                    .count();
                if fresh > 0 {
                    hovered_changed += 1;
                    println!(
                        "hovering node {node} repainted {fresh} of {} tiles out of process",
                        page.tiles.len()
                    );
                }
            }
            if hovered_changed == 0 {
                eprintln!("no node produced a hover repaint; :hover is not reaching the renderer");
                return 1;
            }
        }

        // The streaming property: a page whose tile count exceeds any
        // process's file-descriptor limit (RLIMIT_NOFILE is 128 in the fork
        // server and its children) must still ship every tile - possible
        // only because each hop seals/relays/maps one fd at a time.
        if cfg!(feature = "cairo-tiles") {
            let tall = r#"<html><body style="margin:0">
                <div style="height: 12000px; background: #ddd">tall</div>
            </body></html>"#;
            match server.render_page(
                tall,
                "http://harness.invalid/tall.html",
                "fork-harness-tab",
                (1280.0, 720.0),
                &loader,
                &Default::default(),
                None,
            ) {
                Ok(page) => {
                    let (summary, tiles) = (page.summary, page.tiles);
                    if tiles.len() <= 128 {
                        eprintln!(
                            "expected a tall page to stream more tiles than an fd limit could buffer, got {}",
                            tiles.len()
                        );
                        return 1;
                    }
                    println!(
                        "streamed {} tiles for a {:.0}px-tall page (past any fd limit)",
                        tiles.len(),
                        summary.page_height
                    );
                }
                Err(e) => {
                    eprintln!("tall-page streaming render failed: {e}");
                    return 1;
                }
            }
        }
        // An audit after the fork server died goes to a fresh one, as a
        // render would, rather than to the dead link.
        let Some(pid) = server.pid() else {
            eprintln!("the fork server has no pid");
            return 1;
        };
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status();
        std::thread::sleep(std::time::Duration::from_millis(200));
        match server.audit() {
            Ok(_) if server.pid().is_some_and(|new| new != pid) => {
                println!("an audit after the fork server died ran in a fresh one");
            }
            Ok(_) => {
                eprintln!(
                    "the audit answered, but from no new fork server (pid {pid} -> {:?})",
                    server.pid()
                );
                return 1;
            }
            Err(e) => {
                eprintln!("an audit after the fork server died failed: {e}");
                return 1;
            }
        }
        server.shutdown();
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// Debugging aid, not a test: render an arbitrary HTML file (argv[3], with an
/// optional base url in argv[4]) through the fork server, so a real-world page
/// that kills a forked renderer can be replayed headlessly. Subresources are
/// refused (`NoResourceLoader`), which real pages tolerate - the interesting
/// failures live in parse/style/layout/shaping/raster, not in the fetches.
fn render_file<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::fork_server::client::ForkServer;
        use gosub_engine::fork_server::protocol::ConfinementTier;

        let Some(path) = std::env::args().nth(3) else {
            eprintln!("usage: isolation-harness render-file <font-backend> <page.html> [base-url]");
            return 2;
        };
        let html = match std::fs::read_to_string(&path) {
            Ok(html) => html,
            Err(e) => {
                eprintln!("could not read {path}: {e}");
                return 2;
            }
        };
        let base_url = std::env::args()
            .nth(4)
            .unwrap_or_else(|| "http://harness.invalid/".into());

        let mut server = match ForkServer::spawn() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("could not spawn the fork server: {e}");
                return 1;
            }
        };
        println!("fork server ready, tier: {:?}", server.confinement());
        if !matches!(server.confinement(), ConfinementTier::Full) {
            eprintln!("render-file needs the Full tier");
            server.shutdown();
            return 2;
        }

        let outcome = server.render_page(
            &html,
            &base_url,
            "render-file-tab",
            (1280.0, 720.0),
            &gosub_engine::net::resource_loader::NoResourceLoader,
            &Default::default(),
            None,
        );
        server.shutdown();
        match outcome {
            Ok(page) => {
                println!(
                    "forked renderer rendered {path}: {:.0}x{:.0}, {} tiles, {} paint commands",
                    page.summary.page_width,
                    page.summary.page_height,
                    page.tiles.len(),
                    page.summary.paint_commands
                );
                0
            }
            Err(e) => {
                eprintln!("forked render of {path} failed: {e}");
                1
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// `render-file` without the fork: the same pipeline over argv[3] in *this*
/// process under the renderer lockdown, so a SIGSYS can be caught by a
/// debugger with a full backtrace (`gdb --args isolation-harness
/// render-file-locked parley page.html`).
fn render_file_locked<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::fork_server::renderer;

        let Some(path) = std::env::args().nth(3) else {
            eprintln!("usage: isolation-harness render-file-locked <font-backend> <page.html> [base-url]");
            return 2;
        };
        let html = match std::fs::read_to_string(&path) {
            Ok(html) => html,
            Err(e) => {
                eprintln!("could not read {path}: {e}");
                return 2;
            }
        };
        let base_url = std::env::args()
            .nth(4)
            .unwrap_or_else(|| "http://harness.invalid/".into());

        let mut fonts = F::default();
        let _ = fonts.families();
        match fonts.prepare_for_confinement() {
            Confinement::Full => {}
            other => {
                eprintln!("this scenario needs a fully-confinable font system, got {other:?}");
                return 2;
            }
        }
        // As in the fork server: fonts for SVG text pinned pre-lockdown, and
        // single-threaded fetches, since a confined renderer cannot create
        // threads.
        gosub_render_pipeline::common::media::SvgDecoder::pin_system_fonts();
        gosub_sandbox::preload_lazy_libraries();
        let media_store = std::sync::Arc::new(gosub_render_pipeline::common::media::MediaStore::new());
        media_store.set_synchronous_fetch(true);

        gosub_sandbox::lock_down_renderer();

        let shared: std::sync::Arc<parking_lot::Mutex<dyn FontSystem>> =
            std::sync::Arc::new(parking_lot::Mutex::new(fonts));
        let (summary, baked, _) = renderer::render_page::<TileConfig<F>>(
            renderer::PageRequest {
                html: &html,
                page_url: &base_url,
                viewport_width: 1280.0,
                viewport_height: 720.0,
                known_tiles: &Default::default(),
                hovered_node: None,
                dpr: 1.0,
                media: gosub_engine::fork_server::protocol::MediaPrefs::default(),
            },
            shared,
            media_store,
            std::sync::Arc::new(gosub_engine::net::resource_loader::NoResourceLoader),
        );
        println!(
            "rendered {path} under the renderer lockdown: {:.0}x{:.0}, {} tiles, {} paint commands",
            summary.page_width,
            summary.page_height,
            baked.len(),
            summary.paint_commands
        );
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the renderer lockdown exists only on Linux");
        2
    }
}

/// Resident renderers, driven through the pool the engine uses: one process
/// per (zone, site) shared by that site's tabs, a cross-site navigation
/// moving a tab to another process, and the last tab leaving shutting the
/// process down.
fn renderer_lifecycle<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::fork_server::client::ForkServer;
        use gosub_engine::fork_server::pool::RendererPool;
        use gosub_engine::fork_server::protocol::ConfinementTier;
        use gosub_engine::tab::TabId;
        use gosub_engine::zone::ZoneId;

        let server = match ForkServer::spawn() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("could not spawn the fork server: {e}");
                return 1;
            }
        };
        if !matches!(server.confinement(), ConfinementTier::Full) {
            eprintln!("renderer-lifecycle needs the Full tier, got {:?}", server.confinement());
            return 2;
        }
        let pool = RendererPool::new(Arc::new(parking_lot::Mutex::new(server)), None);
        let zone = ZoneId::new();
        let (tab_a, tab_b) = (TabId::new(), TabId::new());
        let loader = gosub_engine::net::resource_loader::NoResourceLoader;
        let memory = Default::default();

        let render = |site: &str, tab: TabId, html: &str| -> Result<i32, String> {
            let renderer = pool.renderer_for(zone, site, tab).map_err(|e| e.to_string())?;
            let mut renderer = renderer.lock();
            let page = renderer
                .navigate(
                    html,
                    &format!("{site}/"),
                    &tab.to_string(),
                    (1280.0, 720.0),
                    (0.0, 0.0),
                    &loader,
                    &memory,
                    None,
                )
                .map_err(|e| e.to_string())?;
            if page.summary.page_height <= 0.0 || page.summary.paint_commands == 0 {
                return Err(format!("implausible page: {:?}", page.summary));
            }
            Ok(renderer.pid())
        };

        // Two tabs, one site: one process, and it survives both renders.
        let pid_a = match render("https://one.test", tab_a, "<p>tab a, render 1</p>") {
            Ok(pid) => pid,
            Err(e) => {
                eprintln!("first render failed: {e}");
                return 1;
            }
        };
        let pid_b = match render("https://one.test", tab_b, "<p>tab b</p>") {
            Ok(pid) => pid,
            Err(e) => {
                eprintln!("second tab's render failed: {e}");
                return 1;
            }
        };
        let pid_a2 = match render("https://one.test", tab_a, "<p>tab a, render 2</p>") {
            Ok(pid) => pid,
            Err(e) => {
                eprintln!("re-render in the resident renderer failed: {e}");
                return 1;
            }
        };
        if pid_a != pid_b || pid_a != pid_a2 {
            eprintln!("same-site tabs should share one renderer: {pid_a} / {pid_b} / {pid_a2}");
            return 1;
        }
        let running = pool.snapshot();
        if running.len() != 1 || running[0].tabs != 2 {
            eprintln!("expected one renderer hosting two tabs, got {running:?}");
            return 1;
        }
        println!("two tabs on https://one.test share renderer pid {pid_a} (survived 3 renders)");

        // Tab A goes cross-site: a second process, while B keeps the first.
        let pid_other = match render("https://two.test", tab_a, "<p>tab a, elsewhere</p>") {
            Ok(pid) => pid,
            Err(e) => {
                eprintln!("cross-site render failed: {e}");
                return 1;
            }
        };
        if pid_other == pid_a {
            eprintln!("a cross-site navigation must land in a different renderer");
            return 1;
        }
        let running = pool.snapshot();
        if running.len() != 2 || running.iter().any(|r| r.tabs != 1) {
            eprintln!("expected two renderers with one tab each, got {running:?}");
            return 1;
        }
        println!("tab a moved to https://two.test: renderer pid {pid_other}; b still on {pid_b}");

        // The last tab leaving a site shuts its renderer down.
        pool.release(tab_b);
        let running = pool.snapshot();
        if running.len() != 1 || running[0].key.site != "https://two.test" {
            eprintln!("releasing the last tab should have shut https://one.test down, got {running:?}");
            return 1;
        }
        pool.release(tab_a);
        if !pool.snapshot().is_empty() {
            eprintln!(
                "releasing every tab should leave no renderer, got {:?}",
                pool.snapshot()
            );
            return 1;
        }
        println!("last tabs released: every renderer shut down");

        // A tab that returns after its renderer went away gets a new one.
        match render("https://one.test", tab_b, "<p>tab b is back</p>") {
            Ok(pid) if pid != pid_a => println!("returning tab got a fresh renderer, pid {pid}"),
            Ok(pid) => {
                eprintln!("a shut-down renderer's pid came back: {pid}");
                return 1;
            }
            Err(e) => {
                eprintln!("render after shutdown failed: {e}");
                return 1;
            }
        }

        pool.shutdown_all();
        pool.fork_server().lock().shutdown();
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// A resident renderer keeps the images a document decoded for that document only: rendering
/// it again asks the broker for nothing, while the tab's next document at the same URL, and
/// another tab's, ask for them again. What a document the tab has left loaded is let go of, and
/// so is what a closed tab's document loaded, failed loads included; the site's other tabs keep
/// theirs and the same renderer. A tab that leaves while the renderer is busy with another tab is
/// told so before its next request: if it came back meanwhile, it keeps its new page.
fn renderer_document_media<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::fork_server::client::ForkServer;
        use gosub_engine::fork_server::pool::RendererPool;
        use gosub_engine::fork_server::protocol::ConfinementTier;
        use gosub_engine::tab::TabId;
        use gosub_engine::zone::ZoneId;

        let server = match ForkServer::spawn() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("could not spawn the fork server: {e}");
                return 1;
            }
        };
        if !matches!(server.confinement(), ConfinementTier::Full) {
            eprintln!(
                "renderer-document-media needs the Full tier, got {:?}",
                server.confinement()
            );
            return 2;
        }
        let pool = RendererPool::new(Arc::new(parking_lot::Mutex::new(server)), None);
        let zone = ZoneId::new();
        let (tab_a, tab_b, tab_c, tab_d, tab_e) =
            (TabId::new(), TabId::new(), TabId::new(), TabId::new(), TabId::new());
        let loader = HarnessResourceLoader::default();
        let memory = Default::default();
        let site = "http://harness.invalid";
        let other_site = "http://other.invalid";
        let html = r#"<html><body><img src="/tile.png" width="64" height="64"></body></html>"#;
        let no_images = r#"<html><body><p>no images</p></body></html>"#;
        let broken = r#"<html><body><img src="/missing.png" width="64" height="64"></body></html>"#;
        let asked = || {
            let paths = loader.paths.lock();
            let count = |name: &str| paths.iter().filter(|p| p.ends_with(name)).count();
            (count("/tile.png"), count("/missing.png"))
        };
        let pid = || pool.snapshot().into_iter().find(|r| r.key.site == site).map(|r| r.pid);

        enum Step {
            Render(TabId, &'static str, &'static str, u64),
            Close(TabId),
            // placed in the site's renderer without rendering anything
            Open(TabId),
            // the tab moves to the other site while the second tab holds the site's renderer
            AwayWhileBusy(TabId, TabId),
            // as AwayWhileBusy, then back and rendered before anything else reaches the renderer
            AwayAndBackWhileBusy(TabId, TabId, &'static str, u64),
            // an error if the renderer no longer holds the tab's page
            Scroll(TabId),
        }
        use Step::{AwayAndBackWhileBusy, AwayWhileBusy, Close, Open, Render, Scroll};

        let navigate = |renderer: &mut gosub_engine::fork_server::client::ResidentRenderer,
                        tab: TabId,
                        at: &str,
                        page: &str,
                        document: u64|
         -> Result<(), String> {
            renderer
                .navigate_with(
                    page,
                    &format!("{at}/index.html"),
                    &tab.to_string(),
                    document,
                    (800.0, 600.0),
                    (0.0, 0.0),
                    &loader,
                    &memory,
                    None,
                    None,
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
        };

        let run = |step: &Step| -> Result<(), String> {
            match *step {
                Render(tab, at, page, document) => {
                    let renderer = pool.renderer_for(zone, at, tab).map_err(|e| e.to_string())?;
                    let mut renderer = renderer.lock();
                    navigate(&mut renderer, tab, at, page, document)
                }
                // the site's renderer is held the way `busy`'s own exchange would hold it
                AwayWhileBusy(tab, busy) => {
                    let held = pool.renderer_for(zone, site, busy).map_err(|e| e.to_string())?;
                    let _busy = held.lock();
                    pool.renderer_for(zone, other_site, tab)
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
                AwayAndBackWhileBusy(tab, busy, page, document) => {
                    let held = pool.renderer_for(zone, site, busy).map_err(|e| e.to_string())?;
                    let back = {
                        let _busy = held.lock();
                        pool.renderer_for(zone, other_site, tab).map_err(|e| e.to_string())?;
                        pool.renderer_for(zone, site, tab).map_err(|e| e.to_string())?
                    };
                    let mut renderer = back.lock();
                    navigate(&mut renderer, tab, site, page, document)
                }
                Scroll(tab) => {
                    let renderer = pool.renderer_for(zone, site, tab).map_err(|e| e.to_string())?;
                    let page = renderer
                        .lock()
                        .scroll(&tab.to_string(), (0.0, 10.0), &loader, &memory)
                        .map_err(|e| e.to_string())?;
                    if page.summary.no_page {
                        return Err("the renderer no longer holds the tab's page".into());
                    }
                    Ok(())
                }
                Close(tab) => {
                    pool.release(tab);
                    Ok(())
                }
                Open(tab) => pool
                    .renderer_for(zone, site, tab)
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
            }
        };

        // (what, step, times the image and the missing image were asked for in all)
        let steps = [
            ("first document", Render(tab_a, site, html, 1), (1, 0)),
            ("the same document again", Render(tab_a, site, html, 1), (1, 0)),
            (
                "the next document at the same URL",
                Render(tab_a, site, html, 2),
                (2, 0),
            ),
            ("another tab", Render(tab_b, site, html, 2), (3, 0)),
            // ids do not come back in the engine; one that does shows the first was let go of
            ("a document the tab has left", Render(tab_a, site, html, 1), (4, 0)),
            ("a tab with images closes", Close(tab_a), (4, 0)),
            ("another tab at the same URL", Render(tab_b, site, html, 2), (4, 0)),
            // nor do closed tabs come back; one that does shows its document was let go of
            ("the closed tab's document", Render(tab_a, site, html, 1), (5, 0)),
            ("a tab with no images", Render(tab_c, site, no_images, 1), (5, 0)),
            ("a tab with no images closes", Close(tab_c), (5, 0)),
            ("the other tab after it", Render(tab_b, site, html, 2), (5, 0)),
            ("a tab that never rendered", Open(tab_d), (5, 0)),
            ("a tab that never rendered closes", Close(tab_d), (5, 0)),
            ("the other tab after that", Render(tab_b, site, html, 2), (5, 0)),
            ("a failed load", Render(tab_e, site, broken, 1), (5, 1)),
            ("the same failed load again", Render(tab_e, site, broken, 1), (5, 1)),
            ("a tab with a failed load closes", Close(tab_e), (5, 1)),
            ("the closed tab's failed load", Render(tab_e, site, broken, 1), (5, 2)),
            // the tab leaves the site's renderer the way a closed one does
            (
                "a tab moves to another site",
                Render(tab_a, other_site, html, 1),
                (6, 2),
            ),
            ("the tab back at the first site", Render(tab_a, site, html, 1), (7, 2)),
            (
                "a tab leaves and comes back while the renderer is busy",
                AwayAndBackWhileBusy(tab_a, tab_b, html, 3),
                (8, 2),
            ),
            ("its page after that", Scroll(tab_a), (8, 2)),
            ("its document again", Render(tab_a, site, html, 3), (8, 2)),
            (
                "a tab leaves while the renderer is busy",
                AwayWhileBusy(tab_a, tab_b),
                (8, 2),
            ),
            ("the other tab after the move", Render(tab_b, site, html, 2), (8, 2)),
            ("the tab back later", Render(tab_a, site, html, 3), (9, 2)),
        ];
        let mut first_pid = None;
        for (what, step, want) in &steps {
            if let Err(e) = run(step) {
                eprintln!("{what}: failed: {e}");
                return 1;
            }
            if asked() != *want {
                eprintln!(
                    "{what}: the image and the missing image were asked for {:?} times in all, not {want:?} (asked: {:?})",
                    asked(),
                    loader.paths.lock()
                );
                return 1;
            }
            // a respawned renderer would ask again for everything, whatever it was told
            let now = pid();
            if now.is_none() || (first_pid.is_some() && now != first_pid) {
                eprintln!("{what}: the site's renderer went from {first_pid:?} to {now:?}");
                return 1;
            }
            first_pid = first_pid.or(now);
            println!("{what}: image and missing image asked for {want:?} times in all");
        }

        pool.shutdown_all();
        pool.fork_server().lock().shutdown();
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// A resident renderer retains the page and rasterizes only around the
/// viewport: a tall page's first render ships a window of tiles rather than
/// the whole page, scrolling ships what came into the window, tiles left far
/// behind are evicted, and scrolling back ships them afresh.
fn renderer_scroll_window<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::fork_server::client::{ForkServer, PageTile};
        use gosub_engine::fork_server::pool::RendererPool;
        use gosub_engine::fork_server::protocol::ConfinementTier;
        use gosub_engine::tab::TabId;
        use gosub_engine::zone::ZoneId;

        if !cfg!(feature = "cairo-tiles") {
            eprintln!("renderer-scroll-window needs a rasterizer (feature cairo-tiles)");
            return 2;
        }
        let server = match ForkServer::spawn() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("could not spawn the fork server: {e}");
                return 1;
            }
        };
        if !matches!(server.confinement(), ConfinementTier::Full) {
            eprintln!(
                "renderer-scroll-window needs the Full tier, got {:?}",
                server.confinement()
            );
            return 2;
        }
        let pool = RendererPool::new(Arc::new(parking_lot::Mutex::new(server)), None);
        let (zone, tab) = (ZoneId::new(), TabId::new());
        let loader = gosub_engine::net::resource_loader::NoResourceLoader;
        let mut memory = gosub_engine::fork_server::client::TileMemory::default();
        const PAGE: f64 = 12_000.0;
        const VP: (f64, f64) = (1280.0, 720.0);
        let tall =
            r#"<html><body style="margin:0"><div style="height: 12000px; background: #ddd">tall</div></body></html>"#;

        let renderer = match pool.renderer_for(zone, "https://tall.test", tab) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("could not get a renderer: {e}");
                return 1;
            }
        };
        let mut renderer = renderer.lock();
        let tab_name = tab.to_string();

        // First render, at the top: a window's worth of tiles, not the page's.
        let page = match renderer.navigate(
            tall,
            "https://tall.test/",
            &tab_name,
            VP,
            (0.0, 0.0),
            &loader,
            &memory,
            None,
        ) {
            Ok(page) => page,
            Err(e) => {
                eprintln!("navigate failed: {e}");
                return 1;
            }
        };
        if page.summary.page_height < PAGE {
            eprintln!("expected a {PAGE}px page, got {:?}", page.summary);
            return 1;
        }
        let first = page.tiles.len();
        let rows_on_page = (PAGE / 256.0).ceil() as usize;
        if first == 0 || first >= rows_on_page * 3 {
            eprintln!("first render should ship a viewport window, not the page: {first} tiles");
            return 1;
        }
        let max_y = page
            .tiles
            .iter()
            .map(|t| match t {
                PageTile::Fresh { header, .. } | PageTile::Reused { header, .. } => header.page_y,
            })
            .fold(0.0, f64::max);
        if max_y > 3.0 * VP.1 {
            eprintln!("first render shipped a tile at y={max_y}, far outside the window");
            return 1;
        }
        memory.replace_with(page.tiles.iter().map(PageTile::keep));
        println!("first render shipped {first} tiles for a {PAGE}px page (lowest at y={max_y})");

        // Scroll to the middle: new tiles arrive, the top ones are evicted.
        let page = match renderer.scroll(&tab_name, (0.0, 6000.0), &loader, &memory) {
            Ok(page) => page,
            Err(e) => {
                eprintln!("scroll failed: {e}");
                return 1;
            }
        };
        let fresh = page
            .tiles
            .iter()
            .filter(|t| matches!(t, PageTile::Fresh { .. }))
            .count();
        if fresh == 0 {
            eprintln!("scrolling into unrendered page must ship tiles");
            return 1;
        }
        if page.evicted.is_empty() {
            eprintln!("tiles three viewports behind must be evicted");
            return 1;
        }
        memory.apply_pass(&page.evicted, page.tiles.iter().map(PageTile::keep));
        println!("scroll to 6000: {fresh} tiles shipped, {} evicted", page.evicted.len());

        // Staying put ships nothing.
        let page = match renderer.scroll(&tab_name, (0.0, 6000.0), &loader, &memory) {
            Ok(page) => page,
            Err(e) => {
                eprintln!("repeat scroll failed: {e}");
                return 1;
            }
        };
        if !page.tiles.is_empty() || !page.evicted.is_empty() {
            eprintln!(
                "a scroll that moved nowhere shipped {} tiles and evicted {}",
                page.tiles.len(),
                page.evicted.len()
            );
            return 1;
        }

        // Back to the top: the evicted tiles come back as fresh pixels.
        let page = match renderer.scroll(&tab_name, (0.0, 0.0), &loader, &memory) {
            Ok(page) => page,
            Err(e) => {
                eprintln!("scroll back failed: {e}");
                return 1;
            }
        };
        let fresh = page
            .tiles
            .iter()
            .filter(|t| matches!(t, PageTile::Fresh { .. }))
            .count();
        if fresh == 0 {
            eprintln!("scrolling back over evicted tiles must ship them again");
            return 1;
        }
        println!(
            "scroll back to 0: {fresh} tiles re-shipped, {} evicted",
            page.evicted.len()
        );

        drop(renderer);
        pool.shutdown_all();
        pool.fork_server().lock().shutdown();
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// Hover on a retained page is a repaint, not a re-render: the renderer
/// restyles the hover chains and ships only the tiles the hovered element
/// covers - no parse, no layout - and nothing at all when the pointer stays.
fn renderer_hover<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::fork_server::client::{ForkServer, PageTile};
        use gosub_engine::fork_server::pool::RendererPool;
        use gosub_engine::fork_server::protocol::ConfinementTier;
        use gosub_engine::tab::TabId;
        use gosub_engine::zone::ZoneId;

        if !cfg!(feature = "cairo-tiles") {
            eprintln!("renderer-hover needs a rasterizer (feature cairo-tiles)");
            return 2;
        }
        let server = match ForkServer::spawn() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("could not spawn the fork server: {e}");
                return 1;
            }
        };
        if !matches!(server.confinement(), ConfinementTier::Full) {
            eprintln!("renderer-hover needs the Full tier, got {:?}", server.confinement());
            return 2;
        }
        let pool = RendererPool::new(Arc::new(parking_lot::Mutex::new(server)), None);
        let (zone, tab) = (ZoneId::new(), TabId::new());
        let loader = gosub_engine::net::resource_loader::NoResourceLoader;
        let mut memory = gosub_engine::fork_server::client::TileMemory::default();
        let html = r#"<html><head><style>
            body { margin: 0; } p { height: 300px; }
            a { display: block; width: 200px; height: 40px; background: #ddd; }
            a:hover { background: #f00; }
        </style></head><body>
            <p>above</p><a href="/x">hover me</a><p>below</p><p>more</p><p>and more</p>
        </body></html>"#;

        let renderer = match pool.renderer_for(zone, "https://hover.test", tab) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("could not get a renderer: {e}");
                return 1;
            }
        };
        let mut renderer = renderer.lock();
        let tab_name = tab.to_string();
        let page = match renderer.navigate(
            html,
            "https://hover.test/",
            &tab_name,
            (1280.0, 720.0),
            (0.0, 0.0),
            &loader,
            &memory,
            None,
        ) {
            Ok(page) => page,
            Err(e) => {
                eprintln!("navigate failed: {e}");
                return 1;
            }
        };
        let first = page.tiles.len();
        // The link is the only 40px-tall box on the page.
        let Some(link) = page.hit_regions.iter().find(|r| (r.height - 40.0).abs() < 1.0) else {
            eprintln!("no hit region for the 40px link among {:?}", page.hit_regions);
            return 1;
        };
        let link_node = link.node_id;
        memory.replace_with(page.tiles.iter().map(PageTile::keep));
        println!("page rendered: {first} tiles, link is node {link_node}");

        let hover = |renderer: &mut gosub_engine::fork_server::client::ResidentRenderer,
                     memory: &mut gosub_engine::fork_server::client::TileMemory,
                     node: Option<u64>|
         -> Result<(usize, Vec<(String, u64)>), String> {
            let page = renderer
                .hover(&tab_name, node, &loader, memory)
                .map_err(|e| e.to_string())?;
            let fresh = page
                .tiles
                .iter()
                .filter(|t| matches!(t, PageTile::Fresh { .. }))
                .count();
            let timings = page.summary.timings_us.clone();
            memory.apply_pass(&page.evicted, page.tiles.iter().map(PageTile::keep));
            Ok((fresh, timings))
        };

        // Hovering the link repaints the tiles it covers, and nothing was laid out.
        let (fresh, timings) = match hover(&mut renderer, &mut memory, Some(link_node)) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("hover failed: {e}");
                return 1;
            }
        };
        if fresh == 0 || fresh >= first {
            eprintln!("hovering the link should repaint a few tiles, got {fresh} of {first}");
            return 1;
        }
        if timings.iter().any(|(name, _)| name.starts_with("build.")) {
            eprintln!("a hover must not parse or lay out again: {timings:?}");
            return 1;
        }
        println!("hover on the link repainted {fresh} tile(s) with no layout");

        // Same node again: nothing to do.
        match hover(&mut renderer, &mut memory, Some(link_node)) {
            Ok((0, _)) => {}
            Ok((n, _)) => {
                eprintln!("hovering the same node again shipped {n} tiles");
                return 1;
            }
            Err(e) => {
                eprintln!("repeat hover failed: {e}");
                return 1;
            }
        }

        // Leaving it repaints the same tiles back.
        match hover(&mut renderer, &mut memory, None) {
            Ok((n, _)) if n > 0 => println!("leaving the link repainted {n} tile(s)"),
            Ok(_) => {
                eprintln!("leaving the link should repaint it un-hovered");
                return 1;
            }
            Err(e) => {
                eprintln!("un-hover failed: {e}");
                return 1;
            }
        }

        drop(renderer);
        pool.shutdown_all();
        pool.fork_server().lock().shutdown();
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// Input reaches a retained page where its DOM is: a click focuses a field
/// and typing paints into it without a layout; Tab moves focus and Space
/// toggles a checkbox, which lays the page out again and ships it by hash;
/// Enter submits the form as a navigation request; and the renderer scrolls
/// as before afterwards.
fn renderer_input<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::events::MouseButton;
        use gosub_engine::fork_server::client::{ForkServer, PageTile, RenderedPage, ResidentRenderer, TileMemory};
        use gosub_engine::fork_server::pool::RendererPool;
        use gosub_engine::fork_server::protocol::{ConfinementTier, Effect, HitCursor, InputEvent};
        use gosub_engine::tab::TabId;
        use gosub_engine::zone::ZoneId;

        if !cfg!(feature = "cairo-tiles") {
            eprintln!("renderer-input needs a rasterizer (feature cairo-tiles)");
            return 2;
        }
        let server = match ForkServer::spawn() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("could not spawn the fork server: {e}");
                return 1;
            }
        };
        if !matches!(server.confinement(), ConfinementTier::Full) {
            eprintln!("renderer-input needs the Full tier, got {:?}", server.confinement());
            return 2;
        }
        let pool = RendererPool::new(Arc::new(parking_lot::Mutex::new(server)), None);
        let (zone, tab) = (ZoneId::new(), TabId::new());
        let loader = gosub_engine::net::resource_loader::NoResourceLoader;
        let mut memory = TileMemory::default();
        let html = r#"<html><head><style>
            body { margin: 0; } p { height: 100px; margin: 0; }
        </style></head><body>
            <p>above</p>
            <form action="/submit" method="get">
                <p><input id="name" name="name" type="text"></p>
                <p><input id="agree" name="agree" type="checkbox"></p>
                <p><button type="submit">Go</button></p>
                <p><input id="vol" name="vol" type="range" min="0" max="100" value="50"></p>
            </form>
            <p>below</p><p>and below that</p><p>and more</p>
        </body></html>"#;

        let renderer = match pool.renderer_for(zone, "https://input.test", tab) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("could not get a renderer: {e}");
                return 1;
            }
        };
        let mut renderer = renderer.lock();
        let tab_name = tab.to_string();
        let page = match renderer.navigate(
            html,
            "https://input.test/",
            &tab_name,
            (1280.0, 720.0),
            (0.0, 0.0),
            &loader,
            &memory,
            None,
        ) {
            Ok(page) => page,
            Err(e) => {
                eprintln!("navigate failed: {e}");
                return 1;
            }
        };
        // The text field is the only editable box; the checkbox the only square one.
        let Some(field) = page.hit_regions.iter().find(|r| r.editable).cloned() else {
            eprintln!("no editable hit region among {}", page.hit_regions.len());
            return 1;
        };
        let Some(checkbox) = page
            .hit_regions
            .iter()
            .filter(|r| {
                !r.editable && r.width > 4.0 && r.width < 30.0 && (r.width - r.height).abs() <= 2.0 && r.y > field.y
            })
            .min_by(|a, b| a.y.total_cmp(&b.y))
            .cloned()
        else {
            for r in &page.hit_regions {
                eprintln!(
                    "  region node {} at ({}, {}) {}x{} editable={}",
                    r.node_id, r.x, r.y, r.width, r.height, r.editable
                );
            }
            eprintln!("no square hit region for the checkbox");
            return 1;
        };
        let first = page.tiles.len();
        memory.replace_with(page.tiles.iter().map(PageTile::keep));
        println!(
            "page rendered: {first} tiles; field at ({}, {}) {}x{}, checkbox at ({}, {})",
            field.x, field.y, field.width, field.height, checkbox.x, checkbox.y
        );

        struct Outcome {
            fresh: usize,
            laid_out: bool,
            regions: usize,
            effects: Vec<Effect>,
            no_page: bool,
        }
        let input =
            |renderer: &mut ResidentRenderer, memory: &mut TileMemory, event: InputEvent| -> Result<Outcome, String> {
                let page: RenderedPage = renderer
                    .input(&tab_name, (0.0, 0.0), event, &loader, memory)
                    .map_err(|e| e.to_string())?;
                let fresh = page
                    .tiles
                    .iter()
                    .filter(|t| matches!(t, PageTile::Fresh { .. }))
                    .count();
                let laid_out = page.summary.timings_us.iter().any(|(name, _)| name == "input.layout");
                if page
                    .summary
                    .timings_us
                    .iter()
                    .any(|(name, _)| name.starts_with("build."))
                {
                    return Err(format!(
                        "an input pass must never parse again: {:?}",
                        page.summary.timings_us
                    ));
                }
                memory.apply_pass(&page.evicted, page.tiles.iter().map(PageTile::keep));
                Ok(Outcome {
                    fresh,
                    laid_out,
                    regions: page.hit_regions.len(),
                    effects: page.effects,
                    no_page: page.summary.no_page,
                })
            };
        let centre = |r: &gosub_engine::fork_server::protocol::HitRegion| (r.x + r.width / 2.0, r.y + r.height / 2.0);

        // A click into the field focuses it: a paint-only pass, and the broker is told.
        let (fx, fy) = centre(&field);
        let out = match input(
            &mut renderer,
            &mut memory,
            InputEvent::PointerDown {
                x: fx,
                y: fy,
                button: MouseButton::Left,
            },
        ) {
            Ok(out) => out,
            Err(e) => {
                eprintln!("click into the field failed: {e}");
                return 1;
            }
        };
        let focused_editable = out.effects.iter().any(|e| {
            matches!(
                e,
                Effect::Focus {
                    focused: true,
                    editable: true,
                    bounds: Some(_)
                }
            )
        });
        let text_cursor = out.effects.iter().any(|e| {
            matches!(
                e,
                Effect::Cursor {
                    cursor: HitCursor::Text
                }
            )
        });
        if !focused_editable || !text_cursor || out.laid_out {
            eprintln!(
                "clicking the field should focus it (editable, with bounds) under a text cursor and lay nothing out; \
                 got laid_out={} effects {:?}",
                out.laid_out, out.effects
            );
            return 1;
        }
        println!("click focused the field ({} tile(s) repainted, no layout)", out.fresh);
        let _ = input(
            &mut renderer,
            &mut memory,
            InputEvent::PointerUp {
                x: fx,
                y: fy,
                button: MouseButton::Left,
            },
        );

        // Typing paints the text; the field's box does not move.
        let out = match input(&mut renderer, &mut memory, InputEvent::Text { text: "hi".into() }) {
            Ok(out) => out,
            Err(e) => {
                eprintln!("typing failed: {e}");
                return 1;
            }
        };
        if out.fresh == 0 || out.laid_out || out.fresh >= first {
            eprintln!(
                "typing should repaint the field's tiles only, got {} of {} fresh, laid_out={}",
                out.fresh, first, out.laid_out
            );
            return 1;
        }
        println!("typing repainted {} tile(s), no layout", out.fresh);

        // Tab moves focus to the checkbox, which is not editable.
        let out = match input(
            &mut renderer,
            &mut memory,
            InputEvent::KeyDown {
                key: "Tab".into(),
                modifiers: 0,
            },
        ) {
            Ok(out) => out,
            Err(e) => {
                eprintln!("Tab failed: {e}");
                return 1;
            }
        };
        if !out.effects.iter().any(|e| {
            matches!(
                e,
                Effect::Focus {
                    focused: true,
                    editable: false,
                    ..
                }
            )
        }) {
            eprintln!("Tab should move focus to the checkbox, got {:?}", out.effects);
            return 1;
        }
        println!("Tab moved focus to the checkbox");

        // Space toggles it: `:checked` may restyle, so the page is laid out again
        // and ships by hash, with fresh hit regions.
        let out = match input(
            &mut renderer,
            &mut memory,
            InputEvent::KeyDown {
                key: " ".into(),
                modifiers: 0,
            },
        ) {
            Ok(out) => out,
            Err(e) => {
                eprintln!("Space failed: {e}");
                return 1;
            }
        };
        if !out.laid_out || out.regions == 0 || out.fresh == 0 || out.fresh >= first {
            eprintln!(
                "toggling the checkbox should lay out again and reship only changed tiles; \
                 got laid_out={} regions={} fresh={} of {}",
                out.laid_out, out.regions, out.fresh, first
            );
            return 1;
        }
        println!(
            "Space toggled the checkbox: laid out again, {} of {} tiles fresh, {} hit regions",
            out.fresh, first, out.regions
        );

        // Back in the field, Enter submits the form: a navigation for the broker.
        for event in [
            InputEvent::PointerDown {
                x: fx,
                y: fy,
                button: MouseButton::Left,
            },
            InputEvent::PointerUp {
                x: fx,
                y: fy,
                button: MouseButton::Left,
            },
        ] {
            if let Err(e) = input(&mut renderer, &mut memory, event) {
                eprintln!("refocusing the field failed: {e}");
                return 1;
            }
        }
        let out = match input(
            &mut renderer,
            &mut memory,
            InputEvent::KeyDown {
                key: "Enter".into(),
                modifiers: 0,
            },
        ) {
            Ok(out) => out,
            Err(e) => {
                eprintln!("Enter failed: {e}");
                return 1;
            }
        };
        let submitted = out.effects.iter().find_map(|e| match e {
            Effect::Navigate {
                url,
                post: false,
                body: None,
                referrer_policy: None,
            } => Some(url.clone()),
            _ => None,
        });
        match submitted {
            Some(url)
                if url.starts_with("https://input.test/submit?")
                    && url.contains("name=hi")
                    && url.contains("agree=on")
                    && url.contains("vol=") =>
            {
                println!("Enter submitted the form: {url}");
            }
            other => {
                eprintln!(
                    "Enter in the field should submit the form with its values, got {other:?} in {:?}",
                    out.effects
                );
                return 1;
            }
        }

        // A drag on the slider: the press takes the pointer, the move repaints the
        // thumb without a layout, the release lets go.
        let Some(slider) = page
            .hit_regions
            .iter()
            .filter(|r| !r.editable && r.y > checkbox.y && r.height < 40.0 && r.width > 60.0)
            .min_by(|a, b| a.y.total_cmp(&b.y))
            .cloned()
        else {
            eprintln!("no hit region for the range slider");
            return 1;
        };
        let (sy, sx0, sx1) = (
            slider.y + slider.height / 2.0,
            slider.x + 8.0,
            slider.x + slider.width - 8.0,
        );
        let out = match input(
            &mut renderer,
            &mut memory,
            InputEvent::PointerDown {
                x: sx0,
                y: sy,
                button: MouseButton::Left,
            },
        ) {
            Ok(out) => out,
            Err(e) => {
                eprintln!("press on the slider failed: {e}");
                return 1;
            }
        };
        if !out
            .effects
            .iter()
            .any(|e| matches!(e, Effect::Capture { pointer: true }))
            || out.laid_out
        {
            eprintln!(
                "pressing the slider should take the pointer without a layout, got laid_out={} {:?}",
                out.laid_out, out.effects
            );
            return 1;
        }
        let out = match input(&mut renderer, &mut memory, InputEvent::PointerMove { x: sx1, y: sy }) {
            Ok(out) => out,
            Err(e) => {
                eprintln!("dragging the slider failed: {e}");
                return 1;
            }
        };
        if out.fresh == 0 || out.laid_out {
            eprintln!(
                "dragging the slider should repaint its thumb only, got fresh={} laid_out={}",
                out.fresh, out.laid_out
            );
            return 1;
        }
        let out = match input(
            &mut renderer,
            &mut memory,
            InputEvent::PointerUp {
                x: sx1,
                y: sy,
                button: MouseButton::Left,
            },
        ) {
            Ok(out) => out,
            Err(e) => {
                eprintln!("releasing the slider failed: {e}");
                return 1;
            }
        };
        if !out
            .effects
            .iter()
            .any(|e| matches!(e, Effect::Capture { pointer: false }))
        {
            eprintln!("releasing the slider should let the pointer go, got {:?}", out.effects);
            return 1;
        }
        println!("the slider drag took the pointer, repainted its thumb and let go");

        // The renderer is still itself: a scroll pass works and a tab it never saw
        // says so.
        if let Err(e) = renderer.scroll(&tab_name, (0.0, 300.0), &loader, &memory) {
            eprintln!("a scroll after input failed: {e}");
            return 1;
        }
        match renderer.input("no-such-tab", (0.0, 0.0), InputEvent::Blur, &loader, &memory) {
            Ok(page) if page.summary.no_page && page.effects.is_empty() => {}
            Ok(page) => {
                eprintln!("input for an unknown tab should answer no_page, got {:?}", page.summary);
                return 1;
            }
            Err(e) => {
                eprintln!("input for an unknown tab failed the exchange: {e}");
                return 1;
            }
        }
        if out.no_page {
            eprintln!("the page went missing");
            return 1;
        }
        println!("scroll after input works; an unknown tab answers no_page");

        drop(renderer);
        pool.shutdown_all();
        pool.fork_server().lock().shutdown();
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// The next engine event satisfying `pred`, on a clock; a failed navigation
/// meanwhile is an error. Lagging behind the broadcast is not. Not gated to
/// Linux: the cross-site cookie scenario uses it, and that compiles everywhere.
async fn next_engine_event(
    events: &mut tokio::sync::broadcast::Receiver<gosub_engine::events::EngineEvent>,
    deadline: tokio::time::Instant,
    what: &str,
    pred: impl Fn(&gosub_engine::events::EngineEvent) -> bool,
) -> Result<gosub_engine::events::EngineEvent, String> {
    use gosub_engine::events::{EngineEvent, NavigationEvent};
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(format!("timed out waiting for {what}"));
        }
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Ok(event)) if pred(&event) => return Ok(event),
            Ok(Ok(EngineEvent::Navigation {
                event: NavigationEvent::Failed { error, .. },
                ..
            })) => return Err(format!("navigation failed while waiting for {what}: {error}")),
            Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            _ => return Err(format!("event channel closed while waiting for {what}")),
        }
    }
}

/// The text of the next console line, if it comes before `deadline`.
async fn next_console_line(
    console: &mut tokio::sync::broadcast::Receiver<gosub_engine::events::ConsoleMessage>,
    deadline: tokio::time::Instant,
    what: &str,
) -> Result<String, String> {
    match tokio::time::timeout_at(deadline, console.recv()).await {
        Ok(Ok(line)) => Ok(line.text),
        Ok(Err(e)) => Err(format!("console stream: {e} while waiting for {what}")),
        Err(_) => Err(format!("timed out waiting for {what}")),
    }
}

/// Page scripts in a resident renderer, through the engine: the document's inline,
/// external and deferred scripts run where it is parsed, under the renderer's
/// confinement, and their console lines and errors come back to the embedder. Then
/// `ExecuteScript`: values, an exception, the order of the answers, and a script that
/// never ends - which is ended without the renderer or the page's globals going with it.
/// Then a tab that never draws, a script whose page is replaced under it, and a page
/// loaded with JavaScript off.
fn engine_remote_scripts<F: FontSystem + Default>() -> i32 {
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{EngineEvent, NavigationEvent, TabCommand};
        use gosub_engine::fork_server::protocol::ConfinementTier;

        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_render_pipeline::render::backend::ExternalHandle;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        if !cfg!(feature = "js") {
            eprintln!("engine-remote-scripts needs a script engine (feature js)");
            return 2;
        }
        if !cfg!(feature = "cairo-tiles") {
            eprintln!("engine-remote-scripts needs a rasterizer (feature cairo-tiles)");
            return 2;
        }
        if !matches!(F::confinement(), Confinement::Full) {
            eprintln!("engine-remote-scripts needs a Full-tier font system");
            return 2;
        }
        let page = br#"<html><head>
            <script>var seen = 1; console.log('inline', 1 + 1)</script>
            <script src="/ext.js"></script>
            <script defer src="/late.js"></script>
            <script>missing()</script>
            <script src="/gone.js"></script>
        </head><body><p>page</p>
            <script>Promise.resolve().then(() => console.log('job')); console.log('body ' + seen)</script>
            <script>console.log('last ' + new Date(0).getTime())</script>
        </body></html>"#
            .to_vec();
        let script = |text: &'static str| ("text/javascript", text.as_bytes().to_vec(), std::time::Duration::ZERO);
        let (ext, late) = (
            script("seen += 1; console.log('external')"),
            script("console.log('deferred ' + seen)"),
        );
        let html = |text: &'static str| ("text/html", text.as_bytes().to_vec(), std::time::Duration::ZERO);
        let (quiet, other) = (
            html("<html><body><script>var q = 5; console.log('quiet')</script></body></html>"),
            html("<html><body><script>var q = 50; console.log('other')</script></body></html>"),
        );
        // a host function as the job: V8 runs it before it would see a request to end
        let ended = html(
            "<html><body><script>Promise.resolve('job of an ended script').then(console.log); \
             for (;;) {}</script><script>console.log('after')</script></body></html>",
        );
        let threw = html(
            "<html><body><script>Promise.resolve().then(() => console.log('job')); missing()</script>\
             <script>Promise.resolve().then(() => { for (;;) {} }); missing()</script>\
             <script>console.log('after')</script></body></html>",
        );
        // Tall only where the noscript elements' contents are markup (the stylesheet in the
        // head) and shown (the paragraph it sizes): parsed and styled without scripting.
        let noscript = html(
            "<html><head><noscript><link rel=\"stylesheet\" href=\"/tall.css\"></noscript></head>\
             <body><noscript><p>fallback</p></noscript><script>console.log('ran')</script></body></html>",
        );
        let Ok(port) = serve_routes(vec![
            ("/", "text/html", page, std::time::Duration::ZERO),
            ("/ext.js", ext.0, ext.1, ext.2),
            ("/late.js", late.0, late.1, late.2),
            ("/quiet", quiet.0, quiet.1, quiet.2),
            ("/other", other.0, other.1, other.2),
            ("/ended", ended.0, ended.1, ended.2),
            ("/threw", threw.0, threw.1, threw.2),
            ("/noscript", noscript.0, noscript.1, noscript.2),
            (
                "/tall.css",
                "text/css",
                b"noscript p { height: 3000px }".to_vec(),
                std::time::Duration::ZERO,
            ),
        ]) else {
            eprintln!("could not start the test server");
            return 1;
        };
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async move {
            let compositor = Arc::new(DefaultCompositor::default());
            let mut engine: GosubEngine<TileConfig<F>> =
                GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::clone(&compositor));
            if let Err(e) = engine.settings().set("security.renderer_process", Setting::Bool(true)) {
                eprintln!("could not enable the renderer process: {e}");
                return 1;
            }
            let mut events = engine.subscribe_events();
            let mut console = engine.subscribe_console_events();
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            if !matches!(engine.renderer_process_tier(), Some(ConfinementTier::Full)) {
                eprintln!("the engine did not start a Full-tier renderer fork server");
                return 1;
            }
            let services = ZoneServices::default();
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let Ok(first) = zone.tab_builder().create().await else {
                eprintln!("could not create a tab");
                return 1;
            };
            let tab = &first;
            let _ = tab
                .send(TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                })
                .await;
            if tab.navigate(format!("http://127.0.0.1:{port}/")).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);

            // What scripts answer, as it comes: errors as `error: <message>`, values as
            // `value: <json>`. Console lines come on a stream of their own, as their text.
            let said = |event: &EngineEvent| match event {
                EngineEvent::JavaScriptError { message, .. } => Some(format!("error: {message}")),
                EngineEvent::ScriptResult { result, .. } => Some(format!("value: {result}")),
                _ => None,
            };
            macro_rules! next_answer {
                ($what:expr) => {
                    next_engine_event(&mut events, deadline, $what, |e| said(e).is_some())
                        .await
                        .map(|event| said(&event).unwrap_or_default())
                };
            }
            macro_rules! next_line {
                ($what:expr) => {
                    next_console_line(&mut console, deadline, $what).await
                };
            }
            // A line a script wrote before the answer that came: it is on its stream by then.
            macro_rules! line_before_answer {
                ($what:expr) => {
                    console
                        .try_recv()
                        .map(|line| line.text)
                        .map_err(|e| format!("no console line ahead of {}: {e}", $what))
                };
            }

            // The page's own scripts, run by the renderer while it parsed the page.
            match next_answer!("the page's scripts") {
                Ok(line) if line == "error: ReferenceError: missing is not defined" => {}
                other => {
                    eprintln!("the page's scripts ended with {other:?}");
                    return 1;
                }
            }
            let page_said = ["inline 2", "external", "body 2", "job", "last 0", "deferred 2"];
            for expected in page_said {
                match next_line!("the page's scripts") {
                    Ok(line) if line == expected => {}
                    Ok(line) => {
                        eprintln!("the page's scripts said {line:?} where {expected:?} was due");
                        return 1;
                    }
                    Err(e) => {
                        eprintln!("{e} ({expected:?})");
                        return 1;
                    }
                }
            }

            // Scripts sent to the page: they see its globals, and answer in order.
            macro_rules! run_script {
                ($source:expr) => {
                    run_script!(first, $source)
                };
                ($tab:expr, $source:expr) => {{
                    let source: &str = $source;
                    let sent = $tab
                        .send(TabCommand::ExecuteScript {
                            source: source.to_owned(),
                        })
                        .await;
                    if let Err(e) = sent {
                        eprintln!("could not send {source:?}: {e}");
                        return 1;
                    }
                }};
            }
            let exchanges = [
                ("seen * 21", vec!["value: 42.0"]),
                (
                    "console.log('from a command'); ({ a: [1, 'x'], b: null })",
                    vec![r#"value: {"a":[1,"x"],"b":null}"#, "from a command"],
                ),
                ("throw new Error('boom')", vec!["error: Error: boom"]),
                ("2n ** 100n", vec![r#"value: "1267650600228229401496703205376""#]),
                ("var kept = 'kept'; undefined", vec!["value: null"]),
            ];
            // the answer, then the lines the script wrote ahead of it
            for (source, expected) in &exchanges {
                run_script!(source);
                for (n, expected) in expected.iter().enumerate() {
                    let got = if n == 0 {
                        next_answer!("a script's answer")
                    } else {
                        line_before_answer!("a script's answer")
                    };
                    match got {
                        Ok(line) if line == *expected => {}
                        Ok(line) => {
                            eprintln!("{source:?} said {line:?} where {expected:?} was due");
                            return 1;
                        }
                        Err(e) => {
                            eprintln!("{e} ({source:?})");
                            return 1;
                        }
                    }
                }
            }
            for n in 0..20 {
                run_script!(&n.to_string());
            }
            for n in 0..20 {
                let expected = format!("value: {n}.0");
                match next_answer!("twenty answers") {
                    Ok(line) if line == expected => {}
                    other => {
                        eprintln!("answer {n} of twenty was {other:?}");
                        return 1;
                    }
                }
            }

            // A script that logs more than the engine's event bus holds costs console
            // lines only: an engine receiver that read nothing meanwhile lost no event.
            let mut idle = engine.subscribe_events();
            run_script!("for (let i = 0; i < 2000; i++) console.log(i); 'flooded'");
            match next_answer!("the answer of a script that floods the console") {
                Ok(line) if line == r#"value: "flooded""# => {}
                other => {
                    eprintln!("a script that floods the console answered {other:?}");
                    return 1;
                }
            }
            loop {
                match idle.try_recv() {
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => {
                        eprintln!("console output pushed {n} events off the engine's event bus");
                        return 1;
                    }
                    Err(_) => break,
                }
            }
            // what the renderer passed on of it ends with a notice that the rest was dropped
            loop {
                match line_before_answer!("the flood's answer") {
                    Ok(line) if line == "more script output of this page was dropped" => break,
                    Ok(_) => continue,
                    Err(e) => {
                        eprintln!("{e}");
                        return 1;
                    }
                }
            }
            println!("a script that flooded the console left the engine's event bus alone");

            // A script that never ends is ended by the renderer, which lives on: the
            // globals of the page are still there for the next script.
            if let Err(e) = engine.settings().set("scripting.max_run_ms", Setting::UInt(300)) {
                eprintln!("could not set the script time limit: {e}");
                return 1;
            }
            let started = std::time::Instant::now();
            run_script!("for (;;) {}");
            run_script!("Promise.resolve().then(() => { for (;;) {} }); 1");
            run_script!("kept + ' ' + seen");
            for expected in [
                "error: script execution was terminated",
                "error: script execution was terminated",
                r#"value: "kept 2""#,
            ] {
                match next_answer!("the answer after a runaway script") {
                    Ok(line) if line == expected => {}
                    other => {
                        eprintln!("after a runaway script: {other:?} where {expected:?} was due");
                        return 1;
                    }
                }
            }
            // two scripts ended at 300 ms each, not at the limit the page was loaded under
            let took = started.elapsed();
            if took >= std::time::Duration::from_millis(2500) {
                eprintln!("two runaway scripts took {took:?} to end under a 300 ms limit");
                return 1;
            }
            println!("page scripts, 24 commands and 2 runaway scripts ran in the renderer ({took:?} for the runaways)");

            // A script that threw and whose promise jobs were ended: the ending is what
            // comes back, so the page can tell it ran out of time.
            run_script!("Promise.resolve().then(() => { for (;;) {} }); missing()");
            match next_answer!("the answer of a script that threw before its runaway promise jobs") {
                Ok(line) if line == "error: script execution was terminated" => {}
                other => {
                    eprintln!("a script that threw before its runaway promise jobs: {other:?}");
                    return 1;
                }
            }

            // The promise jobs of a script that was ended never run, also not in the
            // checkpoint of a script after it: neither one that loops nor one that would
            // change the page.
            run_script!("Promise.resolve().then(() => { for (;;) {} }); for (;;) {}");
            run_script!("1 + 1");
            run_script!("seen = 0; Promise.resolve().then(() => { seen = 1 }); for (;;) {}");
            run_script!("1");
            run_script!("seen");
            for expected in [
                "error: script execution was terminated",
                "value: 2.0",
                "error: script execution was terminated",
                "value: 1.0",
                "value: 0.0",
            ] {
                match next_answer!("the answers around a script ended with promise jobs queued") {
                    Ok(line) if line == expected => {}
                    other => {
                        eprintln!("after a script ended with promise jobs queued: {other:?} where {expected:?} was due");
                        return 1;
                    }
                }
            }

            // The time limit covers a script and its promise jobs together: one that
            // spends two thirds of it leaves its jobs the last third, not a limit of
            // their own.
            if let Err(e) = engine.settings().set("scripting.max_run_ms", Setting::UInt(3000)) {
                eprintln!("could not set the script time limit: {e}");
                return 1;
            }
            let started = std::time::Instant::now();
            run_script!(
                "const t = Date.now(); while (Date.now() - t < 2000) {} \
                 Promise.resolve().then(() => { for (;;) {} }); 1"
            );
            match next_answer!("the answer of a script with runaway promise jobs") {
                Ok(line) if line == "error: script execution was terminated" => {}
                other => {
                    eprintln!("runaway promise jobs: {other:?}");
                    return 1;
                }
            }
            let took = started.elapsed();
            if took >= std::time::Duration::from_millis(4000) {
                eprintln!("a script and its promise jobs ran for {took:?} with a limit of 3 s");
                return 1;
            }
            println!("a script and its promise jobs shared one time limit ({took:?})");

            // A script's answer, then the console lines that came ahead of it.
            macro_rules! expect_said {
                ($what:expr, $answer:expr $(, $line:expr)*) => {
                    match next_answer!($what) {
                        Ok(answer) if answer == $answer => {}
                        other => {
                            eprintln!("{}: {other:?} where {:?} was due", $what, $answer);
                            return 1;
                        }
                    }
                    $(
                        match line_before_answer!($what) {
                            Ok(line) if line == $line => {}
                            other => {
                                eprintln!("{}: {other:?} where {:?} was due", $what, $line);
                                return 1;
                            }
                        }
                    )*
                };
            }
            macro_rules! finished {
                ($tab:expr) => {{
                    let id = $tab.tab_id;
                    let done = next_engine_event(&mut events, deadline, "the navigation to finish", |e| {
                        matches!(e, EngineEvent::Navigation { tab_id, event: NavigationEvent::Finished { .. } } if *tab_id == id)
                    })
                    .await;
                    if let Err(e) = done {
                        eprintln!("{e}");
                        return 1;
                    }
                }};
            }

            // A tab that never draws: the script itself has the renderer load the page,
            // and the page's own output comes ahead of the answer.
            let Ok(undrawn) = zone.tab_builder().create().await else {
                eprintln!("could not create a second tab");
                return 1;
            };
            if undrawn.navigate(format!("http://127.0.0.1:{port}/quiet")).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            finished!(undrawn);
            run_script!(undrawn, "q + 1");
            expect_said!("a script in a tab that does not draw", "value: 6.0", "quiet");

            // A script still running when its page is replaced answers with an error,
            // not with what it made of the old page; the new page takes scripts.
            if let Err(e) = engine.settings().set("scripting.max_run_ms", Setting::UInt(3000)) {
                eprintln!("could not set the script time limit: {e}");
                return 1;
            }
            run_script!(undrawn, "for (;;) {}");
            if undrawn.navigate(format!("http://127.0.0.1:{port}/other")).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            expect_said!(
                "the answer of a script whose page was replaced",
                "error: the page was replaced while the script ran"
            );
            run_script!(undrawn, "q");
            expect_said!("a script in the page that replaced it", "value: 50.0", "other");

            // A script of the parse that is ended: the checkpoint the parser has after it
            // runs none of its promise jobs.
            if let Err(e) = engine.settings().set("scripting.max_run_ms", Setting::UInt(300)) {
                eprintln!("could not set the script time limit: {e}");
                return 1;
            }
            if undrawn.navigate(format!("http://127.0.0.1:{port}/ended")).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            finished!(undrawn);
            run_script!(undrawn, "1");
            expect_said!(
                "a page whose script was ended with promise jobs queued",
                "error: script execution was terminated"
            );
            expect_said!("a page whose script was ended with promise jobs queued", "value: 1.0", "after");
            // Scripts of the parse that threw: the exception is reported, their promise jobs
            // still run, and jobs that are ended report that as well, as in the script thread.
            if undrawn.navigate(format!("http://127.0.0.1:{port}/threw")).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            finished!(undrawn);
            run_script!(undrawn, "1");
            expect_said!(
                "a page whose scripts threw before their promise jobs",
                "error: ReferenceError: missing is not defined"
            );
            expect_said!(
                "a page whose scripts threw before their promise jobs",
                "error: ReferenceError: missing is not defined"
            );
            expect_said!(
                "a page whose scripts threw before their promise jobs",
                "error: script execution was terminated"
            );
            expect_said!(
                "a page whose scripts threw before their promise jobs",
                "value: 1.0",
                "job",
                "after"
            );
            // and back, for what follows
            if let Err(e) = engine.settings().set("scripting.max_run_ms", Setting::UInt(3000)) {
                eprintln!("could not set the script time limit: {e}");
                return 1;
            }
            if undrawn.navigate(format!("http://127.0.0.1:{port}/other")).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            finished!(undrawn);
            run_script!(undrawn, "q");
            expect_said!("the page that replaced it, again", "value: 50.0", "other");

            // JavaScript off: the renderer parses without scripting (a noscript element's
            // contents are markup, here a stylesheet and the paragraph it makes tall), shows
            // what is in it and runs nothing. With it on, the same page is short and its script
            // runs. Off first: the frame that is up when the page is loaded again is the tall
            // one, so a short one is the new page's.
            for (on, expected) in [(false, "error: JavaScript is disabled"), (true, "ran")] {
                if let Err(e) = engine.settings().set("scripting.javascript_enabled", Setting::Bool(on)) {
                    eprintln!("could not switch JavaScript: {e}");
                    return 1;
                }
                if first.navigate(format!("http://127.0.0.1:{port}/noscript")).await.is_err() {
                    eprintln!("navigate failed");
                    return 1;
                }
                finished!(first);
                if !on {
                    // only once the page is drawn: its scripts, had any run, have reported
                    loop {
                        if tokio::time::Instant::now() >= deadline {
                            eprintln!("the page without scripting never became tall");
                            return 1;
                        }
                        match compositor.frame_for(first.tab_id) {
                            Some(ExternalHandle::TileCache { page_height, .. }) if page_height >= 3000.0 => break,
                            _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                        }
                    }
                    run_script!("1");
                }
                let got = if on {
                    next_line!("the page with a noscript element")
                } else {
                    next_answer!("the page with a noscript element")
                };
                match got {
                    Ok(line) if line.starts_with(expected) => {}
                    other => {
                        eprintln!("JavaScript {on}: {other:?} where {expected:?} was due");
                        return 1;
                    }
                }
                if on {
                    // the script's line comes with the render, the frame a little later
                    loop {
                        if tokio::time::Instant::now() >= deadline {
                            eprintln!("with scripting the noscript contents are text, but the page stayed tall");
                            return 1;
                        }
                        match compositor.frame_for(first.tab_id) {
                            Some(ExternalHandle::TileCache { page_height, .. }) if page_height < 3000.0 => break,
                            _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                        }
                    }
                }
            }

            // A renderer keeps the pages of three tabs. A tab that does not draw and whose
            // page it let go of is told so by its next script, and has the page back for
            // the one after: nothing else would load it again.
            let mut crowd = Vec::new();
            for _ in 0..3 {
                let Ok(tab) = zone.tab_builder().create().await else {
                    eprintln!("could not create one more tab");
                    return 1;
                };
                if tab.navigate(format!("http://127.0.0.1:{port}/quiet")).await.is_err() {
                    eprintln!("navigate failed");
                    return 1;
                }
                finished!(tab);
                run_script!(tab, "q + 1");
                expect_said!("a script in one more tab", "value: 6.0", "quiet");
                crowd.push(tab);
            }
            run_script!(undrawn, "q");
            expect_said!(
                "a script for a page the renderer let go of",
                "error: the page is no longer loaded in its renderer"
            );
            run_script!(undrawn, "q");
            expect_said!("the script after it", "value: 50.0", "other");

            // Which page goes is the one used longest ago, and a script is use: of the two
            // crowd tabs still there, the older one runs a script and outlives the newer.
            run_script!(crowd[1], "q = 7; q");
            expect_said!("a script in the older tab", "value: 7.0");
            let Ok(extra) = zone.tab_builder().create().await else {
                eprintln!("could not create one more tab");
                return 1;
            };
            if extra.navigate(format!("http://127.0.0.1:{port}/quiet")).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            finished!(extra);
            run_script!(extra, "q + 1");
            expect_said!("a script in the tab that pushed a page out", "value: 6.0", "quiet");
            run_script!(crowd[1], "q");
            expect_said!("a script in the tab that ran one last", "value: 7.0");
            drop(extra);
            drop(crowd);

            println!("a tab that does not draw, a replaced page, a page the renderer let go of and a page without JavaScript behaved");

            engine.close_zone(zone).await;
            let _ = engine.shutdown().await;
            0
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// Input through the engine to a page a resident renderer retains: the tab
/// worker forwards the press, the text and the keys, and what the renderer
/// asked for comes back as focus events and a form submission. The firehose
/// shows the passes went out of process; a page quietly handled in-process
/// would satisfy the events alone.
fn engine_remote_input<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{EngineEvent, HitTestToken, Modifiers, MouseButton, NavigationEvent, TabCommand};
        use gosub_engine::fork_server::protocol::ConfinementTier;

        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_render_pipeline::render::backend::ExternalHandle;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        if !cfg!(feature = "cairo-tiles") {
            eprintln!("engine-remote-input needs a rasterizer (feature cairo-tiles)");
            return 2;
        }
        if !matches!(F::confinement(), Confinement::Full) {
            eprintln!("engine-remote-input needs a Full-tier font system");
            return 2;
        }
        // The same page the renderer-input scenario lays out: the field sits in
        // the second 100px row, the checkbox in the third.
        let page = br#"<html><head><style>
            body { margin: 0; } p { height: 100px; margin: 0; }
        </style></head><body>
            <p>above</p>
            <form action="/submit" method="get">
                <p><input id="name" name="name" type="text"></p>
                <p><input id="agree" name="agree" type="checkbox"></p>
                <p><button type="submit">Go</button></p>
            </form>
            <p>below</p><p>and below that</p><p>and more</p>
        </body></html>"#
            .to_vec();
        let Ok(port) = serve_routes(vec![
            ("/", "text/html", page, std::time::Duration::ZERO),
            (
                "/submit?name=hi&agree=on",
                "text/html",
                b"<html><body><p>submitted</p></body></html>".to_vec(),
                std::time::Duration::ZERO,
            ),
        ]) else {
            eprintln!("could not start the test server");
            return 1;
        };
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async move {
            let compositor = Arc::new(DefaultCompositor::default());
            let mut engine: GosubEngine<TileConfig<F>> =
                GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::clone(&compositor));
            if let Err(e) = engine.settings().set("security.renderer_process", Setting::Bool(true)) {
                eprintln!("could not enable the renderer process: {e}");
                return 1;
            }
            let mut events = engine.subscribe_events();
            let mut firehose = gosub_engine::telemetry::subscribe();
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            if !matches!(engine.renderer_process_tier(), Some(ConfinementTier::Full)) {
                eprintln!("the engine did not start a Full-tier renderer fork server");
                return 1;
            }
            let services = ZoneServices::default();
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let Ok(tab) = zone.tab_builder().create().await else {
                eprintln!("could not create a tab");
                return 1;
            };
            let _ = tab
                .send(TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                })
                .await;
            if tab.navigate(format!("http://127.0.0.1:{port}/")).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            let finished = |e: &EngineEvent| {
                matches!(
                    e,
                    EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    }
                )
            };
            if let Err(e) = next_engine_event(&mut events, deadline, "the page to load", finished).await {
                eprintln!("{e}");
                return 1;
            }
            // The frame must come from the renderer: tiles over shared memory.
            loop {
                if tokio::time::Instant::now() >= deadline {
                    eprintln!("timed out waiting for a remotely rendered frame");
                    return 1;
                }
                match compositor.frame_for(tab.tab_id) {
                    Some(ExternalHandle::TileCache { tiles, .. }) if !tiles.is_empty() => break,
                    _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                }
            }
            // Where the field is, through the hit regions the renderer shipped.
            let (fx, fy) = (79.0f32, 112.0f32);
            let _ = tab
                .send(TabCommand::QueryHitTest {
                    x: fx,
                    y: fy,
                    token: HitTestToken(7),
                })
                .await;
            match next_engine_event(&mut events, deadline, "the hit test", |e| {
                matches!(
                    e,
                    EngineEvent::HitTestResult {
                        token: HitTestToken(7),
                        ..
                    }
                )
            })
            .await
            {
                Ok(EngineEvent::HitTestResult { hit, .. }) if hit.is_editable => {}
                Ok(other) => {
                    eprintln!("the point ({fx}, {fy}) should be the editable field, got {other:?}");
                    return 1;
                }
                Err(e) => {
                    eprintln!("{e}");
                    return 1;
                }
            }

            // A press in the field: focus comes back from the renderer.
            let _ = tab.send(TabCommand::MouseMove { x: fx, y: fy }).await;
            let _ = tab
                .send(TabCommand::MouseDown {
                    x: fx,
                    y: fy,
                    button: MouseButton::Left,
                })
                .await;
            let _ = tab
                .send(TabCommand::MouseUp {
                    x: fx,
                    y: fy,
                    button: MouseButton::Left,
                })
                .await;
            if let Err(e) = next_engine_event(&mut events, deadline, "focus on the field", |e| {
                matches!(
                    e,
                    EngineEvent::FocusChanged {
                        focused: true,
                        editable: true,
                        ..
                    }
                )
            })
            .await
            {
                eprintln!("{e}");
                return 1;
            }
            println!("the press focused the field out of process");

            // Type, then Tab to the checkbox and Space to tick it.
            let _ = tab.send(TabCommand::TextInput { text: "hi".into() }).await;
            let key = |key: &str| TabCommand::KeyDown {
                key: key.to_string(),
                code: String::new(),
                modifiers: Modifiers::empty(),
            };
            let _ = tab.send(key("Tab")).await;
            if let Err(e) = next_engine_event(&mut events, deadline, "focus on the checkbox", |e| {
                matches!(
                    e,
                    EngineEvent::FocusChanged {
                        focused: true,
                        editable: false,
                        ..
                    }
                )
            })
            .await
            {
                eprintln!("{e}");
                return 1;
            }
            println!("Tab moved focus to the checkbox");
            let _ = tab.send(key(" ")).await;

            // Back in the field, Enter submits: the renderer asks, the broker navigates.
            let _ = tab
                .send(TabCommand::MouseDown {
                    x: fx,
                    y: fy,
                    button: MouseButton::Left,
                })
                .await;
            let _ = tab
                .send(TabCommand::MouseUp {
                    x: fx,
                    y: fy,
                    button: MouseButton::Left,
                })
                .await;
            let _ = tab.send(key("Enter")).await;
            match next_engine_event(&mut events, deadline, "the form submission", finished).await {
                Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Finished { url, .. },
                    ..
                }) if url.as_str().ends_with("/submit?name=hi&agree=on") => {
                    println!("Enter submitted the form: {url}");
                }
                Ok(other) => {
                    eprintln!("expected the submission to finish, got {other:?}");
                    return 1;
                }
                Err(e) => {
                    eprintln!("{e}");
                    return 1;
                }
            }

            // The proof it went out of process: input passes on the firehose.
            let mut input_passes = 0usize;
            while let Ok(event) = firehose.try_recv() {
                if event.kind == "remote.input" {
                    input_passes += 1;
                }
            }
            if input_passes < 5 {
                eprintln!("expected at least 5 remote.input passes on the firehose, saw {input_passes}");
                return 1;
            }
            println!("{input_passes} input passes went to the resident renderer");

            engine.close_zone(zone).await;
            let _ = engine.shutdown().await;
            0
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// Every control through the engine, on a page a resident renderer retains,
/// proved by one submission at the end: text typed as a burst, a toggled
/// checkbox, a select changed closed and opened for the wheel, a date from
/// the picker round trip, a slider dragged through the broker. Scroll keys
/// with nothing focused scroll here and go nowhere. Each phase counts the
/// `remote.input` passes on the firehose.
fn engine_remote_controls<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{
            EngineEvent, HitTestToken, Modifiers, MouseButton, NavigationEvent, PickerKind, TabCommand,
        };
        use gosub_engine::fork_server::protocol::ConfinementTier;

        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_render_pipeline::render::backend::ExternalHandle;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        if !cfg!(feature = "cairo-tiles") {
            eprintln!("engine-remote-controls needs a rasterizer (feature cairo-tiles)");
            return 2;
        }
        if !matches!(F::confinement(), Confinement::Full) {
            eprintln!("engine-remote-controls needs a Full-tier font system");
            return 2;
        }
        // One control per 100px row, in tab order: field, checkbox, select, date, range, button.
        let page = br#"<html><head><style>
            body { margin: 0; } p { height: 100px; margin: 0; }
        </style></head><body>
            <p>above</p>
            <form action="/submit" method="get">
                <p><input id="name" name="name" type="text"></p>
                <p><input id="agree" name="agree" type="checkbox"></p>
                <p><select name="sel"><option value="a">alpha</option><option value="b">beta</option><option value="c">gamma</option></select></p>
                <p><input name="when" type="date"></p>
                <p><input name="vol" type="range" min="0" max="100" value="50"></p>
                <p><button type="submit">Go</button></p>
            </form>
            <p>below</p><p>and below that</p><p>and more</p><p>still more</p><p>and the last</p>
        </body></html>"#
            .to_vec();
        let Ok(port) = serve_routes(vec![
            ("/", "text/html", page, std::time::Duration::ZERO),
            (
                "/submit*",
                "text/html",
                b"<html><body><p>submitted</p></body></html>".to_vec(),
                std::time::Duration::ZERO,
            ),
        ]) else {
            eprintln!("could not start the test server");
            return 1;
        };
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async move {
            let compositor = Arc::new(DefaultCompositor::default());
            let mut engine: GosubEngine<TileConfig<F>> =
                GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::clone(&compositor));
            if let Err(e) = engine.settings().set("security.renderer_process", Setting::Bool(true)) {
                eprintln!("could not enable the renderer process: {e}");
                return 1;
            }
            let mut events = engine.subscribe_events();
            let mut firehose = gosub_engine::telemetry::subscribe();
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            if !matches!(engine.renderer_process_tier(), Some(ConfinementTier::Full)) {
                eprintln!("the engine did not start a Full-tier renderer fork server");
                return 1;
            }
            let services = ZoneServices::default();
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let Ok(tab) = zone.tab_builder().create().await else {
                eprintln!("could not create a tab");
                return 1;
            };
            let _ = tab
                .send(TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                })
                .await;
            if tab.navigate(format!("http://127.0.0.1:{port}/")).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
            let finished = |e: &EngineEvent| {
                matches!(
                    e,
                    EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    }
                )
            };
            if let Err(e) = next_engine_event(&mut events, deadline, "the page to load", finished).await {
                eprintln!("{e}");
                return 1;
            }
            // A frame from the renderer, and where the viewport is.
            let frame_scroll = |compositor: &DefaultCompositor| -> Option<f32> {
                match compositor.frame_for(tab.tab_id) {
                    Some(ExternalHandle::TileCache { tiles, scroll_y, .. }) if !tiles.is_empty() => Some(scroll_y),
                    _ => None,
                }
            };
            loop {
                if tokio::time::Instant::now() >= deadline {
                    eprintln!("timed out waiting for a remotely rendered frame");
                    return 1;
                }
                if frame_scroll(&compositor).is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }

            // The firehose, drained per phase: how many input passes each took and
            // how long the exchanges ran.
            let mut exchanges: Vec<u64> = Vec::new();
            let drain = |firehose: &mut tokio::sync::broadcast::Receiver<Arc<gosub_engine::telemetry::Event>>,
                             exchanges: &mut Vec<u64>|
             -> usize {
                let mut passes = 0;
                loop {
                    match firehose.try_recv() {
                        Ok(event) => {
                            if event.kind == "remote.input" {
                                passes += 1;
                                if let Some(us) = event.data["exchange_us"].as_u64() {
                                    exchanges.push(us);
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
                passes
            };
            // Wait until at least `n` input passes landed since the last drain.
            let settle = |firehose: &mut tokio::sync::broadcast::Receiver<Arc<gosub_engine::telemetry::Event>>,
                          exchanges: &mut Vec<u64>,
                          n: usize,
                          what: &str|
             -> Result<usize, String> {
                let mut seen = 0;
                let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while seen < n {
                    seen += drain(firehose, exchanges);
                    if seen >= n {
                        break;
                    }
                    if std::time::Instant::now() >= until {
                        return Err(format!("only {seen} of {n} input passes landed for {what}"));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Ok(seen)
            };
            let _ = drain(&mut firehose, &mut exchanges);
            let key = |key: &str| TabCommand::KeyDown {
                key: key.to_string(),
                code: String::new(),
                modifiers: Modifiers::empty(),
            };
            let press = |x: f32, y: f32| {
                [
                    TabCommand::MouseMove { x, y },
                    TabCommand::MouseDown {
                        x,
                        y,
                        button: MouseButton::Left,
                    },
                    TabCommand::MouseUp {
                        x,
                        y,
                        button: MouseButton::Left,
                    },
                ]
            };
            let focus_change = |editable: bool| {
                move |e: &EngineEvent| {
                    matches!(e, EngineEvent::FocusChanged { focused: true, editable: ed, .. } if *ed == editable)
                }
            };

            // Phase 1: nothing focused, ArrowDown scrolls the page here and sends nothing.
            let _ = tab.send(key("ArrowDown")).await;
            let moved = loop {
                if tokio::time::Instant::now() >= deadline {
                    break false;
                }
                if frame_scroll(&compositor).is_some_and(|y| y > 0.0) {
                    break true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            };
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let passes = drain(&mut firehose, &mut exchanges);
            if !moved || passes != 0 {
                eprintln!("ArrowDown with nothing focused should scroll here: moved={moved}, {passes} input pass(es)");
                return 1;
            }
            let _ = tab.send(key("Home")).await;
            loop {
                if tokio::time::Instant::now() >= deadline {
                    eprintln!("timed out scrolling back to the top");
                    return 1;
                }
                if frame_scroll(&compositor).is_some_and(|y| y == 0.0) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let _ = drain(&mut firehose, &mut exchanges);
            println!("scroll keys with nothing focused scroll locally");

            // Phase 2: the field, a burst of text, then a key it owns.
            let (fx, fy) = (79.0f32, 112.0f32);
            let _ = tab
                .send(TabCommand::QueryHitTest {
                    x: fx,
                    y: fy,
                    token: HitTestToken(1),
                })
                .await;
            match next_engine_event(&mut events, deadline, "the field's hit test", |e| {
                matches!(e, EngineEvent::HitTestResult { token: HitTestToken(1), .. })
            })
            .await
            {
                Ok(EngineEvent::HitTestResult { hit, .. }) if hit.is_editable => {}
                other => {
                    eprintln!("the point ({fx}, {fy}) should be the editable field, got {other:?}");
                    return 1;
                }
            }
            for command in press(fx, fy) {
                let _ = tab.send(command).await;
            }
            if let Err(e) = next_engine_event(&mut events, deadline, "focus on the field", focus_change(true)).await {
                eprintln!("{e}");
                return 1;
            }
            let _ = drain(&mut firehose, &mut exchanges);
            for text in ["a", "b", "c"] {
                let _ = tab.send(TabCommand::TextInput { text: text.into() }).await;
            }
            let passes = match settle(&mut firehose, &mut exchanges, 3, "the text burst") {
                Ok(n) => n,
                Err(e) => {
                    eprintln!("{e}");
                    return 1;
                }
            };
            if passes > 3 {
                eprintln!("three text events took {passes} passes");
                return 1;
            }
            let _ = tab.send(key("ArrowDown")).await;
            if let Err(e) = settle(&mut firehose, &mut exchanges, 1, "ArrowDown in the field") {
                eprintln!("{e}");
                return 1;
            }
            if frame_scroll(&compositor).is_some_and(|y| y != 0.0) {
                eprintln!("ArrowDown in a focused field must not scroll the page");
                return 1;
            }
            println!("the text burst took {passes} pass(es); ArrowDown went to the field");

            // Phase 3: Tab to the checkbox, Space toggles it.
            let _ = tab.send(key("Tab")).await;
            if let Err(e) = next_engine_event(&mut events, deadline, "focus on the checkbox", focus_change(false)).await
            {
                eprintln!("{e}");
                return 1;
            }
            let _ = tab.send(key(" ")).await;
            if let Err(e) = settle(&mut firehose, &mut exchanges, 2, "Tab and Space") {
                eprintln!("{e}");
                return 1;
            }

            // Phase 4: the select. Closed, ArrowDown picks the next option; Enter opens
            // the dropdown, which then holds the pointer, so a wheel notch goes to it and
            // the page does not scroll; Escape closes it.
            let _ = tab.send(key("Tab")).await;
            if let Err(e) = next_engine_event(&mut events, deadline, "focus on the select", focus_change(false)).await {
                eprintln!("{e}");
                return 1;
            }
            let _ = tab.send(key("ArrowDown")).await;
            let _ = tab.send(key("Enter")).await;
            if let Err(e) = settle(&mut firehose, &mut exchanges, 3, "Tab, ArrowDown and Enter on the select") {
                eprintln!("{e}");
                return 1;
            }
            // The capture flag lands with the pass; give the worker a tick to apply it.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let _ = tab
                .send(TabCommand::MouseScroll {
                    delta_x: 0.0,
                    delta_y: 120.0,
                    precise: false,
                })
                .await;
            if let Err(e) = settle(&mut firehose, &mut exchanges, 1, "the wheel over the open dropdown") {
                eprintln!("{e}");
                return 1;
            }
            if frame_scroll(&compositor).is_some_and(|y| y != 0.0) {
                eprintln!("a wheel notch over an open dropdown must not scroll the page");
                return 1;
            }
            let _ = tab.send(key("Escape")).await;
            if let Err(e) = settle(&mut firehose, &mut exchanges, 1, "Escape on the dropdown") {
                eprintln!("{e}");
                return 1;
            }
            println!("the select took ArrowDown closed and the wheel open");

            // Phase 5: the date picker round trip.
            let _ = tab.send(key("Tab")).await;
            if let Err(e) = next_engine_event(&mut events, deadline, "focus on the date field", |e| {
                matches!(e, EngineEvent::FocusChanged { focused: true, .. })
            })
            .await
            {
                eprintln!("{e}");
                return 1;
            }
            let _ = tab.send(key("Enter")).await;
            match next_engine_event(&mut events, deadline, "the picker request", |e| {
                matches!(e, EngineEvent::PickerRequested { .. })
            })
            .await
            {
                Ok(EngineEvent::PickerRequested {
                    kind: PickerKind::Date,
                    x,
                    y,
                    width,
                    height,
                    ..
                }) if x >= 0.0 && y >= 0.0 && x + width <= 1280.0 && y + height <= 720.0 && width > 0.0 => {
                    println!("the date field asked for a picker at ({x}, {y}) {width}x{height}");
                }
                other => {
                    eprintln!("expected a date picker inside the viewport, got {other:?}");
                    return 1;
                }
            }
            let _ = tab
                .send(TabCommand::PickerChanged {
                    value: "2026-10-04".into(),
                })
                .await;
            let _ = tab.send(TabCommand::PickerClosed).await;
            if let Err(e) = settle(&mut firehose, &mut exchanges, 2, "the picker answer") {
                eprintln!("{e}");
                return 1;
            }

            // Phase 6: the slider, dragged through the broker: the press takes the
            // pointer, the moves go out without waiting, the release lets go.
            let (sx, sy) = (12.0f32, 512.0f32);
            let _ = tab.send(TabCommand::MouseMove { x: sx, y: sy }).await;
            let _ = tab
                .send(TabCommand::MouseDown {
                    x: sx,
                    y: sy,
                    button: MouseButton::Left,
                })
                .await;
            if let Err(e) = settle(&mut firehose, &mut exchanges, 1, "the press on the slider") {
                eprintln!("{e}");
                return 1;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let _ = drain(&mut firehose, &mut exchanges);
            for x in [40.0f32, 70.0, 100.0, 120.0] {
                let _ = tab.send(TabCommand::MouseMove { x, y: sy }).await;
            }
            let _ = tab
                .send(TabCommand::MouseUp {
                    x: 120.0,
                    y: sy,
                    button: MouseButton::Left,
                })
                .await;
            let passes = match settle(&mut firehose, &mut exchanges, 2, "the slider drag") {
                Ok(n) => n,
                Err(e) => {
                    eprintln!("{e}");
                    return 1;
                }
            };
            if passes > 5 {
                eprintln!("four moves and a release took {passes} passes");
                return 1;
            }
            println!("the slider drag took {passes} pass(es) for four moves and a release");

            // Phase 7: back in the field, Enter submits everything.
            for command in press(fx, fy) {
                let _ = tab.send(command).await;
            }
            if let Err(e) = next_engine_event(&mut events, deadline, "focus back on the field", focus_change(true)).await {
                eprintln!("{e}");
                return 1;
            }
            let _ = tab.send(key("Enter")).await;
            let url = match next_engine_event(&mut events, deadline, "the form submission", finished).await {
                Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Finished { url, .. },
                    ..
                }) => url,
                other => {
                    eprintln!("expected the submission to finish, got {other:?}");
                    return 1;
                }
            };
            let query = url.query().unwrap_or("");
            let has = |pair: &str| query.split('&').any(|p| p == pair);
            let vol: Option<u32> = query
                .split('&')
                .find_map(|p| p.strip_prefix("vol="))
                .and_then(|v| v.parse().ok());
            if !(url.path() == "/submit"
                && has("name=abc")
                && has("agree=on")
                && has("sel=b")
                && has("when=2026-10-04")
                && vol.is_some_and(|v| v != 50))
            {
                eprintln!("the submission should carry every control's value, got {url}");
                return 1;
            }
            println!("Enter submitted every control: {url}");

            exchanges.sort_unstable();
            if let Some(&median) = exchanges.get(exchanges.len() / 2) {
                println!(
                    "{} input passes, exchange median {median} us, max {} us",
                    exchanges.len(),
                    exchanges.last().copied().unwrap_or(0)
                );
            }
            engine.close_zone(zone).await;
            let _ = engine.shutdown().await;
            0
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// Two tabs on the same page in one resident renderer, each under its own media: one as
/// printed in the dark scheme at an emulated 2.5 device pixel ratio, one on the screen in the
/// light one at the host's. Then the overrides change on the pages the renderer retains: each
/// is styled again there, by a resize pass at the size it has, without a navigation.
fn engine_remote_media<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{EngineEvent, HitTestToken, NavigationEvent, TabCommand};
        use gosub_engine::fork_server::protocol::ConfinementTier;

        use gosub_engine::tab::{ColorScheme, MediaOverrides, MediaType, TabHandle};
        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_render_pipeline::render::backend::ExternalHandle;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        if !cfg!(feature = "cairo-tiles") {
            eprintln!("engine-remote-media needs a rasterizer (feature cairo-tiles)");
            return 2;
        }
        if !matches!(F::confinement(), Confinement::Full) {
            eprintln!("engine-remote-media needs a Full-tier font system");
            return 2;
        }
        // Two rows, each showing one of two links: the hit test says which one is shown.
        let page = br#"<html><head><style>
                body { margin: 0 } a { display: block; height: 40px }
                #print, #dark, #hi { display: none }
                @media print { #screen { display: none } #print { display: block } }
                @media (prefers-color-scheme: dark) { #light { display: none } #dark { display: block } }
                @media (min-resolution: 2.5dppx) { #lo { display: none } #hi { display: block } }
            </style></head><body>
                <div><a id="screen" href="/screen">s</a><a id="print" href="/print">p</a></div>
                <div><a id="light" href="/light">l</a><a id="dark" href="/dark">d</a></div>
                <div><a id="lo" href="/lo">l</a><a id="hi" href="/hi">h</a></div>
            </body></html>"#
            .to_vec();
        let Ok(port) = serve_routes(vec![("/", "text/html", page, std::time::Duration::ZERO)]) else {
            eprintln!("could not start the test server");
            return 1;
        };
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async move {
            let compositor = Arc::new(DefaultCompositor::default());
            let mut engine: GosubEngine<TileConfig<F>> =
                GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::clone(&compositor));
            if let Err(e) = engine.settings().set("security.renderer_process", Setting::Bool(true)) {
                eprintln!("could not enable the renderer process: {e}");
                return 1;
            }
            let mut events = engine.subscribe_events();
            let mut firehose = gosub_engine::telemetry::subscribe();
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            if !matches!(engine.renderer_process_tier(), Some(ConfinementTier::Full)) {
                eprintln!("the engine did not start a Full-tier renderer fork server");
                return 1;
            }
            let services = ZoneServices::default();
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let url = format!("http://127.0.0.1:{port}/");
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
            let mut tabs = Vec::new();
            for (overrides, dpr) in [
                (MediaOverrides::default(), None),
                (
                    MediaOverrides {
                        media_type: Some(MediaType::Print),
                        color_scheme: Some(ColorScheme::Dark),
                        ..MediaOverrides::default()
                    },
                    Some(2.5),
                ),
            ] {
                let Ok(tab) = zone.tab_builder().create().await else {
                    eprintln!("could not create a tab");
                    return 1;
                };
                let _ = tab
                    .send(TabCommand::SetViewport {
                        x: 0,
                        y: 0,
                        width: 800,
                        height: 600,
                    })
                    .await;
                let _ = tab.send(TabCommand::SetMediaOverrides { overrides }).await;
                let _ = tab.send(TabCommand::SetDevicePixelRatio { dpr }).await;
                if tab.navigate(url.clone()).await.is_err() {
                    eprintln!("navigate failed");
                    return 1;
                }
                let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;
                let tab_id = tab.tab_id;
                let finished = move |e: &EngineEvent| {
                    matches!(
                        e,
                        EngineEvent::Navigation {
                            event: NavigationEvent::Finished { .. },
                            tab_id: t,
                            ..
                        } if *t == tab_id
                    )
                };
                if let Err(e) = next_engine_event(&mut events, deadline, "the page to load", finished).await {
                    eprintln!("{e}");
                    return 1;
                }
                // The frame must come from the renderer: tiles over shared memory.
                loop {
                    if tokio::time::Instant::now() >= deadline {
                        eprintln!("timed out waiting for a remotely rendered frame");
                        return 1;
                    }
                    match compositor.frame_for(tab.tab_id) {
                        Some(ExternalHandle::TileCache { tiles, .. }) if !tiles.is_empty() => break,
                        _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                    }
                }
                tabs.push(tab);
            }

            // The links the rows of `tab` show, asked until they are `want`.
            let mut token = 0;
            let mut rows = async |tab: &TabHandle, want: [&str; 3]| -> Result<(), String> {
                let want = want.map(|path| format!("{url}{path}"));
                let mut seen = Vec::new();
                for _ in 0..100 {
                    seen.clear();
                    for y in [20.0, 60.0, 100.0] {
                        token += 1;
                        let _ = tab
                            .send(TabCommand::QueryHitTest {
                                x: 5.0,
                                y,
                                token: HitTestToken(token),
                            })
                            .await;
                        let asked = HitTestToken(token);
                        let tab_id = tab.tab_id;
                        match next_engine_event(&mut events, deadline, "a hit test", |e| {
                            matches!(e, EngineEvent::HitTestResult { tab_id: t, token, .. } if *t == tab_id && *token == asked)
                        })
                        .await?
                        {
                            EngineEvent::HitTestResult { hit, .. } => seen.push(hit.link_url.unwrap_or_default()),
                            other => return Err(format!("expected a hit test result, got {other:?}")),
                        }
                    }
                    if seen == want {
                        return Ok(());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(format!("expected {want:?}, the rows show {seen:?}"))
            };
            let (plain, emulated) = (&tabs[0], &tabs[1]);
            for (tab, want, what) in [
                (plain, ["screen", "light", "lo"], "the plain tab"),
                (emulated, ["print", "dark", "hi"], "the emulated tab"),
            ] {
                if let Err(e) = rows(tab, want).await {
                    eprintln!("{what}: {e}");
                    return 1;
                }
            }
            println!("one renderer, two tabs, each in its own media");

            while firehose.try_recv().is_ok() {}
            let _ = plain
                .send(TabCommand::SetMediaOverrides {
                    overrides: MediaOverrides {
                        color_scheme: Some(ColorScheme::Dark),
                        ..MediaOverrides::default()
                    },
                })
                .await;
            let _ = plain.send(TabCommand::SetDevicePixelRatio { dpr: Some(2.5) }).await;
            let _ = emulated
                .send(TabCommand::SetMediaOverrides {
                    overrides: MediaOverrides::default(),
                })
                .await;
            let _ = emulated.send(TabCommand::SetDevicePixelRatio { dpr: None }).await;
            for (tab, want, what) in [
                (plain, ["screen", "dark", "hi"], "the plain tab, now dark at 2.5"),
                (emulated, ["screen", "light", "lo"], "the emulated tab, cleared"),
            ] {
                if let Err(e) = rows(tab, want).await {
                    eprintln!("{what}: {e}");
                    return 1;
                }
            }
            let mut resizes = 0;
            loop {
                match firehose.try_recv() {
                    Ok(event) if event.kind == "remote.resize" => resizes += 1,
                    Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            if resizes < 2 {
                eprintln!("the retained pages should have been styled again by resize passes, saw {resizes}");
                return 1;
            }
            println!("new overrides restyled both retained pages ({resizes} resize passes)");
            if let Err(e) = engine
                .settings()
                .set("renderer.prefers_color_scheme", Setting::String("dark".into()))
            {
                eprintln!("could not set the colour scheme: {e}");
                return 1;
            }
            if let Err(e) = rows(emulated, ["screen", "dark", "lo"]).await {
                eprintln!("the emulated tab, under the user's dark setting: {e}");
                return 1;
            }
            println!("the user's setting restyled a retained page");
            engine.close_zone(zone).await;
            let _ = engine.shutdown().await;
            0
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// A page a resident renderer retains, scrolled far down, that printing makes shorter than the
/// offset: the tab moves the offset onto the page, its history says so, and the next frames
/// hold the page's tiles there.
fn engine_remote_scroll_clamp<F: FontSystem + Default>() -> i32 {
    remote_scroll_clamp::<F>(false)
}

/// The same for a page the renderer let go of first (three more tabs on the site push it past
/// the retention cap): printing renders it again in full, and that render comes back shorter.
fn engine_remote_scroll_clamp_lost<F: FontSystem + Default>() -> i32 {
    remote_scroll_clamp::<F>(true)
}

fn remote_scroll_clamp<F: FontSystem + Default>(lost: bool) -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{EngineEvent, NavigationEvent, TabCommand};
        use gosub_engine::fork_server::protocol::ConfinementTier;

        use gosub_engine::tab::{MediaOverrides, MediaType};
        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_render_pipeline::render::backend::ExternalHandle;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        if !cfg!(feature = "cairo-tiles") {
            eprintln!("engine-remote-scroll-clamp needs a rasterizer (feature cairo-tiles)");
            return 2;
        }
        if !matches!(F::confinement(), Confinement::Full) {
            eprintln!("engine-remote-scroll-clamp needs a Full-tier font system");
            return 2;
        }
        let page = br#"<html><head><style>
                body { margin: 0 } #block { height: 5000px; background: #36c }
                @media print { #block { height: 100px } }
            </style></head><body><div id="block"></div></body></html>"#
            .to_vec();
        let Ok(port) = serve_routes(vec![("/", "text/html", page, std::time::Duration::ZERO)]) else {
            eprintln!("could not start the test server");
            return 1;
        };
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async move {
            let compositor = Arc::new(DefaultCompositor::default());
            let mut engine: GosubEngine<TileConfig<F>> =
                GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::clone(&compositor));
            if let Err(e) = engine.settings().set("security.renderer_process", Setting::Bool(true)) {
                eprintln!("could not enable the renderer process: {e}");
                return 1;
            }
            let mut events = engine.subscribe_events();
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            if !matches!(engine.renderer_process_tier(), Some(ConfinementTier::Full)) {
                eprintln!("the engine did not start a Full-tier renderer fork server");
                return 1;
            }
            let services = ZoneServices::default();
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let url = format!("http://127.0.0.1:{port}/");
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            let Ok(tab) = zone.tab_builder().create().await else {
                eprintln!("could not create a tab");
                return 1;
            };
            let _ = tab
                .send(TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 600,
                })
                .await;
            if tab.navigate(url.clone()).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;
            let tab_id = tab.tab_id;
            let finished = move |e: &EngineEvent| {
                matches!(
                    e,
                    EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        tab_id: t,
                        ..
                    } if *t == tab_id
                )
            };
            if let Err(e) = next_engine_event(&mut events, deadline, "the page to load", finished).await {
                eprintln!("{e}");
                return 1;
            }

            // Wait until the frame is at `want` with tiles under the viewport's top, from the
            // screen layout taller than the 600px viewport when `tall`, else from the print
            // layout that fits in it, and the tab's history holds the same offset.
            let shown_at = async |want: i32, tall: bool| -> Result<(), String> {
                let mut seen = None;
                loop {
                    let history = tab.history().current_entry().map(|e| e.scroll);
                    if let Some(ExternalHandle::TileCache {
                        scroll_y,
                        tiles,
                        page_height,
                        ..
                    }) = compositor.frame_for(tab.tab_id)
                    {
                        let top = scroll_y;
                        let covered = tiles
                            .iter()
                            .any(|t| t.page_y <= top && top < t.page_y + t.height as f32);
                        let laid_out = (page_height > 600.0) == tall;
                        if scroll_y == want as f32 && covered && laid_out && history == Some((0, want)) {
                            return Ok(());
                        }
                        seen = Some((scroll_y, covered, page_height, history));
                    }
                    if tokio::time::Instant::now() >= deadline {
                        let layout = if tall { "the screen" } else { "the print" };
                        return Err(format!(
                            "timed out waiting for a frame of {layout} layout at {want} with tiles there; last (scroll_y, tiles there, page_height, history): {seen:?}"
                        ));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            };
            if let Err(e) = shown_at(0, true).await {
                eprintln!("first frame: {e}");
                return 1;
            }
            let _ = tab.set_scroll(0, 3000).await;
            if let Err(e) = shown_at(3000, true).await {
                eprintln!("scrolled: {e}");
                return 1;
            }
            println!("scrolled to 3000 on the 5000px page");
            let mut others = Vec::new();
            if lost {
                for _ in 0..3 {
                    let Ok(other) = zone.tab_builder().create().await else {
                        eprintln!("could not create a tab");
                        return 1;
                    };
                    let _ = other
                        .send(TabCommand::SetViewport {
                            x: 0,
                            y: 0,
                            width: 800,
                            height: 600,
                        })
                        .await;
                    if other.navigate(url.clone()).await.is_err() {
                        eprintln!("navigate failed");
                        return 1;
                    }
                    let _ = other.send(TabCommand::ResumeDrawing { fps: 30 }).await;
                    let other_id = other.tab_id;
                    let finished = move |e: &EngineEvent| {
                        matches!(
                            e,
                            EngineEvent::Navigation {
                                event: NavigationEvent::Finished { .. },
                                tab_id: t,
                                ..
                            } if *t == other_id
                        )
                    };
                    if let Err(e) = next_engine_event(&mut events, deadline, "another tab to load", finished).await {
                        eprintln!("{e}");
                        return 1;
                    }
                    loop {
                        if tokio::time::Instant::now() >= deadline {
                            eprintln!("timed out waiting for another tab's frame");
                            return 1;
                        }
                        match compositor.frame_for(other.tab_id) {
                            Some(ExternalHandle::TileCache { tiles, .. }) if !tiles.is_empty() => break,
                            _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                        }
                    }
                    others.push(other);
                }
                println!("three more tabs on the site: the first page is let go of");
            }
            let mut firehose = gosub_engine::telemetry::subscribe();
            let _ = tab
                .send(TabCommand::SetMediaOverrides {
                    overrides: MediaOverrides {
                        media_type: Some(MediaType::Print),
                        ..MediaOverrides::default()
                    },
                })
                .await;
            if let Err(e) = shown_at(0, false).await {
                eprintln!("printed: {e}");
                return 1;
            }
            // Which path printed the page: a retained page is laid out again by a resize pass,
            // one let go of answers that pass with no page and is rendered again in full.
            let tab_name = tab.tab_id.to_string();
            let mut path = Vec::new();
            loop {
                match firehose.try_recv() {
                    Ok(event) if event.data["tab"] == tab_name.as_str() => match event.kind.as_str() {
                        "remote.resize" | "remote.navigate" => path.push(event.kind.clone()),
                        "remote.resize.ended" => path.push(format!(
                            "remote.resize.ended {}",
                            event.data["outcome"].as_str().unwrap_or("")
                        )),
                        _ => {}
                    },
                    Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            let want: &[&str] = if lost {
                &["remote.resize.ended no_page", "remote.navigate"]
            } else {
                &["remote.resize"]
            };
            if path != want {
                eprintln!("printed: the passes for the tab were {path:?}, not {want:?}");
                return 1;
            }
            println!("printed, the 100px page is shown at 0");
            engine.close_zone(zone).await;
            let _ = engine.shutdown().await;
            0
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// A window resize on a retained page: the renderer lays the document out
/// again at the new width (a wrapping paragraph grows, a `@media (max-width)`
/// rule flips a box's height) and ships the window by hash; resizing back
/// gives the first geometry again. No navigate in between.
fn renderer_resize<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::fork_server::client::{ForkServer, PageTile, TileMemory};
        use gosub_engine::fork_server::pool::RendererPool;
        use gosub_engine::fork_server::protocol::ConfinementTier;
        use gosub_engine::tab::TabId;
        use gosub_engine::zone::ZoneId;

        if !cfg!(feature = "cairo-tiles") {
            eprintln!("renderer-resize needs a rasterizer (feature cairo-tiles)");
            return 2;
        }
        let server = match ForkServer::spawn() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("could not spawn the fork server: {e}");
                return 1;
            }
        };
        if !matches!(server.confinement(), ConfinementTier::Full) {
            eprintln!("renderer-resize needs the Full tier, got {:?}", server.confinement());
            return 2;
        }
        let pool = RendererPool::new(Arc::new(parking_lot::Mutex::new(server)), None);
        let (zone, tab) = (ZoneId::new(), TabId::new());
        let loader = gosub_engine::net::resource_loader::NoResourceLoader;
        let mut memory = TileMemory::default();
        // A paragraph that wraps more as the viewport narrows, a box whose height a
        // media query doubles below 700 px, and a link so hit regions come back.
        let mut html = String::from(
            "<html><head><style>body{margin:0;font-size:20px} .bar{height:100px;background:#36a} \
             @media (max-width:700px){.bar{height:400px}} p{margin:0}</style></head><body>\
             <div class=\"bar\"></div><p>",
        );
        for _ in 0..80 {
            html.push_str("wrapping words make a long paragraph ");
        }
        html.push_str("</p><p><a href=\"/next\">a link</a></p></body></html>");

        let renderer = match pool.renderer_for(zone, "https://resize.test", tab) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("could not get a renderer: {e}");
                return 1;
            }
        };
        let mut renderer = renderer.lock();
        let tab_name = tab.to_string();
        let wide = match renderer.navigate(
            &html,
            "https://resize.test/",
            &tab_name,
            (1280.0, 720.0),
            (0.0, 0.0),
            &loader,
            &memory,
            None,
        ) {
            Ok(page) => page,
            Err(e) => {
                eprintln!("navigate failed: {e}");
                return 1;
            }
        };
        memory.replace_with(wide.tiles.iter().map(PageTile::keep));
        let wide_height = wide.summary.page_height;
        println!("at 1280 px the page is {wide_height} px tall");

        let narrow = match renderer.resize(&tab_name, (600.0, 720.0), (0.0, 0.0), &loader, &memory) {
            Ok(page) => page,
            Err(e) => {
                eprintln!("resize to 600 failed: {e}");
                return 1;
            }
        };
        let narrow_height = narrow.summary.page_height;
        println!(
            "at 600 px the page is {narrow_height} px tall, {} tiles shipped, {} evicted, {} hit regions",
            narrow.tiles.len(),
            narrow.evicted.len(),
            narrow.hit_regions.len()
        );
        if narrow.summary.no_page {
            eprintln!("the renderer had no retained page to resize");
            return 1;
        }
        // The media query alone adds 300 px; the wrapping paragraph adds more.
        if narrow_height < wide_height + 300.0 {
            eprintln!("the narrow layout should be at least 300 px taller: {wide_height} -> {narrow_height}");
            return 1;
        }
        if narrow.tiles.is_empty() {
            eprintln!("a resize that changed every tile shipped none");
            return 1;
        }
        if narrow.hit_regions.is_empty() {
            eprintln!("a resize laid the page out again but sent no hit regions");
            return 1;
        }
        // A resize rasterizes the viewport alone: the page is 1899 px tall at
        // 600 px wide, and nothing below the 720 px viewport may have shipped.
        let below_viewport = narrow
            .tiles
            .iter()
            .filter(|tile| match tile {
                PageTile::Fresh { header, .. } | PageTile::Reused { header, .. } => header.page_y >= 720.0,
            })
            .count();
        if below_viewport > 0 {
            eprintln!("a resize shipped {below_viewport} tiles below the viewport");
            return 1;
        }
        memory.apply_pass(&narrow.evicted, narrow.tiles.iter().map(PageTile::keep));

        let back = match renderer.resize(&tab_name, (1280.0, 720.0), (0.0, 0.0), &loader, &memory) {
            Ok(page) => page,
            Err(e) => {
                eprintln!("resize back to 1280 failed: {e}");
                return 1;
            }
        };
        println!(
            "back at 1280 px the page is {} px tall, {} tiles shipped",
            back.summary.page_height,
            back.tiles.len()
        );
        if (back.summary.page_height - wide_height).abs() > 0.5 {
            eprintln!(
                "resizing back should restore the first geometry: {wide_height} -> {}",
                back.summary.page_height
            );
            return 1;
        }
        let stage_of = |page: &gosub_engine::fork_server::client::RenderedPage| {
            page.summary
                .timings_us
                .iter()
                .find(|(name, _)| name.starts_with("resize."))
                .map(|(name, _)| name.clone())
                .unwrap_or_default()
        };
        // 600 px crossed the media query: a full re-layout, styles and all.
        if stage_of(&narrow) != "resize.layout" {
            eprintln!(
                "a resize across a breakpoint should lay out in full, got '{}'",
                stage_of(&narrow)
            );
            return 1;
        }
        memory.apply_pass(&back.evicted, back.tiles.iter().map(PageTile::keep));

        // 1000 px flips no condition and no sheet reads the viewport: taffy
        // over the kept tree, with the paragraph wrapping more than at 1280.
        let mid = match renderer.resize(&tab_name, (1000.0, 720.0), (0.0, 0.0), &loader, &memory) {
            Ok(page) => page,
            Err(e) => {
                eprintln!("resize to 1000 failed: {e}");
                return 1;
            }
        };
        println!(
            "at 1000 px the page is {} px tall via {}",
            mid.summary.page_height,
            stage_of(&mid)
        );
        if stage_of(&mid) != "resize.geometry" {
            eprintln!(
                "a resize within the breakpoint should reuse the layout tree, got '{}'",
                stage_of(&mid)
            );
            return 1;
        }
        if mid.summary.page_height <= wide_height || mid.summary.page_height >= narrow_height {
            eprintln!(
                "the 1000 px layout should sit between {wide_height} and {narrow_height}: {}",
                mid.summary.page_height
            );
            return 1;
        }
        if mid.hit_regions.is_empty() {
            eprintln!("a geometry-only resize sent no hit regions");
            return 1;
        }
        drop(renderer);
        pool.shutdown_all();
        pool.fork_server().lock().shutdown();
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// An input that lays a tall page out again, far down the page: the pass
/// ships the window by hash, so the tiles the broker holds come back as
/// unchanged rather than afresh, and the one the toggle changed is evicted.
/// The exchange completing is the proof: an unchanged tile the broker had
/// let go of would have ended it.
fn renderer_input_tall<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::fork_server::client::{ForkServer, PageTile, TileMemory};
        use gosub_engine::fork_server::pool::RendererPool;
        use gosub_engine::fork_server::protocol::{ConfinementTier, InputEvent};
        use gosub_engine::tab::TabId;
        use gosub_engine::zone::ZoneId;

        if !cfg!(feature = "cairo-tiles") {
            eprintln!("renderer-input-tall needs a rasterizer (feature cairo-tiles)");
            return 2;
        }
        let server = match ForkServer::spawn() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("could not spawn the fork server: {e}");
                return 1;
            }
        };
        if !matches!(server.confinement(), ConfinementTier::Full) {
            eprintln!(
                "renderer-input-tall needs the Full tier, got {:?}",
                server.confinement()
            );
            return 2;
        }
        let pool = RendererPool::new(Arc::new(parking_lot::Mutex::new(server)), None);
        let (zone, tab) = (ZoneId::new(), TabId::new());
        let loader = gosub_engine::net::resource_loader::NoResourceLoader;
        let mut memory = TileMemory::default();
        // 120 rows of 100px; the checkbox sits in row 62, at 6200px.
        let mut html = String::from("<html><head><style>body{margin:0} p{height:100px;margin:0}</style></head><body>");
        for row in 0..120 {
            if row == 62 {
                html.push_str("<p><input type=\"checkbox\"></p>");
            } else {
                html.push_str("<p>row</p>");
            }
        }
        html.push_str("</body></html>");

        let renderer = match pool.renderer_for(zone, "https://tall.test", tab) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("could not get a renderer: {e}");
                return 1;
            }
        };
        let mut renderer = renderer.lock();
        let tab_name = tab.to_string();
        let page = match renderer.navigate(
            &html,
            "https://tall.test/",
            &tab_name,
            (1280.0, 720.0),
            (0.0, 0.0),
            &loader,
            &memory,
            None,
        ) {
            Ok(page) => page,
            Err(e) => {
                eprintln!("navigate failed: {e}");
                return 1;
            }
        };
        memory.replace_with(page.tiles.iter().map(PageTile::keep));
        let page = match renderer.scroll(&tab_name, (0.0, 6000.0), &loader, &memory) {
            Ok(page) => page,
            Err(e) => {
                eprintln!("scroll failed: {e}");
                return 1;
            }
        };
        memory.apply_pass(&page.evicted, page.tiles.iter().map(PageTile::keep));
        let held = memory.hashes().len();
        println!("scrolled to 6000: the broker holds {held} tiles");

        // Tab focuses the checkbox (the page's only focusable), Space toggles it.
        for (event, what) in [
            (
                InputEvent::KeyDown {
                    key: "Tab".into(),
                    modifiers: 0,
                },
                "Tab",
            ),
            (
                InputEvent::KeyDown {
                    key: " ".into(),
                    modifiers: 0,
                },
                "Space",
            ),
        ] {
            let page = match renderer.input(&tab_name, (0.0, 6000.0), event, &loader, &memory) {
                Ok(page) => page,
                Err(e) => {
                    eprintln!("{what} failed: {e}");
                    return 1;
                }
            };
            let fresh = page
                .tiles
                .iter()
                .filter(|t| matches!(t, PageTile::Fresh { .. }))
                .count();
            let reused = page.tiles.len() - fresh;
            let laid_out = page.summary.timings_us.iter().any(|(name, _)| name == "input.layout");
            println!(
                "{what}: fresh {fresh}, unchanged {reused}, evicted {}, laid out {laid_out}",
                page.evicted.len()
            );
            if what == "Space" && (!laid_out || reused == 0 || page.evicted.is_empty()) {
                eprintln!(
                    "the toggle should lay out again, reuse the window's tiles by hash and evict the one it changed"
                );
                return 1;
            }
            memory.apply_pass(&page.evicted, page.tiles.iter().map(PageTile::keep));
        }
        if memory.hashes().len() > held {
            eprintln!(
                "the broker holds more tiles than before the toggle: {} > {held}",
                memory.hashes().len()
            );
            return 1;
        }
        println!("after the toggle the broker holds {} tiles", memory.hashes().len());

        drop(renderer);
        pool.shutdown_all();
        pool.fork_server().lock().shutdown();
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// A page the renderer let go of under its retention cap answers input with
/// `no_page` and no effects, and the renderer stays itself for the tabs it
/// still holds.
fn renderer_input_retained<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::fork_server::client::{ForkServer, PageTile, TileMemory};
        use gosub_engine::fork_server::pool::RendererPool;
        use gosub_engine::fork_server::protocol::{ConfinementTier, InputEvent};
        use gosub_engine::tab::TabId;
        use gosub_engine::zone::ZoneId;

        if !cfg!(feature = "cairo-tiles") {
            eprintln!("renderer-input-retained needs a rasterizer (feature cairo-tiles)");
            return 2;
        }
        let server = match ForkServer::spawn() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("could not spawn the fork server: {e}");
                return 1;
            }
        };
        if !matches!(server.confinement(), ConfinementTier::Full) {
            eprintln!(
                "renderer-input-retained needs the Full tier, got {:?}",
                server.confinement()
            );
            return 2;
        }
        let pool = RendererPool::new(Arc::new(parking_lot::Mutex::new(server)), None);
        let zone = ZoneId::new();
        let loader = gosub_engine::net::resource_loader::NoResourceLoader;
        let html = "<html><body><p><input type=\"text\"></p></body></html>";
        let tabs: Vec<TabId> = (0..4).map(|_| TabId::new()).collect();
        let mut memories: Vec<TileMemory> = Vec::new();
        let mut pid = None;
        for tab in &tabs {
            let renderer = match pool.renderer_for(zone, "https://retained.test", *tab) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("could not get a renderer: {e}");
                    return 1;
                }
            };
            let mut renderer = renderer.lock();
            if pid.is_some_and(|p| p != renderer.pid()) {
                eprintln!("the four tabs should share one renderer");
                return 1;
            }
            pid = Some(renderer.pid());
            let mut memory = TileMemory::default();
            match renderer.navigate(
                html,
                "https://retained.test/",
                &tab.to_string(),
                (1280.0, 720.0),
                (0.0, 0.0),
                &loader,
                &memory,
                None,
            ) {
                Ok(page) => memory.replace_with(page.tiles.iter().map(PageTile::keep)),
                Err(e) => {
                    eprintln!("navigate failed: {e}");
                    return 1;
                }
            }
            memories.push(memory);
        }
        let renderer = match pool.renderer_for(zone, "https://retained.test", tabs[0]) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("could not get the renderer back: {e}");
                return 1;
            }
        };
        let mut renderer = renderer.lock();
        // The first tab's page is the least recently used of four, one past the cap.
        match renderer.input(
            &tabs[0].to_string(),
            (0.0, 0.0),
            InputEvent::Blur,
            &loader,
            &memories[0],
        ) {
            Ok(page) if page.summary.no_page && page.effects.is_empty() => {
                println!("input for the page let go of answers no_page with no effects");
            }
            Ok(page) => {
                eprintln!("expected no_page for the evicted tab, got {:?}", page.summary);
                return 1;
            }
            Err(e) => {
                eprintln!("input for the evicted tab failed the exchange: {e}");
                return 1;
            }
        }
        match renderer.scroll(&tabs[3].to_string(), (0.0, 0.0), &loader, &memories[3]) {
            Ok(page) if !page.summary.no_page => println!("the newest tab still scrolls"),
            Ok(_) => {
                eprintln!("the newest tab's page should still be retained");
                return 1;
            }
            Err(e) => {
                eprintln!("scrolling the newest tab failed: {e}");
                return 1;
            }
        }
        drop(renderer);
        pool.shutdown_all();
        pool.fork_server().lock().shutdown();
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// A renderer that lies. The harness plays the far end of a renderer link:
/// a pass answered with more effects than the cap ends the exchange and
/// marks the handle dead; one answered with a URL past its bound, a
/// rectangle that is not a number and one honest effect reaches the broker
/// with the honest one alone.
fn renderer_input_hostile<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::fork_server::client::{ResidentRenderer, TileMemory};
        use gosub_engine::fork_server::protocol::{
            Effect, FromRenderer, HitCursor, InputEvent, PageSummary, ToRenderer, WireRect, MAX_EFFECTS, MAX_HIT_TEXT,
        };
        use gosub_ipc::{channel::Channel, Endpoint};

        let loader = gosub_engine::net::resource_loader::NoResourceLoader;
        let memory = TileMemory::default();
        let link = |effects: Vec<Effect>| -> Result<ResidentRenderer, String> {
            let (ours, theirs) = Channel::pair().map_err(|e| e.to_string())?;
            let mut far = Endpoint::from_channel(theirs).map_err(|e| e.to_string())?;
            std::thread::spawn(move || {
                let Ok(request) = far.recv::<ToRenderer>() else {
                    return;
                };
                if !matches!(request, ToRenderer::Input { .. }) {
                    return;
                }
                let _ = far.send(&FromRenderer::Rendered {
                    summary: PageSummary::default(),
                    hit_regions: Vec::new(),
                    effects,
                });
            });
            Ok(ResidentRenderer::around_link_for_test(
                Endpoint::from_channel(ours).map_err(|e| e.to_string())?,
            ))
        };

        // Over the cap: the exchange ends and the handle is dead.
        let mut renderer = match link(vec![Effect::PasteRequested; MAX_EFFECTS + 1]) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("could not build a link: {e}");
                return 1;
            }
        };
        match renderer.input("t", (0.0, 0.0), InputEvent::Blur, &loader, &memory) {
            Err(e) if renderer.is_dead() => println!("{} effects ended the exchange: {e}", MAX_EFFECTS + 1),
            Err(e) => {
                eprintln!("the exchange ended ({e}) but the handle is not dead");
                return 1;
            }
            Ok(page) => {
                eprintln!("an over-cap frame was accepted with {} effects", page.effects.len());
                return 1;
            }
        }

        // Bounded: the lies drop, the honest effect stays.
        let mut renderer = match link(vec![
            Effect::Navigate {
                url: format!("https://x.test/{}", "a".repeat(MAX_HIT_TEXT)),
                post: false,
                body: None,
                referrer_policy: None,
            },
            Effect::Focus {
                focused: true,
                editable: true,
                bounds: Some(WireRect {
                    x: f64::NAN,
                    y: 0.0,
                    width: 1.0,
                    height: 1.0,
                }),
            },
            Effect::Cursor {
                cursor: HitCursor::Text,
            },
        ]) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("could not build a link: {e}");
                return 1;
            }
        };
        match renderer.input("t", (0.0, 0.0), InputEvent::Blur, &loader, &memory) {
            Ok(page)
                if page.effects.len() == 1
                    && matches!(
                        page.effects[0],
                        Effect::Cursor {
                            cursor: HitCursor::Text
                        }
                    ) =>
            {
                println!("a long URL and a NaN rectangle were dropped; the cursor came through");
            }
            Ok(page) => {
                eprintln!("expected the cursor alone, got {:?}", page.effects);
                return 1;
            }
            Err(e) => {
                eprintln!("a bounded frame should pass: {e}");
                return 1;
            }
        }
        if renderer.is_dead() {
            eprintln!("a bounded frame must not kill the handle");
            return 1;
        }
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// Keystroke-to-frame latency, local against remote: the same page, the same
/// keystrokes into a focused field and the same toggles of a checkbox, timed
/// from the command to the next composited frame. `engine-remote-latency
/// <backend> [local|remote] [keystrokes] [toggles]`. A measurement, not a
/// test: it prints distributions and exits 0 whatever they are.
fn engine_remote_latency<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(all(target_os = "linux", feature = "cairo-tiles"))]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{EngineEvent, Modifiers, MouseButton, NavigationEvent, TabCommand};
        use gosub_engine::fork_server::protocol::ConfinementTier;

        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_render_pipeline::render::backend::ExternalHandle;
        use gosub_render_pipeline::render::DefaultCompositor;

        let remote = std::env::args().nth(3).as_deref() != Some("local");
        let keystrokes: usize = std::env::args().nth(4).and_then(|a| a.parse().ok()).unwrap_or(60);
        let toggles: usize = std::env::args().nth(5).and_then(|a| a.parse().ok()).unwrap_or(20);
        if remote && !matches!(F::confinement(), Confinement::Full) {
            eprintln!("the remote mode needs a Full-tier font system");
            return 2;
        }
        // A page with some text to lay out, so a re-layout costs what a page costs.
        let mut page = String::from(
            r#"<html><head><style>body { margin: 0; } p { height: 100px; margin: 0; }</style></head><body>
            <p>above</p>
            <form action="/submit" method="get">
                <p><input id="name" name="name" type="text"></p>
                <p><input id="agree" name="agree" type="checkbox"></p>
            </form>"#,
        );
        for i in 0..40 {
            page.push_str(&format!(
                "<p>Paragraph {i}: the quick brown fox jumps over the lazy dog, and keeps on running \
                 until the line wraps a couple of times across the viewport.</p>"
            ));
        }
        page.push_str("</body></html>");
        let Ok(port) = serve_routes(vec![("/", "text/html", page.into_bytes(), std::time::Duration::ZERO)]) else {
            eprintln!("could not start the test server");
            return 1;
        };
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async move {
            let compositor = Arc::new(DefaultCompositor::default());
            // Cairo in this process too, the rasterizer the forked renderers use, so
            // both modes paint the same tiles and a frame is a frame in each.
            let mut engine: GosubEngine<TileConfig<F, gosub_renderer_cairo::CairoBackend>> = GosubEngine::new(
                None,
                Arc::new(gosub_renderer_cairo::CairoBackend::new()),
                Arc::clone(&compositor),
            );
            if let Err(e) = engine
                .settings()
                .set("security.renderer_process", Setting::Bool(remote))
            {
                eprintln!("could not set the renderer process: {e}");
                return 1;
            }
            let mut events = engine.subscribe_events();
            let mut firehose = gosub_engine::telemetry::subscribe();
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            if remote && !matches!(engine.renderer_process_tier(), Some(ConfinementTier::Full)) {
                eprintln!("the engine did not start a Full-tier renderer fork server");
                return 1;
            }
            let services = ZoneServices::default();
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let Ok(tab) = zone.tab_builder().create().await else {
                eprintln!("could not create a tab");
                return 1;
            };
            let _ = tab
                .send(TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                })
                .await;
            if tab.navigate(format!("http://127.0.0.1:{port}/")).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            // A fast tick: a remote pass lands on the tick after it finishes, so the
            // tick is part of what is measured, and 240/s keeps that under 5 ms.
            let _ = tab.send(TabCommand::ResumeDrawing { fps: 240 }).await;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
            let finished = |e: &EngineEvent| {
                matches!(
                    e,
                    EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    }
                )
            };
            if let Err(e) = next_engine_event(&mut events, deadline, "the page to load", finished).await {
                eprintln!("{e}");
                return 1;
            }
            // A frame's identity: the tile list it carries.
            let frame_id = |compositor: &DefaultCompositor| -> Option<usize> {
                match compositor.frame_for(tab.tab_id) {
                    Some(ExternalHandle::TileCache { tiles, .. }) if !tiles.is_empty() => {
                        Some(Arc::as_ptr(&tiles) as usize)
                    }
                    _ => None,
                }
            };
            loop {
                if tokio::time::Instant::now() >= deadline {
                    eprintln!("timed out waiting for the first frame");
                    return 1;
                }
                if frame_id(&compositor).is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            // Focus the field.
            let (fx, fy) = (79.0f32, 112.0f32);
            for command in [
                TabCommand::MouseMove { x: fx, y: fy },
                TabCommand::MouseDown {
                    x: fx,
                    y: fy,
                    button: MouseButton::Left,
                },
                TabCommand::MouseUp {
                    x: fx,
                    y: fy,
                    button: MouseButton::Left,
                },
            ] {
                let _ = tab.send(command).await;
            }
            if let Err(e) = next_engine_event(&mut events, deadline, "focus on the field", |e| {
                matches!(
                    e,
                    EngineEvent::FocusChanged {
                        focused: true,
                        editable: true,
                        ..
                    }
                )
            })
            .await
            {
                eprintln!("{e}");
                return 1;
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;

            // One command, then the next frame: how long until the page shows it.
            let measure = |compositor: &DefaultCompositor, before: Option<usize>| -> Option<f64> {
                let started = std::time::Instant::now();
                let until = started + std::time::Duration::from_secs(5);
                loop {
                    let now = frame_id(compositor);
                    if now.is_some() && now != before {
                        return Some(started.elapsed().as_secs_f64() * 1000.0);
                    }
                    if std::time::Instant::now() >= until {
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
            };
            let stats = |samples: &mut Vec<f64>| -> String {
                if samples.is_empty() {
                    return "no samples".into();
                }
                samples.sort_by(|a, b| a.total_cmp(b));
                let at = |q: f64| samples[((samples.len() - 1) as f64 * q).round() as usize];
                format!(
                    "n={} median {:.1} ms, p90 {:.1} ms, max {:.1} ms",
                    samples.len(),
                    at(0.5),
                    at(0.9),
                    samples[samples.len() - 1]
                )
            };

            let mut typing: Vec<f64> = Vec::new();
            let mut missed = 0usize;
            for i in 0..keystrokes {
                let before = frame_id(&compositor);
                let _ = tab
                    .send(TabCommand::TextInput {
                        text: if i % 8 == 7 { " ".into() } else { "x".into() },
                    })
                    .await;
                match measure(&compositor, before) {
                    Some(ms) => typing.push(ms),
                    None => missed += 1,
                }
            }
            let _ = tab
                .send(TabCommand::KeyDown {
                    key: "Tab".into(),
                    code: String::new(),
                    modifiers: Modifiers::empty(),
                })
                .await;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let mut toggling: Vec<f64> = Vec::new();
            for _ in 0..toggles {
                let before = frame_id(&compositor);
                let _ = tab
                    .send(TabCommand::KeyDown {
                        key: " ".into(),
                        code: String::new(),
                        modifiers: Modifiers::empty(),
                    })
                    .await;
                match measure(&compositor, before) {
                    Some(ms) => toggling.push(ms),
                    None => missed += 1,
                }
            }
            let mut exchanges: Vec<f64> = Vec::new();
            while let Ok(event) = firehose.try_recv() {
                if event.kind == "remote.input" {
                    if let Some(us) = event.data["exchange_us"].as_u64() {
                        exchanges.push(us as f64 / 1000.0);
                    }
                }
            }
            println!(
                "mode {}: keystroke to frame {}",
                if remote { "remote" } else { "local" },
                stats(&mut typing)
            );
            println!("    checkbox toggle to frame {}", stats(&mut toggling));
            if remote {
                println!("    renderer exchange alone {}", stats(&mut exchanges));
            }
            if missed > 0 {
                println!("    {missed} command(s) produced no new frame within 5 s");
            }
            engine.close_zone(zone).await;
            let _ = engine.shutdown().await;
            0
        })
    }
    #[cfg(not(all(target_os = "linux", feature = "cairo-tiles")))]
    {
        eprintln!("engine-remote-latency needs Linux and a rasterizer (feature cairo-tiles)");
        2
    }
}

/// A resident renderer that dies is noticed on the next request and replaced:
/// the failed exchange marks it dead, the pool spawns a fresh one, and the
/// tab renders there.
fn renderer_crash<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::fork_server::client::ForkServer;
        use gosub_engine::fork_server::pool::RendererPool;
        use gosub_engine::fork_server::protocol::ConfinementTier;
        use gosub_engine::tab::TabId;
        use gosub_engine::zone::ZoneId;

        let server = match ForkServer::spawn() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("could not spawn the fork server: {e}");
                return 1;
            }
        };
        if !matches!(server.confinement(), ConfinementTier::Full) {
            eprintln!("renderer-crash needs the Full tier, got {:?}", server.confinement());
            return 2;
        }
        let pool = RendererPool::new(Arc::new(parking_lot::Mutex::new(server)), None);
        let (zone, tab) = (ZoneId::new(), TabId::new());
        let loader = gosub_engine::net::resource_loader::NoResourceLoader;
        let memory = gosub_engine::fork_server::client::TileMemory::default();
        let html = "<html><body><p>a page that will lose its renderer</p></body></html>";
        let tab_name = tab.to_string();

        let first_pid = {
            let renderer = match pool.renderer_for(zone, "https://crash.test", tab) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("could not get a renderer: {e}");
                    return 1;
                }
            };
            let mut renderer = renderer.lock();
            if let Err(e) = renderer.navigate(
                html,
                "https://crash.test/",
                &tab_name,
                (1280.0, 720.0),
                (0.0, 0.0),
                &loader,
                &memory,
                None,
            ) {
                eprintln!("navigate failed: {e}");
                return 1;
            }
            renderer.pid()
        };
        println!("page rendered in renderer pid {first_pid}");

        if pool.crash_renderers_for_test("https://crash.test") != 1 {
            eprintln!("expected to crash exactly one renderer");
            return 1;
        }

        // The next exchange fails and marks the renderer dead ...
        {
            let renderer = match pool.renderer_for(zone, "https://crash.test", tab) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("renderer_for after the crash failed: {e}");
                    return 1;
                }
            };
            let mut renderer = renderer.lock();
            match renderer.scroll(&tab_name, (0.0, 100.0), &loader, &memory) {
                Ok(_) => {
                    eprintln!("an exchange with a dead renderer should fail");
                    return 1;
                }
                Err(e) => println!("exchange with the dead renderer failed as expected: {e}"),
            }
            if !renderer.is_dead() {
                eprintln!("a failed exchange must mark the renderer dead");
                return 1;
            }
        }

        // ... and the request after that gets a fresh process that renders.
        let renderer = match pool.renderer_for(zone, "https://crash.test", tab) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("could not get a replacement renderer: {e}");
                return 1;
            }
        };
        let mut renderer = renderer.lock();
        if renderer.pid() == first_pid || renderer.is_dead() {
            eprintln!(
                "expected a fresh renderer, got pid {} (dead: {})",
                renderer.pid(),
                renderer.is_dead()
            );
            return 1;
        }
        match renderer.navigate(
            html,
            "https://crash.test/",
            &tab_name,
            (1280.0, 720.0),
            (0.0, 0.0),
            &loader,
            &memory,
            None,
        ) {
            Ok(page) if page.summary.paint_commands > 0 => {
                println!("replacement renderer pid {} rendered the page again", renderer.pid());
            }
            Ok(page) => {
                eprintln!("replacement rendered an implausible page: {:?}", page.summary);
                return 1;
            }
            Err(e) => {
                eprintln!("render in the replacement renderer failed: {e}");
                return 1;
            }
        }
        drop(renderer);
        // The tab is registered with the replacement, not only placed on it:
        // otherwise the replacement counts no tabs, and closing one of them
        // would shut it down under the rest.
        let tabs_on_replacement: Vec<usize> = pool
            .snapshot()
            .iter()
            .filter(|r| r.key.site == "https://crash.test")
            .map(|r| r.tabs)
            .collect();
        if tabs_on_replacement != [1] {
            eprintln!("the replacement should hold the one tab, snapshot says {tabs_on_replacement:?}");
            return 1;
        }

        // A pass the tab started for a page it has since left (closed, or
        // navigated away from) asks too late: that ask must not register a
        // closed tab again, nor drag a live one back to its old site.
        let late = TabId::new();
        pool.release(late);
        if pool
            .renderer_for_live(zone, "https://crash.test", late, &|| false)
            .is_ok()
        {
            eprintln!("a closed tab got a renderer, and registered again");
            return 1;
        }
        if pool
            .renderer_for_live(zone, "https://old-site.test", tab, &|| false)
            .is_ok()
        {
            eprintln!("a superseded ask for another site got a renderer");
            return 1;
        }
        let mut sites: Vec<(String, usize)> = pool.snapshot().iter().map(|r| (r.key.site.clone(), r.tabs)).collect();
        sites.sort();
        if sites != [("https://crash.test".to_string(), 1)] {
            eprintln!("a superseded ask moved the tab or spawned for it: {sites:?}");
            return 1;
        }

        // The fork server itself can die too: the next spawn gets a new one
        // rather than every later site failing with the old link.
        let Some(old_server) = pool.fork_server().lock().pid() else {
            eprintln!("the fork server has no pid");
            return 1;
        };
        let killed = std::process::Command::new("kill")
            .args(["-KILL", &old_server.to_string()])
            .status()
            .is_ok_and(|s| s.success());
        if !killed {
            eprintln!("could not kill the fork server {old_server}");
            return 1;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        match pool.renderer_for(zone, "https://after.test", TabId::new()) {
            Ok(_) => {
                let new_server = pool.fork_server().lock().pid();
                if new_server == Some(old_server) {
                    eprintln!("the dead fork server was not replaced");
                    return 1;
                }
                println!("fork server {old_server} died; {new_server:?} spawned the next renderer");
            }
            Err(e) => {
                eprintln!("a renderer after the fork server died: {e}");
                return 1;
            }
        }
        pool.shutdown_all();
        pool.fork_server().lock().shutdown();
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// The same crash through the engine: the tab's renderer dies, the embedder
/// hears `RendererCrashed`, and the tab comes back in a fresh process on its
/// next render - never in-process.
fn engine_renderer_crash<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{EngineEvent, NavigationEvent, TabCommand};

        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_interface::font_system::Confinement;
        use gosub_render_pipeline::render::backend::ExternalHandle;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        if !matches!(F::confinement(), Confinement::Full) {
            eprintln!("engine-renderer-crash needs a Full-tier font system");
            return 2;
        }
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async move {
            let compositor = Arc::new(DefaultCompositor::default());
            let mut engine: GosubEngine<TileConfig<F>> =
                GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::clone(&compositor));
            if let Err(e) = engine.settings().set("security.renderer_process", Setting::Bool(true)) {
                eprintln!("could not enable the renderer process: {e}");
                return 1;
            }
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            let Some(pool) = engine.renderer_pool().cloned() else {
                if !cfg!(feature = "cairo-tiles") {
                    eprintln!("no forked rasterizer compiled in (engine feature `cairo-tiles`); nothing to spawn");
                    return 2;
                }
                eprintln!("the engine did not start a renderer pool");
                return 1;
            };

            let Ok((port, _server)) = serve_once_with(TALL_BODY) else {
                eprintln!("could not start the test server");
                return 1;
            };
            let mut events = engine.subscribe_events();
            let services = ZoneServices::default();
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let Ok(tab) = zone.tab_builder().create().await else {
                eprintln!("could not create a tab");
                return 1;
            };
            let _ = tab
                .send(TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                })
                .await;
            if tab.navigate(format!("http://127.0.0.1:{port}/")).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, events.recv()).await {
                    Ok(Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    })) => break,
                    Ok(Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    })) => {
                        eprintln!("navigation failed: {error}");
                        return 1;
                    }
                    Ok(Ok(_)) => continue,
                    _ => {
                        eprintln!("timed out waiting for the navigation");
                        return 1;
                    }
                }
            }
            loop {
                if tokio::time::Instant::now() >= deadline {
                    eprintln!("timed out waiting for the first frame");
                    return 1;
                }
                if matches!(compositor.frame_for(tab.tab_id), Some(ExternalHandle::TileCache { .. })) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            let site = "http://127.0.0.1";
            let Some(before) = pool.snapshot().into_iter().find(|r| r.key.site == site) else {
                eprintln!("no renderer for {site} in the pool: {:?}", pool.snapshot());
                return 1;
            };
            println!("tab rendered in renderer pid {}", before.pid);

            // From here the firehose says what renders: the proof of recovery
            // is a page rendered in the replacement, not just a new pid.
            let mut firehose = gosub_engine::telemetry::subscribe();

            // Kill it, then give the tab a reason to talk to it.
            if pool.crash_renderers_for_test(site) != 1 {
                eprintln!("expected to crash one renderer");
                return 1;
            }
            let _ = tab
                .send(TabCommand::MouseScroll {
                    delta_x: 0.0,
                    delta_y: 6000.0,
                    precise: false,
                })
                .await;

            let crash_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                let remaining = crash_deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, events.recv()).await {
                    Ok(Ok(EngineEvent::RendererCrashed {
                        site: crashed, tabs, ..
                    })) => {
                        if crashed != site || !tabs.contains(&tab.tab_id) {
                            eprintln!("RendererCrashed named the wrong site/tabs: {crashed} {tabs:?}");
                            return 1;
                        }
                        println!("embedder heard RendererCrashed for {crashed} ({} tab)", tabs.len());
                        break;
                    }
                    Ok(Ok(_)) => continue,
                    _ => {
                        eprintln!("no RendererCrashed event after killing the renderer");
                        return 1;
                    }
                }
            }

            // Recovery: a fresh process for the site, and the tab rendering in it.
            let recover_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
            let after = loop {
                if tokio::time::Instant::now() >= recover_deadline {
                    eprintln!("the tab never got a replacement renderer: {:?}", pool.snapshot());
                    return 1;
                }
                match pool.snapshot().into_iter().find(|r| r.key.site == site) {
                    Some(r) if r.pid != before.pid => break r,
                    _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                }
            };
            println!("tab recovered in replacement renderer pid {}", after.pid);

            // ...and rendered the page there: a navigate pass with pixels,
            // then a composited frame carrying them.
            loop {
                let remaining = recover_deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, firehose.recv()).await {
                    Ok(Ok(event)) if event.kind == "remote.navigate" => {
                        let fresh = event.data["tiles_fresh"].as_u64().unwrap_or(0);
                        let height = event.data["page_height"].as_f64().unwrap_or(0.0);
                        if height <= 0.0 || (cfg!(feature = "cairo-tiles") && fresh == 0) {
                            eprintln!("the replacement rendered nothing: {}", event.data);
                            return 1;
                        }
                        println!("replacement rendered the page: {fresh} fresh tiles, height {height:.0}");
                        break;
                    }
                    Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    _ => {
                        eprintln!("the replacement renderer never rendered the tab");
                        return 1;
                    }
                }
            }
            if cfg!(feature = "cairo-tiles") {
                let frame = loop {
                    if tokio::time::Instant::now() >= recover_deadline {
                        eprintln!("no frame composited from the replacement's render");
                        return 1;
                    }
                    match compositor.frame_for(tab.tab_id) {
                        Some(ExternalHandle::TileCache { tiles, .. }) if !tiles.is_empty() => break tiles.len(),
                        _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                    }
                };
                println!("composited {frame} tiles from the replacement");
            }

            engine.close_zone(zone).await;
            if engine.shutdown().await.is_err() {
                eprintln!("engine shutdown failed");
                return 1;
            }
            0
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the renderer process exists only on Linux");
        2
    }
}

/// A render never waits for an image: a page whose image the server holds
/// back for seconds must still paint promptly, and paint again - without a
/// new navigation - once the image has arrived.
/// A tab on a GPU-texture backend gets no renderer process, so it must parse
/// its document itself even with the renderer process on: the commit then
/// carries the page's title. Parsed source-only, it would have neither a
/// document nor - with no renderer to report one - a title.
fn engine_gpu_backend_parses<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{EngineEvent, NavigationEvent};

        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        let page = "<html><head><title>Parsed here</title></head><body><p>text</p></body></html>";
        let Ok(port) = serve_routes(vec![(
            "/",
            "text/html",
            page.as_bytes().to_vec(),
            std::time::Duration::ZERO,
        )]) else {
            eprintln!("could not start the test server");
            return 1;
        };
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async move {
            let mut engine: GosubEngine<TileConfig<F, GpuTextureNull>> = GosubEngine::new(
                None,
                Arc::new(GpuTextureNull(NullBackend::new())),
                Arc::new(DefaultCompositor::default()),
            );
            if let Err(e) = engine.settings().set("security.renderer_process", Setting::Bool(true)) {
                eprintln!("could not enable the renderer process: {e}");
                return 1;
            }
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            if engine.renderer_pool().is_none() && engine.renderer_process().is_none() {
                eprintln!("no renderer process to decline (needs a Full-tier font system and `cairo-tiles`)");
                return 2;
            }
            let mut events = engine.subscribe_events();
            let services = ZoneServices::default();
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let Ok(tab) = zone.tab_builder().create().await else {
                eprintln!("could not create a tab");
                return 1;
            };
            if tab.navigate(format!("http://127.0.0.1:{port}/")).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            // The snapshot the commit publishes.
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            let entry = loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, events.recv()).await {
                    Ok(Ok(EngineEvent::Navigation {
                        event: NavigationEvent::HistoryChanged { history },
                        ..
                    })) => break history.current.and_then(|id| history.entries.get(id.0)).cloned(),
                    Ok(Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    })) => {
                        eprintln!("navigation failed: {error}");
                        return 1;
                    }
                    Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    _ => {
                        eprintln!("no history snapshot for the navigation");
                        return 1;
                    }
                }
            };
            if entry.as_ref().and_then(|e| e.title.as_deref()) != Some("Parsed here") {
                eprintln!("the commit carried no parsed title, so the tab has no document: {entry:?}");
                return 1;
            }
            println!("a GPU-texture tab parsed its document in-process");
            engine.close_zone(zone).await;
            let _ = engine.shutdown().await;
            0
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the renderer process exists only on Linux");
        2
    }
}

/// A restored entry whose load fails, then the shell's error page at its URL, rendered
/// remotely: the page stands in for the entry, so the entry keeps its own title while the
/// tab shows the error page's, and the tab's security state stays the failed load's.
fn engine_remote_stand_in_title<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{EngineEvent, NavigationEvent, SecurityOutcome, TabCommand};
        use gosub_engine::GosubEngine;
        use gosub_interface::font_system::Confinement;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        if !matches!(F::confinement(), Confinement::Full) {
            eprintln!("engine-remote-stand-in-title needs a Full-tier font system");
            return 2;
        }
        // Port 1 refuses: the restored load fails at once.
        let dead = "http://127.0.0.1:1/dead";
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async move {
            let compositor = Arc::new(DefaultCompositor::default());
            let mut engine: GosubEngine<TileConfig<F>> =
                GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::clone(&compositor));
            if let Err(e) = engine.settings().set("security.renderer_process", Setting::Bool(true)) {
                eprintln!("could not enable the renderer process: {e}");
                return 1;
            }
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            if engine.renderer_pool().is_none() {
                if !cfg!(feature = "cairo-tiles") {
                    eprintln!("no forked rasterizer compiled in (engine feature `cairo-tiles`); nothing to spawn");
                    return 2;
                }
                // Rendering fell back in-process: the titles would pass without a renderer.
                eprintln!("the renderer pool did not start");
                return 1;
            }
            let mut events = engine.subscribe_events();
            let Ok(mut zone) = engine.zone_builder().create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let Ok(tab) = zone.tab_builder().create().await else {
                eprintln!("could not create a tab");
                return 1;
            };
            let _ = tab
                .send(TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                })
                .await;
            let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;

            let mut saved = gosub_engine::tab::History::default();
            let Ok(url) = url::Url::parse(dead) else {
                return 1;
            };
            saved.push(url, Some("Dead".into()));
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            let wait = |events: &mut tokio::sync::broadcast::Receiver<EngineEvent>, want: &'static str| {
                let mut events = events.resubscribe();
                async move {
                    loop {
                        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                        match tokio::time::timeout(remaining, events.recv()).await {
                            Ok(Ok(EngineEvent::Navigation {
                                event: NavigationEvent::Failed { .. },
                                ..
                            })) if want == "failed" => return true,
                            Ok(Ok(EngineEvent::TitleChanged { title, .. })) if title == want => return true,
                            Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                            _ => return false,
                        }
                    }
                }
            };
            // Listening before the restore: the load can fail before it is waited for.
            let failed = wait(&mut events, "failed");
            let _ = tab.send(TabCommand::RestoreHistory { history: saved }).await;
            if !failed.await {
                eprintln!("the restored load did not fail");
                return 1;
            }
            let failure = tab.security();
            let titled = wait(&mut events, "Problem loading page");
            let _ = tab
                .send(TabCommand::LoadHtml {
                    html: "<html><head><title>Problem loading page</title></head><body><p>offline</p></body></html>"
                        .into(),
                    base_url: dead.into(),
                    failed_nav_id: None,
                })
                .await;
            if !titled.await {
                eprintln!("the error page's title never reached the tab");
                return 1;
            }
            // Let a late metadata pass land, if one would.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let history = tab.history();
            let entry = history.current_entry();
            if history.len() != 1 || entry.map(|e| e.title.as_deref()) != Some(Some("Dead")) {
                eprintln!("the stand-in changed its entry: {history:?}");
                return 1;
            }
            let security = tab.security();
            if failure.as_ref().is_none_or(|s| s.outcome == SecurityOutcome::Loaded) || security != failure {
                eprintln!("the error page took a security state of its own: {failure:?} -> {security:?}");
                return 1;
            }
            println!("the entry under a remotely rendered stand-in keeps its title");
            engine.close_zone(zone).await;
            let _ = engine.shutdown().await;
            0
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the renderer process exists only on Linux");
        2
    }
}

/// Two remotely rendered pages with the same title, one after the other. The
/// broker parses neither, so each history entry is committed untitled and must
/// learn its title from the renderer - the second one too, although the tab's
/// title does not change - in a snapshot the embedder receives.
fn engine_remote_title<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{EngineEvent, NavigationEvent, TabCommand};

        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_interface::font_system::Confinement;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        if !matches!(F::confinement(), Confinement::Full) {
            eprintln!("engine-remote-title needs a Full-tier font system");
            return 2;
        }
        let page = "<html><head><title>Same</title></head><body><p>text</p></body></html>";
        let titled = |t: &str| format!("<html><head><title>{t}</title></head><body><p>text</p></body></html>");
        const SLOW: std::time::Duration = std::time::Duration::from_secs(3);
        let Ok(port) = serve_routes(vec![
            ("/a", "text/html", page.as_bytes().to_vec(), std::time::Duration::ZERO),
            ("/b", "text/html", page.as_bytes().to_vec(), std::time::Duration::ZERO),
            ("/c", "text/html", titled("C").into_bytes(), SLOW),
            ("/d", "text/html", titled("D").into_bytes(), std::time::Duration::ZERO),
        ]) else {
            eprintln!("could not start the test server");
            return 1;
        };
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async move {
            let compositor = Arc::new(DefaultCompositor::default());
            let mut engine: GosubEngine<TileConfig<F>> =
                GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::clone(&compositor));
            if let Err(e) = engine.settings().set("security.renderer_process", Setting::Bool(true)) {
                eprintln!("could not enable the renderer process: {e}");
                return 1;
            }
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            if engine.renderer_pool().is_none() {
                if !cfg!(feature = "cairo-tiles") {
                    eprintln!("no forked rasterizer compiled in (engine feature `cairo-tiles`); nothing to spawn");
                    return 2;
                }
                // The pages would be rendered in process instead.
                eprintln!("the renderer process did not start");
                return 1;
            }
            let places = Arc::new(gosub_engine::places::MemoryPlaces::default());
            let mut events = engine.subscribe_events();
            let services = ZoneServices {
                places: Some(places.clone()),
                ..ZoneServices::default()
            };
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let Ok(tab) = zone.tab_builder().create().await else {
                eprintln!("could not create a tab");
                return 1;
            };
            let _ = tab
                .send(TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                })
                .await;
            let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;

            for (path, title) in [("/a", "Same"), ("/b", "Same"), ("/c", "C"), ("/d", "D")] {
                if tab.navigate(format!("http://127.0.0.1:{port}{path}")).await.is_err() {
                    eprintln!("navigate to {path} failed");
                    return 1;
                }
                // Until a published snapshot has this page's entry titled.
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
                let mut last = None;
                loop {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    match tokio::time::timeout(remaining, events.recv()).await {
                        Ok(Ok(EngineEvent::Navigation {
                            event: NavigationEvent::HistoryChanged { history },
                            ..
                        })) => {
                            let current = history.current.and_then(|id| history.entries.get(id.0)).cloned();
                            let done = current
                                .as_ref()
                                .is_some_and(|e| e.url.path() == path && e.title.as_deref() == Some(title));
                            last = current;
                            if done {
                                break;
                            }
                        }
                        Ok(Ok(EngineEvent::Navigation {
                            event: NavigationEvent::Failed { error, .. },
                            ..
                        })) => {
                            eprintln!("navigation to {path} failed: {error}");
                            return 1;
                        }
                        Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                        _ => {
                            eprintln!("no published history entry for {path} with its title; last: {last:?}");
                            return 1;
                        }
                    }
                }
                println!("history entry for {path} titled from the renderer");
            }
            // Each page visited once, under its own title: the late title is
            // not a second visit.
            use gosub_engine::places::Places as _;
            let visits = places.query_visited("", 10);
            let once = |path: &str| {
                visits
                    .iter()
                    .any(|v| v.url.ends_with(path) && v.visit_count == 1 && v.title == "Same")
            };
            if !once("/a") || !once("/b") {
                eprintln!("expected /a and /b visited once each, titled: {visits:?}");
                return 1;
            }
            println!("each page counted as one visit, with its title");

            // Back to /c, whose load takes a while: the cursor is on /c's entry
            // at once, and /d is still the document shown. A full render of /d
            // meanwhile (a new viewport) reports "D" again, which belongs to
            // /d's entry and must not land on /c's.
            let _ = tab.send(TabCommand::GoBack).await;
            let _ = tab
                .send(TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 1024,
                    height: 600,
                })
                .await;
            let watch = tokio::time::Instant::now() + SLOW - std::time::Duration::from_millis(500);
            loop {
                let remaining = watch.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, events.recv()).await {
                    Ok(Ok(EngineEvent::Navigation {
                        event: NavigationEvent::HistoryChanged { history },
                        ..
                    })) => {
                        if let Some(c) = history.entries.iter().find(|e| e.url.path() == "/c") {
                            if c.title.as_deref() == Some("D") {
                                eprintln!("the shown page's title landed on the entry being traversed to: {c:?}");
                                return 1;
                            }
                        }
                    }
                    Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    _ => break,
                }
            }
            println!("a title reported during a traversal stays with its own entry");
            engine.close_zone(zone).await;
            let _ = engine.shutdown().await;
            0
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the renderer process exists only on Linux");
        2
    }
}

/// The engine's own pages under renderer isolation, on the null backend an
/// isolated embedder uses: drawn in the broker, with the forked rasterizer, and
/// never sent to a renderer. A tab that goes from a web page to one leaves its
/// renderer. HTML handed over with `LoadHtml` is the embedder's page, also at an
/// `about:` address: the broker does not parse it, its renderer does.
fn engine_internal_pages<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{EngineEvent, NavigationEvent, TabCommand};
        use gosub_engine::GosubEngine;
        use gosub_interface::font_system::Confinement;
        use gosub_render_pipeline::render::backend::ExternalHandle;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        if !matches!(F::confinement(), Confinement::Full) {
            eprintln!("engine-internal-pages needs a Full-tier font system");
            return 2;
        }
        let page = "<html><head><title>Web</title></head><body><p>a web page</p></body></html>";
        let Ok(port) = serve_routes(vec![(
            "/",
            "text/html",
            page.as_bytes().to_vec(),
            std::time::Duration::ZERO,
        )]) else {
            eprintln!("could not start the test server");
            return 1;
        };
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async move {
            let compositor = Arc::new(DefaultCompositor::default());
            let mut engine: GosubEngine<TileConfig<F>> =
                GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::clone(&compositor));
            if let Err(e) = engine.settings().set("security.renderer_process", Setting::Bool(true)) {
                eprintln!("could not enable the renderer process: {e}");
                return 1;
            }
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            let Some(pool) = engine.renderer_pool().cloned() else {
                if !cfg!(feature = "cairo-tiles") {
                    eprintln!("no forked rasterizer compiled in (engine feature `cairo-tiles`); nothing to spawn");
                    return 2;
                }
                eprintln!("the renderer pool did not start");
                return 1;
            };
            // How many tabs the renderers hold between them.
            let placed = || pool.snapshot().iter().map(|r| r.tabs).sum::<usize>();
            let mut events = engine.subscribe_events();
            let Ok(mut zone) = engine.zone_builder().create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);

            // Each internal page in a tab of its own: no frame of an earlier page to mistake for it.
            for url in ["gosub://help", "gosub://blank", "about:blank"] {
                let Ok(tab) = zone.tab_builder().create().await else {
                    eprintln!("could not create a tab");
                    return 1;
                };
                let _ = tab
                    .send(TabCommand::SetViewport {
                        x: 0,
                        y: 0,
                        width: 800,
                        height: 600,
                    })
                    .await;
                let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;
                if tab.navigate(url).await.is_err() {
                    eprintln!("navigate to {url} failed");
                    return 1;
                }
                let frame = loop {
                    if tokio::time::Instant::now() >= deadline {
                        eprintln!("{url}: no tile frame");
                        return 1;
                    }
                    match compositor.frame_for(tab.tab_id) {
                        Some(handle @ ExternalHandle::TileCache { .. }) => break handle,
                        _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                    }
                };
                let ExternalHandle::TileCache { tiles, page_height, .. } = frame else {
                    return 1;
                };
                // the blank pages have nothing to draw
                if url == "gosub://help" && (page_height <= 0.0 || tiles.is_empty()) {
                    eprintln!(
                        "{url}: an empty frame ({} tiles, page height {page_height})",
                        tiles.len()
                    );
                    return 1;
                }
                if placed() != 0 {
                    eprintln!("{url} went to a renderer: {:?}", pool.snapshot());
                    return 1;
                }
                println!("{url}: drawn here, {} tiles, no renderer", tiles.len());
            }

            let Ok(tab) = zone.tab_builder().create().await else {
                eprintln!("could not create a tab");
                return 1;
            };
            let _ = tab
                .send(TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 600,
                })
                .await;
            let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;
            // Whether `want` came to hold before the deadline.
            async fn wait_for(deadline: tokio::time::Instant, want: impl Fn() -> bool) -> bool {
                while tokio::time::Instant::now() < deadline {
                    if want() {
                        return true;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                false
            }

            // A web page places the tab in its site's renderer; an internal page after it takes
            // the tab out again.
            if tab.navigate(format!("http://127.0.0.1:{port}/")).await.is_err() {
                eprintln!("navigate to the web page failed");
                return 1;
            }
            if !wait_for(deadline, || placed() == 1).await {
                eprintln!("the web page did not go to a renderer: {:?}", pool.snapshot());
                return 1;
            }
            if tab.navigate("gosub://blank").await.is_err() {
                eprintln!("navigate to gosub://blank failed");
                return 1;
            }
            if !wait_for(deadline, || placed() == 0).await {
                eprintln!(
                    "an internal page left the tab in the web page's renderer: {:?}",
                    pool.snapshot()
                );
                return 1;
            }
            println!("an internal page after a web page lets go of its renderer");

            // `LoadHtml` at an `about:` address: the broker keeps only the source, so the entry
            // is committed untitled and the renderer draws the page.
            let _ = tab
                .send(TabCommand::LoadHtml {
                    html: "<html><head><title>Embedder page</title></head><body><p>x</p></body></html>".into(),
                    base_url: "about:blank".into(),
                    failed_nav_id: None,
                })
                .await;
            let committed = loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, events.recv()).await {
                    Ok(Ok(EngineEvent::Navigation {
                        tab_id,
                        event: NavigationEvent::HistoryChanged { history },
                    })) if tab_id == tab.tab_id => {
                        let current = history.current.and_then(|id| history.entries.get(id.0)).cloned();
                        if let Some(entry) = current.filter(|e| e.url.as_str() == "about:blank") {
                            break entry;
                        }
                    }
                    Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    _ => {
                        eprintln!("no history entry for the LoadHtml page");
                        return 1;
                    }
                }
            };
            if committed.title.is_some() {
                eprintln!("LoadHtml at about:blank was parsed in the broker: {committed:?}");
                return 1;
            }
            if !wait_for(deadline, || placed() == 1).await {
                eprintln!(
                    "LoadHtml at about:blank did not go to a renderer: {:?}",
                    pool.snapshot()
                );
                return 1;
            }
            println!("LoadHtml at about:blank goes to a renderer");

            engine.close_zone(zone).await;
            let _ = engine.shutdown().await;
            0
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the renderer process exists only on Linux");
        2
    }
}

fn engine_renderer_slow_image<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{EngineEvent, NavigationEvent, TabCommand};

        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_interface::font_system::Confinement;
        use gosub_render_pipeline::render::backend::ExternalHandle;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        if !matches!(F::confinement(), Confinement::Full) {
            eprintln!("engine-renderer-slow-image needs a Full-tier font system");
            return 2;
        }
        const IMAGE_DELAY: std::time::Duration = std::time::Duration::from_secs(3);
        let page = "<html><body style=\"margin:0\"><p>text</p><img src=\"/slow.png\" width=\"64\" height=\"64\"></body></html>";
        let Ok(port) = serve_routes(vec![
            ("/", "text/html", page.as_bytes().to_vec(), std::time::Duration::ZERO),
            ("/slow.png", "image/png", SAMPLE_PNG.to_vec(), IMAGE_DELAY),
        ]) else {
            eprintln!("could not start the test server");
            return 1;
        };

        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async move {
            let compositor = Arc::new(DefaultCompositor::default());
            let mut engine: GosubEngine<TileConfig<F>> =
                GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::clone(&compositor));
            if let Err(e) = engine.settings().set("security.renderer_process", Setting::Bool(true)) {
                eprintln!("could not enable the renderer process: {e}");
                return 1;
            }
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            if engine.renderer_pool().is_none() {
                if !cfg!(feature = "cairo-tiles") {
                    eprintln!("no forked rasterizer compiled in (engine feature `cairo-tiles`); nothing to spawn");
                    return 2;
                }
                // The pages would be rendered in process instead.
                eprintln!("the renderer process did not start");
                return 1;
            }
            // The firehose says what each render was for.
            let mut firehose = gosub_engine::telemetry::subscribe();

            let mut events = engine.subscribe_events();
            let services = ZoneServices::default();
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let Ok(tab) = zone.tab_builder().create().await else {
                eprintln!("could not create a tab");
                return 1;
            };
            let _ = tab
                .send(TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                })
                .await;
            let started = tokio::time::Instant::now();
            if tab.navigate(format!("http://127.0.0.1:{port}/")).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, events.recv()).await {
                    Ok(Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    })) => break,
                    Ok(Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    })) => {
                        eprintln!("navigation failed: {error}");
                        return 1;
                    }
                    Ok(Ok(_)) => continue,
                    _ => {
                        eprintln!("timed out waiting for the navigation");
                        return 1;
                    }
                }
            }
            let first_frame = loop {
                if tokio::time::Instant::now() >= deadline {
                    eprintln!("timed out waiting for the first frame");
                    return 1;
                }
                if matches!(compositor.frame_for(tab.tab_id), Some(ExternalHandle::TileCache { .. })) {
                    break started.elapsed();
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            };
            if first_frame >= IMAGE_DELAY {
                eprintln!("the first frame waited for the image: {first_frame:?} (image delay {IMAGE_DELAY:?})");
                return 1;
            }
            println!("first frame after {first_frame:?}, before the image could have arrived");

            // Then the image lands and the tab renders again - for that reason.
            let again = tokio::time::Instant::now() + IMAGE_DELAY + std::time::Duration::from_secs(5);
            let mut navigates = 0usize;
            let mut reasons: Vec<String> = Vec::new();
            let mut rerendered_for_media = false;
            // The invalidation alone is not the render: a navigate must follow it.
            let mut painted_after_media = false;
            while tokio::time::Instant::now() < again {
                let remaining = again.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, firehose.recv()).await {
                    Ok(Ok(event)) => {
                        if event.kind == "tab.invalidate" {
                            let reason = event.data["reason"].as_str().unwrap_or("?").to_string();
                            if reason == "remote-media" {
                                rerendered_for_media = true;
                            }
                            reasons.push(reason);
                        }
                        // The render the image triggers: a media pass where a
                        // resident renderer retains the page, a full navigate
                        // where it falls back to one.
                        let render = event.kind == "remote.navigate" || event.kind == "remote.media";
                        if render {
                            navigates += 1;
                            if rerendered_for_media {
                                painted_after_media = true;
                                break;
                            }
                        }
                    }
                    // Missed events while slow to read: the deadline still bounds the wait.
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    _ => break,
                }
            }
            println!("renders: {navigates}; invalidations: {reasons:?}");
            if !painted_after_media {
                eprintln!("the tab never re-rendered for the late image (invalidations: {reasons:?})");
                return 1;
            }

            engine.close_zone(zone).await;
            if engine.shutdown().await.is_err() {
                eprintln!("engine shutdown failed");
                return 1;
            }
            0
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the renderer process exists only on Linux");
        2
    }
}

/// A tab's disabled cache holds for what a renderer process loads through the broker: an
/// image fresh in the cache is asked for again by a tab with its cache disabled.
fn engine_renderer_cache_disabled<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{EngineEvent, NavigationEvent, ResourceEvent, TabCommand};

        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_interface::font_system::Confinement;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        if !matches!(F::confinement(), Confinement::Full) {
            eprintln!("engine-renderer-cache-disabled needs a Full-tier font system");
            return 2;
        }
        let Ok((port, seen)) = serve_cacheable() else {
            eprintln!("could not start the test server");
            return 1;
        };
        let asked = || seen.lock().iter().filter(|p| *p == "/i.png").count();
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async {
            let mut engine: GosubEngine<TileConfig<F>> = GosubEngine::new(
                None,
                Arc::new(NullBackend::new()),
                Arc::new(DefaultCompositor::default()),
            );
            if let Err(e) = engine.settings().set("security.renderer_process", Setting::Bool(true)) {
                eprintln!("could not enable the renderer process: {e}");
                return 1;
            }
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            if engine.renderer_pool().is_none() {
                if !cfg!(feature = "cairo-tiles") {
                    eprintln!("no forked rasterizer compiled in (engine feature `cairo-tiles`); nothing to spawn");
                    return 2;
                }
                // The pages would be rendered in process, and their loads pass as well.
                eprintln!("the renderer process did not start");
                return 1;
            }
            let mut events = engine.subscribe_events();
            let mut resources = engine.subscribe_resource_events();
            let services = ZoneServices::default();
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let page = format!("http://127.0.0.1:{port}/img");
            // Opens `page` in a new tab, its cache disabled or not, then waits for that tab to
            // have loaded the image, from the server or from the cache, and for it to be asked
            // for `want` times, or for a while when it should not be asked again.
            let mut open = async |disabled: bool, want: usize| -> Result<usize, String> {
                let tab = zone.tab_builder().create().await.map_err(|e| format!("tab: {e:?}"))?;
                let id = tab.tab_id;
                for command in [
                    TabCommand::SetViewport {
                        x: 0,
                        y: 0,
                        width: 800,
                        height: 600,
                    },
                    TabCommand::ResumeDrawing { fps: 30 },
                    TabCommand::SetCacheDisabled { disabled },
                ] {
                    tab.send(command).await.map_err(|e| format!("send: {e:?}"))?;
                }
                tab.navigate(page.clone())
                    .await
                    .map_err(|e| format!("navigate: {e:?}"))?;
                let wait = async {
                    loop {
                        if let Ok(EngineEvent::Navigation {
                            tab_id,
                            event: NavigationEvent::Finished { .. },
                        }) = events.recv().await
                        {
                            if tab_id == id {
                                return;
                            }
                        }
                    }
                };
                tokio::time::timeout(std::time::Duration::from_secs(30), wait)
                    .await
                    .map_err(|_| "the page did not load".to_string())?;
                // the count alone also holds when this tab's renderer never loads the image
                let image = async {
                    loop {
                        match resources.recv().await {
                            Ok(update) if update.tab_id == id => {
                                if let ResourceEvent::Finished { url, .. } = &update.event {
                                    if url.path() == "/i.png" {
                                        return;
                                    }
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                std::future::pending::<()>().await;
                            }
                            _ => {}
                        }
                    }
                };
                tokio::time::timeout(std::time::Duration::from_secs(10), image)
                    .await
                    .map_err(|_| "the tab did not load the image".to_string())?;
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
                while asked() < want && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                // A renderer asks for an image after the load has finished: room for one that
                // should not be asked for to show up.
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                Ok(asked())
            };

            // A tab apiece: the cache is the zone's, so another tab finds the image in it.
            let steps = [
                ("first load", false, 1),
                ("another tab, from the cache", false, 1),
                ("a tab with its cache disabled", true, 2),
            ];
            for (what, disabled, want) in steps {
                match open(disabled, want).await {
                    Ok(n) if n == want => {}
                    Ok(n) => {
                        eprintln!(
                            "{what}: the image was asked for {n} times in all, not {want} (asked: {:?})",
                            seen.lock()
                        );
                        return 1;
                    }
                    Err(e) => {
                        eprintln!("{what}: {e}");
                        return 1;
                    }
                }
            }

            engine.close_zone(zone).await;
            if engine.shutdown().await.is_err() {
                eprintln!("engine shutdown failed");
                return 1;
            }
            0
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the renderer process exists only on Linux");
        2
    }
}

/// A renderer process loads a page's images again for every document of a tab, as in process:
/// a reload of the same URL in the same tab asks the broker, so the HTTP cache decides - a fresh
/// image comes from the cache, also on a hard reload, while a `no-store` image and a tab with its
/// cache disabled go to the server.
fn engine_renderer_reload_media<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{EngineEvent, NavigationEvent, ResourceEvent, TabCommand};

        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_interface::font_system::Confinement;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        if !matches!(F::confinement(), Confinement::Full) {
            eprintln!("engine-renderer-reload-media needs a Full-tier font system");
            return 2;
        }
        let Ok((port, seen)) = serve_cacheable() else {
            eprintln!("could not start the test server");
            return 1;
        };
        let asked = |path: &str| seen.lock().iter().filter(|p| *p == path).count();
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async {
            let mut engine: GosubEngine<TileConfig<F>> = GosubEngine::new(
                None,
                Arc::new(NullBackend::new()),
                Arc::new(DefaultCompositor::default()),
            );
            if let Err(e) = engine.settings().set("security.renderer_process", Setting::Bool(true)) {
                eprintln!("could not enable the renderer process: {e}");
                return 1;
            }
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            if engine.renderer_pool().is_none() {
                if !cfg!(feature = "cairo-tiles") {
                    eprintln!("no forked rasterizer compiled in (engine feature `cairo-tiles`); nothing to spawn");
                    return 2;
                }
                eprintln!("the renderer process did not start");
                return 1;
            }
            let mut events = engine.subscribe_events();
            let mut resources = engine.subscribe_resource_events();
            let services = ZoneServices::default();
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let tab = match zone.tab_builder().create().await {
                Ok(tab) => tab,
                Err(e) => {
                    eprintln!("could not create a tab: {e:?}");
                    return 1;
                }
            };
            let id = tab.tab_id;
            for command in [
                TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 600,
                },
                TabCommand::ResumeDrawing { fps: 30 },
            ] {
                if tab.send(command).await.is_err() {
                    eprintln!("could not set the tab up");
                    return 1;
                }
            }
            let page = format!("http://127.0.0.1:{port}/img");
            let no_store = format!("http://127.0.0.1:{port}/nsimg");
            // Sends `commands`, then waits for the page to load, for its renderer to load `image`
            // through the broker (from the server or from the cache), and for the server to have
            // been asked for `image` `want` times, or for a while when it should not be asked.
            let mut step = async |commands: Vec<TabCommand>, image: &str, want: usize| -> Result<usize, String> {
                // what is left of the step before is not this one's
                while events.try_recv().is_ok() {}
                while resources.try_recv().is_ok() {}
                for command in commands {
                    tab.send(command).await.map_err(|e| format!("send: {e:?}"))?;
                }
                let wait = async {
                    loop {
                        if let Ok(EngineEvent::Navigation {
                            tab_id,
                            event: NavigationEvent::Finished { .. },
                        }) = events.recv().await
                        {
                            if tab_id == id {
                                return;
                            }
                        }
                    }
                };
                tokio::time::timeout(std::time::Duration::from_secs(30), wait)
                    .await
                    .map_err(|_| "the page did not load".to_string())?;
                let loaded = async {
                    loop {
                        match resources.recv().await {
                            Ok(update) if update.tab_id == id => {
                                if let ResourceEvent::Finished { url, .. } = &update.event {
                                    if url.path() == image {
                                        return;
                                    }
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                std::future::pending::<()>().await;
                            }
                            _ => {}
                        }
                    }
                };
                tokio::time::timeout(std::time::Duration::from_secs(10), loaded)
                    .await
                    .map_err(|_| "the renderer did not ask for the image".to_string())?;
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
                while asked(image) < want && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                // room for a request that should not happen to show up
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                Ok(asked(image))
            };

            let navigate = |url: &str| vec![TabCommand::Navigate { url: url.to_string() }];
            let steps = [
                ("first load", navigate(&page), "/i.png", 1),
                ("same URL again, from the cache", navigate(&page), "/i.png", 1),
                // skips the cache for the page alone (see `TabCommand::SetCacheDisabled`)
                (
                    "hard reload, image from the cache",
                    vec![TabCommand::Reload { ignore_cache: true }],
                    "/i.png",
                    1,
                ),
                ("an image not to be stored", navigate(&no_store), "/ns.png", 1),
                ("same URL again, not stored", navigate(&no_store), "/ns.png", 2),
                (
                    "cache disabled, same URL",
                    vec![
                        TabCommand::SetCacheDisabled { disabled: true },
                        TabCommand::Navigate { url: page.clone() },
                    ],
                    "/i.png",
                    2,
                ),
                (
                    "cache disabled, reload",
                    vec![TabCommand::Reload { ignore_cache: false }],
                    "/i.png",
                    3,
                ),
            ];
            for (what, commands, image, want) in steps {
                match step(commands, image, want).await {
                    Ok(n) if n == want => println!("{what}: {image} asked for {n} times in all"),
                    Ok(n) => {
                        eprintln!(
                            "{what}: {image} was asked for {n} times in all, not {want} (asked: {:?})",
                            seen.lock()
                        );
                        return 1;
                    }
                    Err(e) => {
                        eprintln!("{what}: {e}");
                        return 1;
                    }
                }
            }

            engine.close_zone(zone).await;
            if engine.shutdown().await.is_err() {
                eprintln!("engine shutdown failed");
                return 1;
            }
            0
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the renderer process exists only on Linux");
        2
    }
}

/// A page whose image is larger than one link frame (16 MiB) still renders: the
/// broker hands the body over as a sealed memfd, the renderer reads it under its
/// own sandbox, and the renderer lives. It used to fail the send, which ended the
/// exchange and crashed the site's renderer.
fn engine_renderer_large_image<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{EngineEvent, NavigationEvent, TabCommand};

        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_interface::font_system::Confinement;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        if !matches!(F::confinement(), Confinement::Full) {
            eprintln!("engine-renderer-large-image needs a Full-tier font system");
            return 2;
        }
        // A real PNG, padded past the frame cap: decoders stop at IEND.
        const IMAGE_LEN: usize = 20 * 1024 * 1024;
        let mut image = SAMPLE_PNG.to_vec();
        image.resize(IMAGE_LEN, 0);
        let page =
            "<html><body style=\"margin:0\"><p>text</p><img src=\"/big.png\" width=\"64\" height=\"64\"></body></html>";
        let Ok(port) = serve_routes(vec![
            ("/", "text/html", page.as_bytes().to_vec(), std::time::Duration::ZERO),
            ("/big.png", "image/png", image, std::time::Duration::ZERO),
        ]) else {
            eprintln!("could not start the test server");
            return 1;
        };

        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async move {
            let compositor = Arc::new(DefaultCompositor::default());
            let mut engine: GosubEngine<TileConfig<F>> =
                GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::clone(&compositor));
            if let Err(e) = engine.settings().set("security.renderer_process", Setting::Bool(true)) {
                eprintln!("could not enable the renderer process: {e}");
                return 1;
            }
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            if engine.renderer_pool().is_none() {
                if !cfg!(feature = "cairo-tiles") {
                    eprintln!("no forked rasterizer compiled in (engine feature `cairo-tiles`); nothing to spawn");
                    return 2;
                }
                // The pages would be rendered in process instead.
                eprintln!("the renderer process did not start");
                return 1;
            }
            let mut firehose = gosub_engine::telemetry::subscribe();
            let mut events = engine.subscribe_events();
            let services = ZoneServices::default();
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let Ok(tab) = zone.tab_builder().create().await else {
                eprintln!("could not create a tab");
                return 1;
            };
            let _ = tab
                .send(TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                })
                .await;
            if tab.navigate(format!("http://127.0.0.1:{port}/")).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;

            // The image served to the renderer, then a render after it, and no crash.
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            let (mut served, mut rendered_after) = (None, false);
            while tokio::time::Instant::now() < deadline && !rendered_after {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                tokio::select! {
                    event = events.recv() => match event {
                        Ok(EngineEvent::RendererCrashed { error, .. }) => {
                            eprintln!("the renderer crashed: {error}");
                            return 1;
                        }
                        Ok(EngineEvent::Navigation { event: NavigationEvent::Failed { error, .. }, .. }) => {
                            eprintln!("navigation failed: {error}");
                            return 1;
                        }
                        _ => {}
                    },
                    event = firehose.recv() => match event {
                        Ok(event) if event.kind == "remote.resource"
                            && event.data["url"].as_str().is_some_and(|u| u.ends_with("/big.png"))
                            && event.data["outcome"] == "served" => {
                            served = event.data["bytes"].as_u64();
                        }
                        Ok(event) if served.is_some()
                            && (event.kind == "remote.navigate" || event.kind == "remote.media") => {
                            rendered_after = true;
                        }
                        _ => {}
                    },
                    _ = tokio::time::sleep(remaining) => break,
                }
            }
            println!("image served to the renderer: {served:?} bytes; rendered after it: {rendered_after}");
            if served != Some(IMAGE_LEN as u64) {
                eprintln!("the {IMAGE_LEN}-byte image never reached the renderer");
                return 1;
            }
            if !rendered_after {
                eprintln!("no render followed the large image");
                return 1;
            }

            engine.close_zone(zone).await;
            if engine.shutdown().await.is_err() {
                eprintln!("engine shutdown failed");
                return 1;
            }
            0
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the renderer process exists only on Linux");
        2
    }
}

/// Standard base64 (RFC 4648, padded); enough for a `data:` URI in a test.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, &b)| acc | (u32::from(b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A long session in one resident renderer: many navigations with fresh
/// images each, many scroll passes, many tabs opened and closed. Memory must
/// level off rather than grow with every page, and the process must not
/// leave zombies behind when its tabs go.
fn renderer_soak<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::fork_server::client::{ForkServer, PageTile};
        use gosub_engine::fork_server::pool::{memory_of, RendererPool};
        use gosub_engine::fork_server::protocol::ConfinementTier;
        use gosub_engine::tab::TabId;
        use gosub_engine::zone::ZoneId;

        let rounds: usize = std::env::args().nth(3).and_then(|a| a.parse().ok()).unwrap_or(120);
        // Image edge in px per round (argv[4]). Big enough that the rounds
        // together decode several times the growth ceiling below (640 px is
        // 1.6 MiB of pixels, 120 rounds near 200 MiB): a media cache that
        // never trims, or a page that is retained rather than replaced,
        // crosses it; with tiny images nothing could.
        let image_px: usize = std::env::args().nth(4).and_then(|a| a.parse().ok()).unwrap_or(640);
        let server = match ForkServer::spawn() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("could not spawn the fork server: {e}");
                return 1;
            }
        };
        if !matches!(server.confinement(), ConfinementTier::Full) {
            eprintln!("renderer-soak needs the Full tier, got {:?}", server.confinement());
            return 2;
        }
        let fork_server_pid = server.pid().unwrap_or(0);
        let pool = RendererPool::new(Arc::new(parking_lot::Mutex::new(server)), None);
        let (zone, tab) = (ZoneId::new(), TabId::new());
        let loader = gosub_engine::net::resource_loader::NoResourceLoader;
        let site = "https://soak.test";
        let tab_name = tab.to_string();

        // A page with a unique inline image per round, so nothing is served
        // from a cache: every navigation decodes new pixels. 200x200 RGBA.
        let page_for = |round: usize| -> String {
            let mut png = Vec::new();
            {
                use image::ImageEncoder;
                let pixels: Vec<u8> = (0..image_px * image_px)
                    .flat_map(|i| [((i + round) % 251) as u8, (round % 200) as u8, (i % 7) as u8, 255])
                    .collect();
                let encoder = image::codecs::png::PngEncoder::new(&mut png);
                let _ = encoder.write_image(
                    &pixels,
                    image_px as u32,
                    image_px as u32,
                    image::ExtendedColorType::Rgba8,
                );
            }
            let data = base64(&png);
            format!(
                "<html><body style=\"margin:0\"><h1>round {round}</h1><img src=\"data:image/png;base64,{data}\" width=\"200\" height=\"200\">\
                 <div style=\"height:4000px;background:#eee\">{}</div></body></html>",
                "lorem ipsum ".repeat(round % 40 + 1)
            )
        };

        let mut pid = 0;
        let mut rss_after_warmup = 0u64;
        let warmup = (rounds / 5).max(5);
        for round in 0..rounds {
            let renderer = match pool.renderer_for(zone, site, tab) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("round {round}: no renderer: {e}");
                    return 1;
                }
            };
            let mut renderer = renderer.lock();
            if pid != 0 && renderer.pid() != pid {
                eprintln!(
                    "round {round}: the renderer was replaced (pid {pid} -> {})",
                    renderer.pid()
                );
                return 1;
            }
            pid = renderer.pid();
            let html = page_for(round);
            let mut memory = gosub_engine::fork_server::client::TileMemory::default();
            let page = match renderer.navigate(
                &html,
                &format!("{site}/{round}"),
                &tab_name,
                (1280.0, 720.0),
                (0.0, 0.0),
                &loader,
                &memory,
                None,
            ) {
                Ok(page) => page,
                Err(e) => {
                    eprintln!("round {round}: navigate failed: {e}");
                    return 1;
                }
            };
            memory.replace_with(page.tiles.iter().map(PageTile::keep));
            // Scroll down and back: passes, evictions, re-ships.
            for y in [1500.0, 3000.0, 0.0] {
                match renderer.scroll(&tab_name, (0.0, y), &loader, &memory) {
                    Ok(page) => memory.apply_pass(&page.evicted, page.tiles.iter().map(PageTile::keep)),
                    Err(e) => {
                        eprintln!("round {round}: scroll failed: {e}");
                        return 1;
                    }
                }
            }
            if round + 1 == warmup {
                // Unreadable memory would read as zero growth: a pass that proves nothing.
                let Some((rss, _)) = memory_of(pid) else {
                    eprintln!("cannot read the renderer's memory from /proc/{pid}");
                    return 1;
                };
                rss_after_warmup = rss;
                println!(
                    "after {warmup} rounds: renderer pid {pid} rss {} MiB",
                    rss_after_warmup / 1024
                );
            } else if (round + 1) % 50 == 0 {
                let (rss, data) = memory_of(pid).unwrap_or((0, 0));
                println!(
                    "round {:>4}: rss {:>4} MiB  data {:>4} MiB",
                    round + 1,
                    rss / 1024,
                    data / 1024
                );
            }
        }
        let Some((rss_end, data_end)) = memory_of(pid) else {
            eprintln!("cannot read the renderer's memory from /proc/{pid}");
            return 1;
        };
        println!(
            "after {rounds} rounds: rss {} MiB, data {} MiB (grew {} MiB since round {warmup})",
            rss_end / 1024,
            data_end / 1024,
            rss_end.saturating_sub(rss_after_warmup) / 1024
        );
        // Every round decodes a fresh 160 KB image and lays out a new page;
        // retained state must be replaced, not accumulated. 64 MiB of slack
        // covers allocator fragmentation and the tile cache.
        const MAX_GROWTH_KB: u64 = 64 * 1024;
        if rss_end.saturating_sub(rss_after_warmup) > MAX_GROWTH_KB {
            eprintln!(
                "renderer memory keeps growing: {} MiB -> {} MiB over {} rounds",
                rss_after_warmup / 1024,
                rss_end / 1024,
                rounds - warmup
            );
            return 1;
        }

        // Many tabs on one site, opened and closed: the process is shared,
        // survives, and is gone - reaped, not a zombie - once the last leaves.
        let extra: Vec<TabId> = (0..30).map(|_| TabId::new()).collect();
        for t in &extra {
            let renderer = match pool.renderer_for(zone, site, *t) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("could not add a tab: {e}");
                    return 1;
                }
            };
            let mut renderer = renderer.lock();
            if renderer
                .navigate(
                    "<p>tab</p>",
                    &format!("{site}/tab"),
                    &t.to_string(),
                    (640.0, 480.0),
                    (0.0, 0.0),
                    &loader,
                    &Default::default(),
                    None,
                )
                .is_err()
            {
                eprintln!("a tab's render failed");
                return 1;
            }
        }
        if pool.snapshot().first().map(|r| r.tabs) != Some(31) {
            eprintln!("expected 31 tabs on one renderer, got {:?}", pool.snapshot());
            return 1;
        }
        for t in &extra {
            pool.release(*t);
        }
        pool.release(tab);
        if !pool.snapshot().is_empty() {
            eprintln!("renderer should be gone after its last tab: {:?}", pool.snapshot());
            return 1;
        }
        // Give the exit a moment, then look for zombies among the fork
        // server's children (the pid-namespace anchor is a live child; fine).
        std::thread::sleep(std::time::Duration::from_millis(300));
        pool.fork_server().lock().reap_exited();
        let children = std::fs::read_to_string(format!("/proc/{fork_server_pid}/task/{fork_server_pid}/children"))
            .unwrap_or_default();
        let zombies: Vec<&str> = children
            .split_whitespace()
            .filter(|child| {
                std::fs::read_to_string(format!("/proc/{child}/stat"))
                    .ok()
                    .and_then(|stat| stat.rsplit(')').next().map(|rest| rest.trim_start().starts_with('Z')))
                    .unwrap_or(false)
            })
            .collect();
        if !zombies.is_empty() {
            eprintln!("zombie renderers under the fork server: {zombies:?}");
            return 1;
        }
        println!("30 tabs came and went on one renderer; no zombies under fork server {fork_server_pid}");

        pool.shutdown_all();
        pool.fork_server().lock().shutdown();
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the fork server exists only on Linux");
        2
    }
}

/// The firehose names pages in normalized form (`https://example.com/`).
#[cfg(target_os = "linux")]
fn same_page(reported: Option<&str>, asked: &str) -> bool {
    match (
        reported.and_then(|r| url::Url::parse(r).ok()),
        url::Url::parse(asked).ok(),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Not a test - a tool: the whole engine with every isolation setting on,
/// one tab navigating real sites (argv[3..], or a built-in image-heavy set)
/// in turn, reporting per site what it cost and what it took to render, and
/// at the end what the renderer processes hold. Exit 1 only if a renderer
/// crashed or a page could not be rendered out of process.
fn engine_soak<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::events::{EngineEvent, NavigationEvent, TabCommand};

        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_render_pipeline::render::backend::ExternalHandle;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        let mut urls: Vec<String> = std::env::args().skip(3).collect();
        if urls.is_empty() {
            urls = [
                "https://en.wikipedia.org/wiki/Main_Page",
                "https://www.bbc.com/news",
                "https://www.theverge.com",
                "https://www.nasa.gov",
                "https://commons.wikimedia.org/wiki/Main_Page",
                "https://news.ycombinator.com",
                "https://www.reddit.com/r/pics/",
                "https://unsplash.com",
            ]
            .into_iter()
            .map(String::from)
            .collect();
        }

        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async move {
            let compositor = Arc::new(DefaultCompositor::default());
            let mut engine: GosubEngine<TileConfig<F>> =
                GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::clone(&compositor));
            for key in [
                "security.network_process",
                "security.image_decoder_process",
                "security.renderer_process",
            ] {
                if let Err(e) = engine.settings().set(key, Setting::Bool(true)) {
                    eprintln!("could not enable {key}: {e}");
                    return 1;
                }
            }
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            let Some(pool) = engine.renderer_pool().cloned() else {
                if !cfg!(feature = "cairo-tiles") {
                    eprintln!("no forked rasterizer compiled in (engine feature `cairo-tiles`); nothing to spawn");
                    return 2;
                }
                eprintln!("renderer isolation did not start (font system tier?)");
                return 1;
            };
            let mut firehose = gosub_engine::telemetry::subscribe();
            let mut events = engine.subscribe_events();

            let services = ZoneServices::default();
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let Ok(tab) = zone.tab_builder().create().await else {
                eprintln!("could not create a tab");
                return 1;
            };
            let _ = tab
                .send(TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                })
                .await;
            let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;

            println!(
                "{:<44} {:>7} {:>7} {:>5} {:>6} {:>8} {:>7} {:>7}  notes",
                "site", "nav ms", "frame", "tiles", "loads", "KiB", "rndr ms", "rss MiB"
            );
            let mut crashes = 0usize;
            let mut unrendered = 0usize;
            for url in &urls {
                let started = tokio::time::Instant::now();
                let mut notes: Vec<String> = Vec::new();
                if tab.navigate(url.clone()).await.is_err() {
                    println!("{url:<44} navigate refused");
                    continue;
                }
                // The navigation, on a clock.
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(40);
                let mut nav_ms: Option<u128> = None;
                // Where the navigation ended (redirects): the renderer reports that URL.
                let mut page_url = url.clone();
                loop {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        notes.push("navigation timed out".into());
                        break;
                    }
                    match tokio::time::timeout(remaining, events.recv()).await {
                        Ok(Ok(EngineEvent::Navigation {
                            event: NavigationEvent::Finished { url: finished, .. },
                            ..
                        })) => {
                            nav_ms = Some(started.elapsed().as_millis());
                            page_url = finished.to_string();
                            break;
                        }
                        Ok(Ok(EngineEvent::Navigation {
                            event: NavigationEvent::Failed { error, .. },
                            ..
                        })) => {
                            notes.push(format!("navigation failed: {error}"));
                            break;
                        }
                        Ok(Ok(EngineEvent::RendererCrashed { site, error, .. })) => {
                            crashes += 1;
                            notes.push(format!("RENDERER CRASHED ({site}: {error})"));
                        }
                        Ok(Ok(_)) => continue,
                        _ => break,
                    }
                }
                // The page's own out-of-process render, seen on the firehose
                // (`remote.navigate` names the page), then a grace period for
                // deferred images and the re-render they cause. The compositor
                // keeps showing the previous page until then, so its frame is
                // no signal on its own.
                let render_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
                let mut frame_ms: Option<u128> = None;
                let mut tiles = 0usize;
                let mut dump = std::env::var("GOSUB_SOAK_EVENTS").ok().and_then(|path| {
                    std::fs::OpenOptions::new().create(true).append(true).open(path).ok()
                });
                let (mut loads, mut bytes, mut renderer_us, mut navigates) = (0usize, 0usize, 0u64, 0usize);
                let mut grace_until: Option<tokio::time::Instant> = None;
                if nav_ms.is_some() {
                    loop {
                        let now = tokio::time::Instant::now();
                        let until = grace_until.unwrap_or(render_deadline);
                        if now >= until {
                            if grace_until.is_none() {
                                notes.push("no render within 60 s".into());
                            }
                            break;
                        }
                        let Ok(Ok(event)) = tokio::time::timeout(until - now, firehose.recv()).await else {
                            continue;
                        };
                        if let Some(file) = dump.as_mut() {
                            use std::io::Write as _;
                            let _ = writeln!(file, "{}", serde_json::json!({"ts_us": event.ts_us, "site": url, "kind": event.kind, "data": event.data}));
                        }
                        match event.kind.as_str() {
                            "net.load" => {
                                loads += 1;
                                bytes += event.data["bytes"].as_u64().unwrap_or(0) as usize;
                            }
                            "remote.navigate" | "remote.media" if same_page(event.data["url"].as_str(), &page_url) => {
                                navigates += 1;
                                if let Some(map) = event.data["renderer_us"].as_object() {
                                    renderer_us += map.values().filter_map(|v| v.as_u64()).sum::<u64>();
                                }
                                if frame_ms.is_none() {
                                    frame_ms = Some(started.elapsed().as_millis());
                                    grace_until = Some(tokio::time::Instant::now() + std::time::Duration::from_secs(3));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                // Drain the engine events that arrived meanwhile (crashes).
                while let Ok(event) = events.try_recv() {
                    if let EngineEvent::RendererCrashed { site, error, .. } = event {
                        crashes += 1;
                        notes.push(format!("RENDERER CRASHED ({site}: {error})"));
                    }
                }
                if let Some(ExternalHandle::TileCache { tiles: t, .. }) = compositor.frame_for(tab.tab_id) {
                    tiles = t.len();
                }
                if nav_ms.is_some() && navigates == 0 {
                    unrendered += 1;
                    notes.push("NOT RENDERED OUT OF PROCESS".into());
                } else if navigates > 1 {
                    notes.push(format!("{navigates} renders"));
                }
                let rss = pool
                    .snapshot()
                    .into_iter()
                    .filter_map(|r| r.rss_kb)
                    .max()
                    .map(|kb| (kb / 1024).to_string())
                    .unwrap_or_else(|| "-".into());
                // By characters: a byte index can split a non-ASCII URL from argv.
                let short = if url.chars().count() > 43 {
                    format!("{}…", url.chars().take(42).collect::<String>())
                } else {
                    url.clone()
                };
                println!(
                    "{short:<44} {:>7} {:>7} {tiles:>5} {loads:>6} {:>8} {:>7} {rss:>7}  {}",
                    nav_ms.map_or("-".into(), |v| v.to_string()),
                    frame_ms.map_or("-".into(), |v| v.to_string()),
                    bytes / 1024,
                    renderer_us / 1000,
                    notes.join("; ")
                );
            }

            println!();
            println!("renderers at the end:");
            for r in pool.snapshot() {
                println!(
                    "  pid {:>7}  {:<40} {} tab(s)  rss {} MiB  data {} MiB",
                    r.pid,
                    r.key.site,
                    r.tabs,
                    r.rss_kb.map_or(0, |kb| kb / 1024),
                    r.data_kb.map_or(0, |kb| kb / 1024)
                );
            }
            println!("crashes: {crashes}, pages not rendered out of process: {unrendered}");

            engine.close_zone(zone).await;
            let _ = engine.shutdown().await;
            i32::from(crashes > 0 || unrendered > 0)
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the renderer process exists only on Linux");
        2
    }
}

/// An HTTP server on an ephemeral port answering `routes` for as long as the
/// process lives, one connection at a time; unknown paths get a 404.
fn serve_routes(routes: Vec<Route>) -> std::io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]);
            let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
            // A route ending in `*` matches by prefix: a form submission's query
            // is the page's to compose.
            let route = routes
                .iter()
                .find(|(p, ..)| *p == path || p.strip_suffix('*').is_some_and(|prefix| path.starts_with(prefix)));
            let (status, content_type, body): (&str, &str, &[u8]) = match route {
                Some((_, content_type, body, delay)) => {
                    std::thread::sleep(*delay);
                    ("200 OK", content_type, body)
                }
                None => ("404 Not Found", "text/plain", b"no such route"),
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    Ok(port)
}

/// One route of [`serve_routes`]: path → (content type, body, delay before answering).
type Route = (&'static str, &'static str, Vec<u8>, std::time::Duration);

/// The escape audit in every process of a running engine: what an attacker
/// holding each child could still reach, measured from inside it after the
/// real spawn and lockdown. Exit 1 on any expectation violated or any role
/// that gave no report.
fn escape_audit<F: FontSystem + Default>() -> i32 {
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::decoder_process::client::ProcessImageDecoder;
        use gosub_engine::events::{EngineEvent, NavigationEvent, TabCommand};
        use gosub_engine::storage::{FileLocalStore, InMemorySessionStore, StorageService};
        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;
        use gosub_sandbox::audit::AuditReport;
        use parking_lot::Mutex;

        let seen: SeenRequests = Arc::new(Mutex::new(Vec::new()));
        let Ok(port) = serve_cookie_pages(Arc::clone(&seen)) else {
            eprintln!("could not start the test server");
            return 1;
        };
        let dir = std::env::temp_dir().join(format!("gosub-escape-audit-{}", std::process::id()));
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("no temp dir: {e}");
            return 1;
        }
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        let store_dir = dir.clone();
        let code = runtime.block_on(async move {
            let dir = store_dir;
            let compositor = Arc::new(DefaultCompositor::default());
            let mut engine: GosubEngine<TileConfig<F>> =
                GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::clone(&compositor));
            for key in [
                "security.network_process",
                "security.image_decoder_process",
                "security.renderer_process",
                "security.cookie_vault",
                "security.storage_service",
            ] {
                if let Err(e) = engine.settings().set(key, Setting::Bool(true)) {
                    eprintln!("could not enable {key}: {e}");
                    return 1;
                }
            }
            let mut events = engine.subscribe_events();
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);

            let storage = Arc::new(StorageService::new(
                Arc::new(FileLocalStore::attach(&dir)),
                Arc::new(InMemorySessionStore::new()),
            ));
            let services = ZoneServices {
                storage: Arc::clone(&storage),
                ..ZoneServices::default()
            };
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };
            let Ok(tab) = zone.tab_builder().create().await else {
                eprintln!("could not create a tab");
                return 1;
            };
            let _ = tab
                .send(TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 600,
                })
                .await;
            let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;
            // A page, so a resident renderer exists and the storage service ran.
            if tab.navigate(format!("http://127.0.0.1:{port}/")).await.is_err() {
                eprintln!("navigate failed");
                return 1;
            }
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, events.recv()).await {
                    Ok(Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    })) => break,
                    Ok(Ok(_)) => continue,
                    _ => {
                        eprintln!("the page never finished loading");
                        return 1;
                    }
                }
            }
            // Touch storage so its service is spawned (it starts lazily). The
            // call is round-tripped, so the service is up when it returns.
            let origin = url::Url::parse(&format!("http://127.0.0.1:{port}/")).map(|u| u.origin());
            if let Ok(origin) = origin {
                if let Ok(area) = storage.local_for(zone.id, &gosub_engine::storage::PartitionKey::None, &origin) {
                    let _ = area.set_item("audit", "1");
                }
            }
            // `Finished` is the document; the remote render that puts a
            // resident renderer in the pool may still be in flight, and the
            // audit below has to find it.
            if let Some(pool) = engine.renderer_pool() {
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
                while pool.snapshot().is_empty() {
                    if tokio::time::Instant::now() >= deadline {
                        eprintln!("no resident renderer appeared for the page");
                        return 1;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }

            let mut reports: Vec<(String, Option<AuditReport>)> = Vec::new();
            reports.push(("net".into(), engine.audit_net_process().await));
            reports.push(("decoder".into(), ProcessImageDecoder.audit().ok().flatten()));
            reports.push(("vault".into(), engine.cookie_vault().and_then(|v| v.audit())));
            reports.push(("storage".into(), storage.local_store().escape_audit()));
            // Without a forked rasterizer compiled in (`cairo-tiles`) the engine refuses the
            // renderer tier by design, so there is no fork server or resident renderer to audit.
            let renderers_expected = cfg!(feature = "cairo-tiles");
            match engine.renderer_pool() {
                Some(pool) => {
                    for (label, report) in pool.audit() {
                        match report {
                            Ok(report) => reports.push((label, Some(report))),
                            Err(e) => {
                                eprintln!("{label}: no report ({e})");
                                reports.push((label, None));
                            }
                        }
                    }
                }
                None if renderers_expected => reports.push(("fork-server".into(), None)),
                None => println!("== fork-server: not running (built without cairo-tiles, so no renderer tier)"),
            }

            let mut failed = false;
            let mut resident = 0;
            for (label, report) in &reports {
                match report {
                    Some(report) => {
                        if label.starts_with("renderer ") {
                            resident += 1;
                        }
                        let violations = report.violations().len();
                        println!("== {label}: {} check(s), {violations} violation(s)", report.items.len());
                        print!("{}", report.render());
                        if violations > 0 {
                            failed = true;
                        }
                    }
                    None => {
                        println!("== {label}: NO REPORT");
                        failed = true;
                    }
                }
            }
            if resident == 0 && renderers_expected {
                println!("no resident renderer was audited");
                failed = true;
            }
            engine.close_zone(zone).await;
            let _ = engine.shutdown().await;
            i32::from(failed)
        });
        let _ = std::fs::remove_dir_all(&dir);
        code
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the escape audit is Linux-only");
        2
    }
}

/// Not a test - a tool: several tabs at once over real sites (the same site in
/// more than one tab on purpose), continuously navigating, scrolling, hovering,
/// closing and reopening for `argv[3]` seconds (default 120), logging every
/// action and every engine event as it happens, with a status line every few
/// seconds. `argv[4..]` replaces the built-in site list. Exit 1 on crashes.
fn engine_stress<F: FontSystem + Default>() -> i32 {
    println!("font backend: {}", std::any::type_name::<F>());
    #[cfg(target_os = "linux")]
    {
        use gosub_config::settings::Setting;
        use gosub_engine::decoder_process::client::ProcessImageDecoder;
        use gosub_engine::events::{EngineEvent, NavigationEvent, TabCommand};

        use gosub_engine::tab::{TabHandle, TabId};
        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;
        use std::collections::HashMap;

        let seconds: u64 = std::env::args().nth(3).and_then(|a| a.parse().ok()).unwrap_or(120);
        let mut sites: Vec<String> = std::env::args().skip(4).collect();
        if sites.is_empty() {
            sites = [
                "https://en.wikipedia.org/wiki/Main_Page",
                "https://www.bbc.com/news",
                "https://www.theverge.com",
                "https://www.nasa.gov",
                "https://commons.wikimedia.org/wiki/Main_Page",
                "https://news.ycombinator.com",
                "https://en.wikipedia.org/wiki/Cat",
                "https://www.bbc.com/sport",
                "https://en.wikipedia.org/wiki/Rust_(programming_language)",
                "https://www.rust-lang.org",
                "https://developer.mozilla.org/en-US/",
                "https://archive.org",
                "https://www.openstreetmap.org/about",
                "https://www.gnu.org",
                "https://lwn.net",
                "https://www.kernel.org",
            ]
            .into_iter()
            .map(String::from)
            .collect();
        }
        // Knobs beyond the positional args: how many tabs at once, and how
        // fast actions fire (the base of the 1x-3.4x random pause).
        let tabs_wanted: usize = std::env::var("GOSUB_STRESS_TABS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(6)
            .max(1);
        let pace_ms: u64 = std::env::var("GOSUB_STRESS_PACE_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(250)
            .max(10);

        // Deterministic per run, seedable; no need for a crate. Not zero: xorshift
        // never leaves it, and every action would scroll the first tab.
        let mut rng_state: u64 = std::env::var("GOSUB_STRESS_SEED")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|&seed: &u64| {
                if seed == 0 {
                    eprintln!("GOSUB_STRESS_SEED=0 cannot drive xorshift; using the default seed");
                }
                seed != 0
            })
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        let mut rng = move || {
            rng_state ^= rng_state << 13;
            rng_state ^= rng_state >> 7;
            rng_state ^= rng_state << 17;
            rng_state
        };

        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        runtime.block_on(async move {
            let started = tokio::time::Instant::now();
            let stamp = move || format!("[{:>7.2}s]", started.elapsed().as_secs_f64());

            let compositor = Arc::new(DefaultCompositor::default());
            let mut engine: GosubEngine<TileConfig<F>> =
                GosubEngine::new(None, Arc::new(NullBackend::new()), Arc::clone(&compositor));
            for key in ["security.network_process", "security.image_decoder_process", "security.renderer_process"] {
                if let Err(e) = engine.settings().set(key, Setting::Bool(true)) {
                    eprintln!("could not enable {key}: {e}");
                    return 1;
                }
            }
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            // Every component this run is meant to stress must be there: the
            // engine falls back in-process when one cannot start, and a run
            // that passed without the network process would prove nothing.
            if engine.audit_net_process().await.is_none() {
                eprintln!("network isolation did not start");
                return 1;
            }
            let Some(pool) = engine.renderer_pool().cloned() else {
                eprintln!("renderer isolation did not start");
                return 1;
            };
            // The decoder is spawned per image and a failed decode is not a
            // failed run, so prove one can start and lock down before the run.
            if ProcessImageDecoder.audit().ok().flatten().is_none() {
                eprintln!("decoder isolation did not start");
                return 1;
            }
            let mut firehose = gosub_engine::telemetry::subscribe();
            let mut events = engine.subscribe_events();
            println!(
                "{} engine up: {tabs_wanted} tabs over {} sites for {seconds}s (pace {pace_ms} ms; GOSUB_STRESS_TABS / GOSUB_STRESS_PACE_MS / GOSUB_STRESS_SEED to change); viewer: http://127.0.0.1:9090",
                stamp(),
                sites.len()
            );

            let services = ZoneServices::default();
            let Ok(mut zone) = engine.zone_builder().services(services).create() else {
                eprintln!("could not create a zone");
                return 1;
            };

            // Tabs by slot number, so the log can say "tab 3" rather than a uuid.
            let mut tabs: Vec<(usize, TabHandle)> = Vec::new();
            let mut names: HashMap<TabId, usize> = HashMap::new();
            let mut next_slot = 1usize;
            for _ in 0..tabs_wanted {
                let Ok(handle) = zone.tab_builder().create().await else {
                    eprintln!("could not create a tab");
                    return 1;
                };
                let slot = next_slot;
                next_slot += 1;
                let _ = handle
                    .send(TabCommand::SetViewport {
                        x: 0,
                        y: 0,
                        width: 1280,
                        height: 720,
                    })
                    .await;
                let _ = handle.send(TabCommand::ResumeDrawing { fps: 30 }).await;
                let site = sites[(rng() as usize) % sites.len()].clone();
                println!("{} tab {slot}: navigate {site}", stamp());
                let _ = handle.navigate(site).await;
                names.insert(handle.tab_id, slot);
                tabs.push((slot, handle));
            }

            let mut crashes = 0usize;
            let mut nav_ok = 0usize;
            let mut nav_failed = 0usize;
            let (mut loads, mut bytes, mut passes) = (0usize, 0usize, 0usize);
            let mut last_status = tokio::time::Instant::now();
            let deadline = started + std::time::Duration::from_secs(seconds);

            let mut lost_all_tabs = false;
            // Engine events this run never saw (the receiver fell behind): a
            // crash among them would go uncounted, so the run cannot pass.
            let mut events_lost = false;
            while tokio::time::Instant::now() < deadline {
                // Closing a tab reopens one; if that failed on the last tab there is
                // nothing left to drive, and the run is a failure, not a pass.
                if tabs.is_empty() {
                    println!("{} !!! no tabs left: reopening a closed tab failed", stamp());
                    lost_all_tabs = true;
                    break;
                }
                // One action on a random tab.
                let pick = (rng() as usize) % tabs.len();
                let (slot, handle) = (tabs[pick].0, tabs[pick].1.clone());
                let action = rng() % 100;
                match action {
                    0..=49 => {
                        let dy = ((rng() % 1200) as f32) - 300.0;
                        println!("{} tab {slot}: scroll {dy:+.0}", stamp());
                        let _ = handle.send(TabCommand::MouseScroll { delta_x: 0.0, delta_y: dy, precise: false }).await;
                    }
                    50..=74 => {
                        let (x, y) = ((rng() % 1280) as f32, (rng() % 720) as f32);
                        println!("{} tab {slot}: hover ({x:.0},{y:.0})", stamp());
                        let _ = handle.send(TabCommand::MouseMove { x, y }).await;
                    }
                    75..=89 => {
                        let site = sites[(rng() as usize) % sites.len()].clone();
                        println!("{} tab {slot}: navigate {site}", stamp());
                        let _ = handle.navigate(site).await;
                    }
                    90..=94 => {
                        println!("{} tab {slot}: reload", stamp());
                        let _ = handle.send(TabCommand::Reload { ignore_cache: false }).await;
                    }
                    _ => {
                        println!("{} tab {slot}: close", stamp());
                        let id = handle.tab_id;
                        zone.close_tab(id).await;
                        names.remove(&id);
                        tabs.remove(pick);
                        if let Ok(handle) = zone.tab_builder().create().await {
                            let slot = next_slot;
                            next_slot += 1;
                            let _ = handle
                                .send(TabCommand::SetViewport {
                                    x: 0,
                                    y: 0,
                                    width: 1280,
                                    height: 720,
                                })
                                .await;
                            let _ = handle.send(TabCommand::ResumeDrawing { fps: 30 }).await;
                            let site = sites[(rng() as usize) % sites.len()].clone();
                            println!("{} tab {slot}: open + navigate {site}", stamp());
                            let _ = handle.navigate(site).await;
                            names.insert(handle.tab_id, slot);
                            tabs.push((slot, handle));
                        }
                    }
                }

                // Let things happen, draining what the engine and the firehose say.
                let pause = std::time::Duration::from_millis(pace_ms + rng() % (pace_ms.saturating_mul(12) / 5).max(1));
                let until = tokio::time::Instant::now() + pause;
                loop {
                    let remaining = until.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    tokio::select! {
                        event = events.recv() => match event {
                            Ok(EngineEvent::Navigation { tab_id, event: NavigationEvent::Finished { .. } }) => {
                                nav_ok += 1;
                                println!("{} tab {}: navigation finished", stamp(), names.get(&tab_id).copied().unwrap_or(0));
                            }
                            Ok(EngineEvent::Navigation { tab_id, event: NavigationEvent::Failed { error, .. } }) => {
                                nav_failed += 1;
                                println!("{} tab {}: navigation FAILED: {error}", stamp(), names.get(&tab_id).copied().unwrap_or(0));
                            }
                            Ok(EngineEvent::RendererCrashed { site, tabs: affected, error, .. }) => {
                                crashes += 1;
                                let slots: Vec<usize> = affected.iter().filter_map(|t| names.get(t).copied()).collect();
                                println!("{} !!! RENDERER CRASHED for {site} (tabs {slots:?}): {error}", stamp());
                            }
                            Ok(_) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                events_lost = true;
                                println!("{} !!! {n} engine events lost: crashes among them would go uncounted", stamp());
                            }
                            Err(_) => {}
                        },
                        event = firehose.recv() => if let Ok(event) = event {
                            match event.kind.as_str() {
                                "net.load" => {
                                    loads += 1;
                                    bytes += event.data["bytes"].as_u64().unwrap_or(0) as usize;
                                    let outcome = event.data["outcome"].as_str().unwrap_or("");
                                    let ms = event.data["duration_us"].as_u64().unwrap_or(0) / 1000;
                                    if outcome != "ok" || ms > 2000 {
                                        println!(
                                            "{}   load {} ms {}: {} {}",
                                            stamp(),
                                            ms,
                                            event.data["url"].as_str().unwrap_or(""),
                                            outcome,
                                            event.data["error"].as_str().unwrap_or("")
                                        );
                                    }
                                }
                                "remote.navigate" | "remote.scroll" | "remote.hover" => {
                                    passes += 1;
                                    let ms = event.data["exchange_us"].as_u64().unwrap_or(0) / 1000;
                                    if ms > 1000 {
                                        let stages = event.data["renderer_us"]
                                            .as_object()
                                            .map(|m| {
                                                let mut parts: Vec<String> = m
                                                    .iter()
                                                    .map(|(k, v)| format!("{k} {}", v.as_u64().unwrap_or(0) / 1000))
                                                    .collect();
                                                parts.sort();
                                                parts.join(", ")
                                            })
                                            .unwrap_or_default();
                                        println!(
                                            "{}   slow {}: {ms} ms total ({stages}) ms, {} fresh tiles - {}",
                                            stamp(),
                                            event.kind,
                                            event.data["tiles_fresh"],
                                            event.data["url"].as_str().unwrap_or("")
                                        );
                                    }
                                }
                                _ => {}
                            }
                        },
                        _ = tokio::time::sleep(remaining) => break,
                    }
                }

                if last_status.elapsed() >= std::time::Duration::from_secs(5) {
                    last_status = tokio::time::Instant::now();
                    let renderers = pool.snapshot();
                    let rss_max = renderers.iter().filter_map(|r| r.rss_kb).max().unwrap_or(0) / 1024;
                    let rss_sum: u64 = renderers.iter().filter_map(|r| r.rss_kb).sum::<u64>() / 1024;
                    println!(
                        "{} === tabs {} | renderers {} (rss max {rss_max} MiB, total {rss_sum} MiB) | navs ok {nav_ok} failed {nav_failed} | loads {loads} ({} MiB) | passes {passes} | crashes {crashes}",
                        stamp(),
                        tabs.len(),
                        renderers.len(),
                        bytes / (1024 * 1024)
                    );
                    for r in &renderers {
                        println!(
                            "{}     pid {:>7} {:<38} {} tab(s) rss {} MiB",
                            stamp(),
                            r.pid,
                            r.key.site,
                            r.tabs,
                            r.rss_kb.map_or(0, |kb| kb / 1024)
                        );
                    }
                }
            }

            // What the engine reported after the last pause still counts: a crash
            // that arrived then must fail the run too. Read before cleanup, which
            // stops the renderers on purpose.
            loop {
                match events.try_recv() {
                    Ok(EngineEvent::RendererCrashed { site, error, .. }) => {
                        crashes += 1;
                        println!("{} !!! RENDERER CRASHED for {site}: {error}", stamp());
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => {
                        events_lost = true;
                        println!("{} !!! {n} engine events lost: crashes among them would go uncounted", stamp());
                    }
                    Err(_) => break,
                }
            }

            println!(
                "{} done: navs ok {nav_ok} failed {nav_failed} | loads {loads} ({} MiB) | passes {passes} | crashes {crashes}",
                stamp(),
                bytes / (1024 * 1024)
            );
            engine.close_zone(zone).await;
            let _ = engine.shutdown().await;
            i32::from(crashes > 0 || lost_all_tabs || events_lost)
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the renderer process exists only on Linux");
        2
    }
}

/// The follow-up question to the warm-up finding: a page can introduce a font at
/// any moment with `@font-face`, long after the sandbox is in place. Does that
/// need a file, and therefore a process that can open one?
fn webfont_under_lockdown<F: FontSystem + Default>() -> i32 {
    use gosub_interface::font_system::{FontQuery, TextStyle};

    let mut fonts = F::default();
    println!("font backend: {}", std::any::type_name::<F>());
    let _ = fonts.families();

    // Stand in for a downloaded font: bytes in hand, nothing else.
    let Ok(resolved) = fonts.resolve(&FontQuery::new(&["sans-serif"])) else {
        eprintln!("no resolvable font on this host to use as sample bytes");
        return 2;
    };
    let downloaded: Vec<u8> = resolved.blob.data.as_ref().as_ref().to_vec();
    if downloaded.is_empty() {
        eprintln!("resolved font carried no bytes; the control is broken");
        return 2;
    }
    println!("holding {} bytes of font data before lockdown", downloaded.len());

    // The renderer's documented sequence: prepare, confine, and only then let
    // content introduce fonts. Skipping the preparation here would test a
    // sequence no renderer runs - and shaping a web font still consults
    // fallback faces, which some backends (cosmic-text) load lazily per face.
    // Full lockdown only: backends answering a weaker tier are covered by the
    // font-readable scenarios.
    match fonts.prepare_for_confinement() {
        Confinement::Full => {}
        other => {
            eprintln!("this font system does not support full confinement: {other:?}");
            return 3;
        }
    }

    gosub_sandbox::lock_down_renderer();

    // Everything from here is what a renderer would do on encountering
    // `@font-face` mid-page.
    if let Err(e) = fonts.register_font(downloaded, Some("gosub-webfont-test")) {
        eprintln!("registering a web font under lockdown failed: {e:?}");
        return 1;
    }
    let (w, h) = fonts.measure(
        "Web font registered after the sandbox applied",
        &TextStyle::new(resolved.family.clone(), 24.0),
    );
    if w <= 0.0 || h <= 0.0 {
        eprintln!("shaping with the registered font produced an empty box ({w}x{h})");
        return 1;
    }
    println!("registered and shaped {w:.1}x{h:.1} under the renderer lockdown");
    0
}

/// Resident set size in MiB, from `/proc/self/statm` (pages), so the cost of a
/// strategy is a number rather than an impression. 0 where unavailable.
fn rss_mib() -> u64 {
    let Ok(statm) = std::fs::read_to_string("/proc/self/statm") else {
        return 0;
    };
    let pages: u64 = statm
        .split_whitespace()
        .nth(1)
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);
    pages * 4096 / (1024 * 1024)
}

/// Decode the sample image repeatedly and report the wall-clock cost per image,
/// so the price of a process per decode is a measured number rather than a
/// guess. Count comes from argv[2], default 20.
fn decode_many() -> i32 {
    use gosub_engine::decoder_process::client::ProcessImageDecoder;
    use gosub_interface::media_decoder::ImageDecoder;

    let count: u32 = std::env::args().nth(2).and_then(|a| a.parse().ok()).unwrap_or(20);

    let start = std::time::Instant::now();
    for _ in 0..count {
        if ProcessImageDecoder.decode(Some("image/png"), SAMPLE_PNG).is_err() {
            eprintln!("decode failed during timing run");
            return 1;
        }
    }
    let elapsed = start.elapsed();
    println!(
        "{count} decodes in {:?} ({:.2} ms each)",
        elapsed,
        elapsed.as_secs_f64() * 1000.0 / f64::from(count)
    );
    0
}

/// Malformed input must come back as a refusal. This is the common case in the
/// wild - a truncated or hostile image - and it must not hang or crash the
/// broker.
fn decode_garbage() -> i32 {
    use gosub_engine::decoder_process::client::ProcessImageDecoder;
    use gosub_interface::media_decoder::ImageDecoder;

    // A PNG magic number followed by nonsense: it gets past a magic-byte sniff
    // and dies inside the decoder, which is where the danger actually lives.
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    bytes.extend(std::iter::repeat_n(0xA5, 4096));

    match ProcessImageDecoder.decode(Some("image/png"), &bytes) {
        Ok(other) => {
            eprintln!("garbage should not have decoded, got {other:?}");
            1
        }
        Err(_) => 0,
    }
}

/// A deterministic body larger than the ring window, so a stream wraps the
/// ring several times and every byte's position is checkable.
fn streamed_body() -> Vec<u8> {
    (0..(1024 * 1024 + 12345usize))
        .map(|i| (i.wrapping_mul(131) ^ (i >> 7)) as u8)
        .collect()
}

/// A streamed body through the network process: the head comes back in-band,
/// the ring fd right behind it, and the bytes arrive through the ring as the
/// child produces them - the whole body never sits in a message.
fn stream() -> i32 {
    use gosub_engine::net::process::client::NetProcess;
    use gosub_engine::net::process::protocol::FetchOutcome;

    let expected = streamed_body();
    let Ok((port, server)) = serve_once_bytes(expected.clone(), "application/octet-stream") else {
        eprintln!("could not start the test server");
        return 1;
    };
    let net = match NetProcess::spawn(None, gosub_engine::net::FetcherSettings::default()) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("could not spawn the network process: {e}");
            return 1;
        }
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        eprintln!("could not start a runtime");
        return 1;
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let out = gosub_engine::net::process::client::Outbound {
        streaming: true,
        ..gosub_engine::net::process::client::Outbound::get(format!("http://127.0.0.1:{port}/"))
    };
    let reply = runtime.block_on(net.fetch(out, &cancel, None));
    let result = match reply.outcome {
        FetchOutcome::Streaming { status, peek, .. } => {
            let Some(ring) = reply.ring else {
                eprintln!("streamed head arrived without its ring fd");
                net.shutdown();
                return 1;
            };
            #[cfg(target_os = "linux")]
            {
                let mut consumer = match gosub_ipc::ring::RingConsumer::open(ring) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("could not open the ring: {e}");
                        net.shutdown();
                        return 1;
                    }
                };
                let mut body = peek.clone();
                let mut buf = [0u8; 4096];
                loop {
                    match consumer.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => body.extend_from_slice(&buf[..n]),
                        Err(e) => {
                            eprintln!("ring read failed: {e}");
                            net.shutdown();
                            return 1;
                        }
                    }
                }
                println!("streamed {} bytes ({} peeked), status {status}", body.len(), peek.len());
                (status == 200 && body == expected).then_some(()).ok_or_else(|| {
                    format!(
                        "body did not survive the ring ({} of {} bytes)",
                        body.len(),
                        expected.len()
                    )
                })
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (status, peek, ring);
                let _ = ring;
                Err("streaming is Linux-only".to_string())
            }
        }
        FetchOutcome::Ok { .. } => Err("expected a streamed reply, got a buffered one".into()),
        FetchOutcome::Error(e)
        | FetchOutcome::Failed { message: e, .. }
        | FetchOutcome::CertificateChanged { message: e, .. }
        | FetchOutcome::IdentityAsked { message: e, .. } => Err(format!("fetch failed: {e}")),
        FetchOutcome::TooLarge { max } => Err(format!("fetch failed: body over {max} bytes")),
    };
    net.shutdown();
    drop(server);
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// The cookie vault on its own: a jar that forwards, the HttpOnly split, zone
/// partitioning, and persistence brokered through a real SQLite store - the
/// vault never opens the file, the broker does, from the snapshots it is sent.
#[cfg(target_os = "linux")]
fn line_channel(line: gosub_engine::cookie_vault::client::NetVaultLink) -> gosub_ipc::channel::Channel {
    line.0
}

fn vault() -> i32 {
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::cookie_vault::client::{CookieVault, VaultCookieJar};
        use gosub_engine::cookie_vault::protocol::{CookieScope, SameSite};
        use gosub_engine::cookies::{CookieJar as _, CookieStoreHandle, SameSiteContext, SqliteCookieStore};
        use gosub_engine::zone::ZoneId;

        let (vault, _) = match CookieVault::spawn(false) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("could not spawn the vault: {e}");
                return 1;
            }
        };
        let vault = Arc::new(vault);
        let Ok(url) = url::Url::parse("https://example.test/app") else {
            eprintln!("bad test url");
            return 1;
        };
        let set_cookie = |values: &[&str]| {
            let mut headers = http::HeaderMap::new();
            for value in values {
                if let Ok(value) = value.parse() {
                    headers.append(http::header::SET_COOKIE, value);
                }
            }
            headers
        };

        // A zone with no store: in-memory in the vault.
        let zone = ZoneId::new();
        vault.open_zone(zone, None);
        let mut jar = VaultCookieJar::new(Arc::clone(&vault), zone);
        let headers = set_cookie(&["sid=abc; HttpOnly; Path=/", "theme=dark; Path=/"]);
        jar.store_response_cookies(&url, &headers, None);

        let attach = jar
            .get_request_cookies(&url, None, SameSiteContext::SameSite)
            .unwrap_or_default();
        if !(attach.contains("sid=abc") && attach.contains("theme=dark")) {
            eprintln!("the attachable set should hold both cookies, got {attach:?}");
            return 1;
        }
        let scope = CookieScope {
            ticket: 0,
            url: url.to_string(),
            zone: zone.to_string(),
            top_level: None,
            site: None,
            samesite: SameSite::SameSite,
            navigation: false,
        };
        let visible = vault.get(scope.clone(), &url, true).unwrap_or_default();
        if visible.contains("sid=") || !visible.contains("theme=dark") {
            eprintln!("the document.cookie view must hide HttpOnly, got {visible:?}");
            return 1;
        }
        let other = ZoneId::new();
        vault.open_zone(other, None);
        let foreign = CookieScope {
            zone: other.to_string(),
            ..scope
        };
        if vault.get(foreign, &url, false).is_some() {
            eprintln!("another zone must not see this zone's cookies");
            return 1;
        }
        let listed = jar
            .get_all_cookies()
            .into_iter()
            .map(|(_, cookies)| cookies)
            .collect::<Vec<_>>()
            .join("; ");
        if !(listed.contains("sid=abc") && listed.contains("theme=dark")) {
            eprintln!("get_all_cookies should list both cookies, got {listed:?}");
            return 1;
        }
        println!("attach/visible/partition views correct");

        // The embedder's listing carries the attributes, and a site clear
        // reaches the vault's jar.
        let listed_zone = ZoneId::new();
        vault.open_zone(listed_zone, None);
        let mut listed_jar = VaultCookieJar::new(Arc::clone(&vault), listed_zone);
        for site in ["https://www.gone.test/", "http://gone.test/", "https://kept.test/"] {
            let Ok(site) = url::Url::parse(site) else {
                eprintln!("bad test url");
                return 1;
            };
            listed_jar.store_response_cookies(&site, &set_cookie(&["sid=1; HttpOnly; Path=/; SameSite=Strict"]), None);
        }
        let listed = match listed_jar.cookies() {
            Ok(listed) => listed,
            Err(e) => {
                eprintln!("the listing failed: {e}");
                return 1;
            }
        };
        let attributes_kept = listed
            .iter()
            .all(|(_, c)| c.http_only && c.same_site.as_deref() == Some("Strict") && c.path.as_deref() == Some("/"));
        if listed.len() != 3 || !attributes_kept {
            eprintln!("the listing should hold three cookies with their attributes, got {listed:?}");
            return 1;
        }
        listed_jar.remove_cookies_for_site("gone.test");
        let left: Vec<String> = match listed_jar.cookies() {
            Ok(listed) => listed.into_iter().map(|(origin, _)| origin.to_string()).collect(),
            Err(e) => {
                eprintln!("the listing after a site clear failed: {e}");
                return 1;
            }
        };
        if left != ["https://kept.test/"] {
            eprintln!("a site clear should leave the other site only, got {left:?}");
            return 1;
        }
        vault.close_zone(listed_zone);
        println!("listing with attributes and site clear through the vault");

        // A listing the vault refuses (past one frame: the jar's budgets leave
        // out origins, so long hosts get it there) is an error, not an empty
        // jar; an empty zone still lists as empty.
        let empty_zone = ZoneId::new();
        vault.open_zone(empty_zone, None);
        let empty = VaultCookieJar::new(Arc::clone(&vault), empty_zone).cookies();
        vault.close_zone(empty_zone);
        if !empty.as_ref().is_ok_and(Vec::is_empty) {
            eprintln!("an empty zone should list as empty, got {empty:?}");
            return 1;
        }
        let refused_zone = ZoneId::new();
        vault.open_zone(refused_zone, None);
        let mut refused_jar = VaultCookieJar::new(Arc::clone(&vault), refused_zone);
        for o in 0..17 {
            let Ok(site) = url::Url::parse(&format!("https://{o}{}.test/", "a".repeat(1_000_000))) else {
                eprintln!("bad test url");
                return 1;
            };
            refused_jar.store_response_cookies(&site, &set_cookie(&["c=v"]), None);
        }
        let refused = refused_jar.cookies();
        vault.close_zone(refused_zone);
        if refused.is_ok() {
            eprintln!(
                "a listing past one frame should be an error, got {} cookies",
                refused.map_or(0, |l| l.len())
            );
            return 1;
        }
        println!("a refused listing is an error, an empty zone lists as empty");

        // The network process's line answers granted tickets only, and from
        // the grant's scope - not from what the line claims.
        let (net_vault, net_line) = match CookieVault::spawn(true) {
            Ok((v, Some(line))) => (Arc::new(v), line),
            _ => {
                eprintln!("could not spawn a vault with a network line");
                return 1;
            }
        };
        let Ok(mut net_link) = gosub_ipc::Endpoint::from_channel(line_channel(net_line)) else {
            eprintln!("could not open the network line");
            return 1;
        };
        net_vault.open_zone(zone, None);
        let mut net_jar = VaultCookieJar::new(Arc::clone(&net_vault), zone);
        net_jar.store_response_cookies(&url, &set_cookie(&["sid=abc; Path=/"]), None);
        use gosub_engine::cookie_vault::protocol::{FromVault, ToVault};
        let ask_hop =
            |link: &mut gosub_ipc::Endpoint, scope: CookieScope, at: &str, safe_method: bool| -> Option<String> {
                link.send(&ToVault::Get {
                    tag: 7,
                    scope,
                    url: at.to_string(),
                    visible_only: false,
                    safe_method,
                })
                .ok()?;
                match link.recv::<FromVault>().ok()? {
                    FromVault::Cookies { header, .. } => header,
                    _ => None,
                }
            };
        let ask_at = |link: &mut gosub_ipc::Endpoint, scope: CookieScope, at: &str| ask_hop(link, scope, at, true);
        let ask = |link: &mut gosub_ipc::Endpoint, scope: CookieScope| ask_at(link, scope, url.as_str());
        let store_on_line = |link: &mut gosub_ipc::Endpoint, scope: CookieScope, cookie: &str| -> bool {
            let sent = link.send(&ToVault::Store {
                tag: 8,
                scope,
                url: url.to_string(),
                set_cookie: vec![cookie.to_string()],
            });
            sent.is_ok() && matches!(link.recv::<FromVault>(), Ok(FromVault::Stored { .. }))
        };
        let claimed = CookieScope {
            ticket: 424242,
            url: url.to_string(),
            zone: zone.to_string(),
            top_level: None,
            site: None,
            samesite: SameSite::SameSite,
            navigation: false,
        };
        if ask(&mut net_link, claimed.clone()).is_some() {
            eprintln!("the network line answered a ticket nobody granted");
            return 1;
        }
        if !net_vault.grant(&claimed) {
            eprintln!("the broker could not grant a ticket");
            return 1;
        }
        // Under the grant, the zone the line names is ignored: the grant's counts.
        let lying = CookieScope {
            zone: other.to_string(),
            ..claimed.clone()
        };
        let got = ask(&mut net_link, lying).unwrap_or_default();
        if !got.contains("sid=abc") {
            eprintln!("a granted ticket should answer from the grant's zone, got {got:?}");
            return 1;
        }
        // A retry, or a redirect back, reads at the granted URL again.
        if !ask(&mut net_link, claimed.clone()).is_some_and(|got| got.contains("sid=abc")) {
            eprintln!("a ticket should read again at its own URL");
            return 1;
        }
        if !net_vault.revoke(&claimed, Vec::new()).is_empty() {
            eprintln!("a ticket used at its own URL only should leave nothing to explain");
            return 1;
        }

        // An unspent ticket is dead once revoked.
        let revoked = CookieScope {
            ticket: 515151,
            ..claimed.clone()
        };
        if !net_vault.grant(&revoked) {
            eprintln!("the broker could not grant a ticket");
            return 1;
        }
        net_vault.revoke(&revoked, Vec::new());
        if ask(&mut net_link, revoked).is_some() {
            eprintln!("the network line answered a revoked ticket");
            return 1;
        }

        // A redirect hop is the network process's word, so the vault answers
        // it in the context the grant's own document gives it, never laxer.
        let Ok(other_site) = url::Url::parse("https://other.test/") else {
            eprintln!("bad URL");
            return 1;
        };
        net_jar.store_response_cookies(
            &other_site,
            &set_cookie(&[
                "strict=1; SameSite=Strict; Secure; Path=/",
                "lax=1; SameSite=Lax; Secure; Path=/",
                "none=1; SameSite=None; Secure; Path=/",
            ]),
            None,
        );
        let in_document = CookieScope {
            top_level: Some(url.to_string()),
            ..claimed.clone()
        };
        let bound = CookieScope {
            ticket: 616161,
            ..in_document.clone()
        };
        if !net_vault.grant(&bound) {
            eprintln!("the broker could not grant a ticket");
            return 1;
        }
        if !ask_at(&mut net_link, bound.clone(), "https://example.test/elsewhere")
            .is_some_and(|got| got.contains("sid=abc"))
        {
            eprintln!("a same-site hop should read the site's cookies");
            return 1;
        }
        let hop = ask_at(&mut net_link, bound.clone(), other_site.as_str()).unwrap_or_default();
        if hop != "none=1" {
            eprintln!("a cross-site hop of a subresource should read SameSite=None cookies only, got {hop:?}");
            return 1;
        }
        // The chain left the site: back home it is still cross-site, and a
        // cookie with no SameSite attribute stays home.
        if ask(&mut net_link, bound.clone()).is_some_and(|got| got.contains("sid=abc")) {
            eprintln!("a chain that left the site read a Lax cookie on its way back");
            return 1;
        }
        if ask_at(&mut net_link, bound.clone(), "file:///etc/passwd").is_some() {
            eprintln!("a ticket read cookies for a URL that is not a web URL");
            return 1;
        }
        if !store_on_line(&mut net_link, bound.clone(), "first=1; Path=/") {
            eprintln!("a store on the network line went unacknowledged");
            return 1;
        }
        if !store_on_line(&mut net_link, bound.clone(), "second=1; Path=/") {
            eprintln!("a ticket's second store (the next hop's) was refused");
            return 1;
        }
        let unexplained = net_vault.revoke(&bound, vec!["https://example.test/elsewhere".to_string()]);
        if unexplained != vec![other_site.to_string()] {
            eprintln!("revoking should name the hop no reported redirect explains, got {unexplained:?}");
            return 1;
        }
        let held = net_vault
            .get(CookieScope { ticket: 0, ..bound }, &url, false)
            .unwrap_or_default();
        if !held.contains("first=1") || !held.contains("second=1") {
            eprintln!("a ticket should store once per hop, the jar holds {held:?}");
            return 1;
        }

        // With no document recorded, the granted URL is the document: a hop to
        // another site is still cross-site, not same-site with nothing.
        let undocumented = CookieScope {
            ticket: 919191,
            ..claimed.clone()
        };
        if !net_vault.grant(&undocumented) {
            eprintln!("the broker could not grant a ticket");
            return 1;
        }
        let hop = ask_at(&mut net_link, undocumented.clone(), other_site.as_str()).unwrap_or_default();
        if hop != "none=1" {
            eprintln!(
                "a cross-site hop of a ticket with no document should read SameSite=None cookies only, got {hop:?}"
            );
            return 1;
        }
        net_vault.revoke(&undocumented, vec![other_site.to_string()]);

        // A navigation's cross-site hop is a cross-site navigation: Lax goes too.
        let navigating = CookieScope {
            ticket: 717171,
            navigation: true,
            ..in_document.clone()
        };
        if !net_vault.grant(&navigating) {
            eprintln!("the broker could not grant a ticket");
            return 1;
        }
        let hop = ask_at(&mut net_link, navigating.clone(), other_site.as_str()).unwrap_or_default();
        if !(hop.contains("lax=1") && hop.contains("none=1")) || hop.contains("strict=1") {
            eprintln!("a cross-site hop of a navigation should read Lax and None cookies, got {hop:?}");
            return 1;
        }
        // The same hop by an unsafe method (a 307 that kept a POST) is a
        // cross-site request: no Lax. Per hop: a safe one after reads Lax again.
        let hop = ask_hop(&mut net_link, navigating.clone(), other_site.as_str(), false).unwrap_or_default();
        if hop != "none=1" {
            eprintln!("a cross-site POST hop of a navigation should read SameSite=None cookies only, got {hop:?}");
            return 1;
        }
        let hop = ask_at(&mut net_link, navigating.clone(), other_site.as_str()).unwrap_or_default();
        if !hop.contains("lax=1") {
            eprintln!("a safe hop after an unsafe one should read Lax cookies again, got {hop:?}");
            return 1;
        }
        net_vault.revoke(&navigating, vec![other_site.to_string()]);

        // A navigation another site's page started is judged from that page,
        // not from its destination: a hop on the destination's own site is a
        // cross-site navigation, and its Strict cookies stay home.
        net_jar.store_response_cookies(&url, &set_cookie(&["home=1; SameSite=Strict; Path=/"]), None);
        let started_elsewhere = CookieScope {
            ticket: 727272,
            navigation: true,
            site: Some(other_site.to_string()),
            ..in_document.clone()
        };
        if !net_vault.grant(&started_elsewhere) {
            eprintln!("the broker could not grant a ticket");
            return 1;
        }
        let hop = ask_at(
            &mut net_link,
            started_elsewhere.clone(),
            "https://example.test/elsewhere",
        )
        .unwrap_or_default();
        if hop.contains("home=1") || !hop.contains("sid=abc") {
            eprintln!(
                "a hop of a navigation another site started should read Lax cookies, not Strict ones, got {hop:?}"
            );
            return 1;
        }
        net_vault.revoke(&started_elsewhere, vec!["https://example.test/elsewhere".to_string()]);

        // A ticket's reads are capped: past that it is no request's chain.
        let capped = CookieScope {
            ticket: 818181,
            ..claimed.clone()
        };
        if !net_vault.grant(&capped) {
            eprintln!("the broker could not grant a ticket");
            return 1;
        }
        let answered = (0..64).filter(|_| ask(&mut net_link, capped.clone()).is_some()).count();
        if answered != 64 || ask(&mut net_link, capped.clone()).is_some() {
            eprintln!("a ticket should answer 64 reads and refuse the 65th; it answered {answered} of the 64");
            return 1;
        }
        net_vault.revoke(&capped, Vec::new());
        println!("network line honours grants only, hop by hop, never laxer than the grant");

        // A zone with a SQLite store: the vault's snapshots reach the file
        // through the broker, and a fresh store on the same file has them.
        let dir = std::env::temp_dir().join(format!("gosub-vault-{}", std::process::id()));
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("no temp dir: {e}");
            return 1;
        }
        let path = dir.join("cookies.db");
        let store = match SqliteCookieStore::new(path.clone()) {
            Ok(s) => CookieStoreHandle::from(s),
            Err(e) => {
                eprintln!("could not open the sqlite store: {e}");
                return 1;
            }
        };
        let persisted = ZoneId::new();
        vault.open_zone(persisted, Some(store.clone()));
        let mut jar = VaultCookieJar::new(Arc::clone(&vault), persisted);
        let headers = set_cookie(&["durable=1; Path=/"]);
        jar.store_response_cookies(&url, &headers, None);
        // Reading back through the vault orders after the store (same link),
        // and the snapshot precedes the reply on the broker link.
        let _ = jar.get_request_cookies(&url, None, SameSiteContext::SameSite);
        // A store right before the zone closes: its snapshot is still on the
        // way when `close_zone` runs, and must reach the store all the same.
        jar.store_response_cookies(&url, &set_cookie(&["late=1; Path=/"]), None);
        vault.close_zone(persisted);
        store.persist_all();
        drop(store);
        let reopened = match SqliteCookieStore::new(path) {
            Ok(s) => CookieStoreHandle::from(s),
            Err(e) => {
                eprintln!("could not reopen the sqlite store: {e}");
                return 1;
            }
        };
        let back = reopened
            .jar_for(persisted)
            .and_then(|jar| jar.read().get_request_cookies(&url, None, SameSiteContext::SameSite))
            .unwrap_or_default();
        vault.shutdown();
        let after_shutdown = jar.cookies();
        drop(reopened);
        let _ = std::fs::remove_dir_all(&dir);
        if after_shutdown.is_ok() {
            eprintln!("a listing from a vault that is gone should be an error, got {after_shutdown:?}");
            return 1;
        }
        if !(back.contains("durable=1") && back.contains("late=1")) {
            eprintln!("the cookie did not reach the store through the broker, got {back:?}");
            return 1;
        }
        println!("brokered persistence reached sqlite: {back}");
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the cookie vault is Linux-only");
        2
    }
}

/// The whole chain: engine with the vault and the network process on, a page
/// whose response sets an HttpOnly cookie, and a stylesheet the page loads
/// next. The second request must carry the cookie - which only the vault and
/// the network process ever handled - and the first must not.
fn engine_cookie_vault() -> i32 {
    use gosub_config::settings::Setting;

    use gosub_engine::zone::ZoneServices;
    use gosub_engine::GosubEngine;
    use gosub_render_pipeline::render::backends::null::NullBackend;
    use gosub_render_pipeline::render::DefaultCompositor;
    use parking_lot::Mutex;

    let modes: Vec<String> = std::env::args().skip(2).collect();
    let in_process = modes.iter().any(|m| m == "in-process");
    // `cross-site`: SameSite by who asked, through the vault (see
    // `engine_cookie_vault_cross_site`).
    if modes.iter().any(|m| m == "cross-site") {
        return engine_cookie_vault_cross_site(in_process);
    }
    // `respawn`: kill the vault after the first flow; the cookie must still
    // reach the next request, from the store the respawned vault reopens.
    let respawn = modes.iter().any(|m| m == "respawn");
    // `net-respawn`: kill the network process instead; the respawned one must
    // be handed a new line to the same vault, or the cookie it holds never
    // reaches the next request.
    let net_respawn = modes.iter().any(|m| m == "net-respawn");
    // `no-vault`: the broker's own jar, its cookies attached by the broker
    // and carried by the network process as sent.
    let no_vault = modes.iter().any(|m| m == "no-vault");
    // `redirect`: the page is reached through `/login`, a redirect that sets
    // a cookie of its own, which must ride on the hop to the page. Through
    // the network process the vault's audit must find every hop the ticket
    // was used at among the reported redirects, and leave the process be.
    let redirect = modes.iter().any(|m| m == "redirect");
    // `builder`: the zone comes from the bare `zone_builder()`, with no
    // services given; its jar must still be the vault's.
    let builder = modes.iter().any(|m| m == "builder");
    let entry = if redirect { "/login" } else { "/" };
    let seen: SeenRequests = Arc::new(Mutex::new(Vec::new()));
    let Ok(port) = serve_cookie_pages(Arc::clone(&seen)) else {
        eprintln!("could not start the test server");
        return 1;
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("could not build a runtime: {e}");
            return 1;
        }
    };
    let seen_after = Arc::clone(&seen);
    // Requests recorded from this index on came after the vault was killed.
    let after_kill = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let after_kill_seen = Arc::clone(&after_kill);
    let code = runtime.block_on(async move {
        let mut engine: GosubEngine = GosubEngine::new(
            None,
            Arc::new(NullBackend::new()),
            Arc::new(DefaultCompositor::default()),
        );
        for (key, on) in [
            ("security.cookie_vault", !no_vault),
            ("security.network_process", !in_process),
            ("security.image_decoder_process", false),
            ("security.renderer_process", false),
        ] {
            if let Err(e) = engine.settings().set(key, Setting::Bool(on)) {
                eprintln!("could not set {key}: {e}");
                return 1;
            }
        }
        // The engine's event bus refuses to send without a subscriber.
        let _events = engine.subscribe_events();
        let Ok(run) = engine.start() else {
            eprintln!("engine failed to start");
            return 1;
        };
        tokio::spawn(run);
        if engine.settings().get_bool("security.cookie_vault") == no_vault {
            eprintln!("the vault did not start, or started when it should not have");
            return 1;
        }

        // A real store when the vault is to be killed: what comes back must
        // come from disk, not from the process that died.
        let cookie_store = if respawn {
            let dir = std::env::temp_dir().join(format!("gosub-vault-respawn-{}", std::process::id()));
            if let Err(e) = std::fs::create_dir_all(&dir) {
                eprintln!("no temp dir: {e}");
                return 1;
            }
            match gosub_engine::cookies::SqliteCookieStore::new(dir.join("cookies.db")) {
                Ok(store) => Some(gosub_engine::cookies::CookieStoreHandle::from(store)),
                Err(e) => {
                    eprintln!("could not open the sqlite store: {e}");
                    return 1;
                }
            }
        } else {
            None
        };
        let services = ZoneServices {
            cookie_store,
            ..ZoneServices::default()
        };
        let created = if builder {
            engine.zone_builder().create()
        } else {
            engine.zone_builder().services(services).create()
        };
        let mut zone = match created {
            Ok(zone) => zone,
            Err(e) => {
                eprintln!("could not create a zone: {e}");
                return 1;
            }
        };
        // The cookie flow below passes with the broker's own jar too, so ask
        // the vault directly whether it holds this zone.
        #[cfg(target_os = "linux")]
        if !no_vault && !engine.cookie_vault().is_some_and(|vault| vault.holds_zone(zone.id)) {
            eprintln!("the zone's cookie jar is not in the vault");
            return 1;
        }
        // A zone dropped without `close_zone` gives its jar back too: the
        // vault neither keeps it nor reopens it on a respawn.
        #[cfg(target_os = "linux")]
        if builder && !no_vault {
            let dropped = match engine.zone_builder().create() {
                Ok(zone) => zone,
                Err(e) => {
                    eprintln!("could not create a second zone: {e}");
                    return 1;
                }
            };
            let id = dropped.id;
            drop(dropped);
            if engine.cookie_vault().is_some_and(|vault| vault.holds_zone(id)) {
                eprintln!("a dropped zone's jar stayed in the vault");
                return 1;
            }
        }
        let Ok(tab) = zone.tab_builder().create().await else {
            eprintln!("could not create a tab");
            return 1;
        };
        #[cfg(target_os = "linux")]
        let net_pid = engine.net_process_pid().await;
        if tab.navigate(format!("http://127.0.0.1:{port}{entry}")).await.is_err() {
            eprintln!("navigate failed");
            return 1;
        }

        // Two requests: the page, then its stylesheet (and the redirect first).
        let wait_for = |n: usize| {
            let seen = Arc::clone(&seen);
            async move {
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
                while seen.lock().len() < n {
                    if tokio::time::Instant::now() > deadline {
                        eprintln!("timed out waiting for request {n}; seen {:?}", seen.lock());
                        return false;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                true
            }
        };
        if !wait_for(if redirect { 3 } else { 2 }).await {
            return 1;
        }
        // The favicon follows the page; give it time to be *sent* before
        // shutdown removes the tab's identity, so the request log is stable.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        #[cfg(target_os = "linux")]
        if redirect && !in_process {
            let now = engine.net_process_pid().await;
            if now.is_none() || now != net_pid {
                eprintln!(
                    "the network process did not survive the redirect ({net_pid:?} -> {now:?}): the audit condemned it"
                );
                return 1;
            }
        }

        #[cfg(target_os = "linux")]
        if respawn {
            // Let the first navigation's trailing requests (favicon, a
            // repeated stylesheet) land before counting from here.
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            let after_kill_from = seen.lock().len();
            after_kill_seen.store(after_kill_from, std::sync::atomic::Ordering::Relaxed);
            let Some(vault) = engine.cookie_vault() else {
                eprintln!("no vault to kill");
                return 1;
            };
            let Some(pid) = vault.pid() else {
                eprintln!("the vault has no pid");
                return 1;
            };
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while vault.is_alive() {
                if tokio::time::Instant::now() > deadline {
                    eprintln!("the broker never noticed the vault dying");
                    return 1;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            // Straight to the stylesheet: nothing sets the cookie again, so it
            // has to come out of the store through the respawned vault.
            if tab
                .navigate(format!("http://127.0.0.1:{port}/style.css"))
                .await
                .is_err()
            {
                eprintln!("second navigate failed");
                return 1;
            }
            if !wait_for(after_kill_from + 1).await {
                return 1;
            }
            let Some(new_pid) = vault.pid() else {
                eprintln!("no vault after the respawn");
                return 1;
            };
            if new_pid == pid || !vault.is_alive() {
                eprintln!(
                    "the vault was not respawned (pid {pid} -> {new_pid}, alive {})",
                    vault.is_alive()
                );
                return 1;
            }
            println!("vault respawned: pid {pid} -> {new_pid}");
        }
        #[cfg(target_os = "linux")]
        if net_respawn {
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            let after_kill_from = seen.lock().len();
            after_kill_seen.store(after_kill_from, std::sync::atomic::Ordering::Relaxed);
            let Some(pid) = engine.net_process_pid().await else {
                eprintln!("no network process to kill");
                return 1;
            };
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status();
            // The broker notices on its reader thread, and the next request
            // respawns; one sent before it noticed is lost, so ask again.
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
            while seen.lock().len() <= after_kill_from {
                if tokio::time::Instant::now() > deadline {
                    eprintln!("no request reached the server after the kill; seen {:?}", seen.lock());
                    return 1;
                }
                if tab
                    .navigate(format!("http://127.0.0.1:{port}/style.css"))
                    .await
                    .is_err()
                {
                    eprintln!("navigate after the kill failed");
                    return 1;
                }
                let asked = tokio::time::Instant::now();
                while seen.lock().len() <= after_kill_from && asked.elapsed() < std::time::Duration::from_secs(2) {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
            match engine.net_process_pid().await {
                Some(new_pid) if new_pid != pid => println!("network process respawned: pid {pid} -> {new_pid}"),
                other => {
                    eprintln!("the network process was not respawned (pid {pid} -> {other:?})");
                    return 1;
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (respawn, net_respawn, &after_kill_seen);
        let _ = engine.shutdown().await;
        0
    });
    if code != 0 {
        return code;
    }
    let after_kill_from = after_kill.load(std::sync::atomic::Ordering::Relaxed);
    let seen = seen_after.lock().clone();
    println!("requests: {seen:?}");
    // The redirect, when there is one, comes first and hands out `hop=1`.
    let page = usize::from(redirect);
    if redirect {
        let login_clean = seen
            .first()
            .is_some_and(|(path, cookie)| path == "/login" && cookie.is_none());
        let page_has_hop = seen
            .get(page)
            .is_some_and(|(path, cookie)| path == "/" && cookie.as_deref().is_some_and(|c| c.contains("hop=1")));
        if !login_clean || !page_has_hop {
            eprintln!("the page request must carry the cookie its redirect set, and the redirect must carry none");
            return 1;
        }
    }
    let first_clean = seen
        .get(page)
        .is_some_and(|(_, cookie)| cookie.as_deref().is_none_or(|c| !c.contains("sid=")));
    let second_has = seen
        .get(page + 1)
        .is_some_and(|(path, cookie)| path == "/style.css" && cookie.as_deref().is_some_and(|c| c.contains("sid=abc")));
    if !first_clean || !second_has {
        eprintln!("the stylesheet request must carry the cookie the page set, and the page request must not");
        return 1;
    }
    if respawn || net_respawn {
        let third_has = seen.get(after_kill_from..).is_some_and(|later| {
            later
                .iter()
                .any(|(path, cookie)| path == "/style.css" && cookie.as_deref().is_some_and(|c| c.contains("sid=abc")))
        });
        if !third_has {
            eprintln!("after the vault or network process died, the next request must still carry the cookie");
            return 1;
        }
    }
    println!(
        "cookie set by the page reached the next request through {}{}{}",
        if no_vault { "the broker's jar" } else { "the vault" },
        if in_process {
            " (in-process fetch)"
        } else {
            " and the network process"
        },
        if respawn {
            ", across a vault respawn"
        } else if redirect {
            ", a redirect's cookie riding on its next hop"
        } else if net_respawn {
            ", across a network process respawn"
        } else {
            ""
        }
    );
    0
}

/// `SameSite` by who asked, with the jars in the vault and (unless
/// `in_process`) the requests in the network process, which asks the vault
/// under the broker's grant. `localhost` and `127.0.0.1` are different sites.
/// The user's own navigation to the cookie site sends both cookies; a link on
/// the other site sends `Lax` only; an image the other site embeds sends
/// neither.
fn engine_cookie_vault_cross_site(in_process: bool) -> i32 {
    use gosub_config::settings::Setting;
    use gosub_engine::events::{EngineEvent, Modifiers, NavigationEvent, TabCommand};

    use gosub_engine::zone::ZoneServices;
    use gosub_engine::GosubEngine;
    use gosub_render_pipeline::render::backends::null::NullBackend;
    use gosub_render_pipeline::render::DefaultCompositor;

    let site_seen: SeenRequests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let Ok(site_port) = serve_samesite_pages(Arc::clone(&site_seen), "<html><body>site</body></html>".into()) else {
        eprintln!("could not start the cookie site");
        return 1;
    };
    let other_page = format!(
        "<html><body><a href=\"http://127.0.0.1:{site_port}/link\">go</a>\
         <img src=\"http://127.0.0.1:{site_port}/img\"></body></html>"
    );
    let Ok(other_port) = serve_samesite_pages(Arc::new(parking_lot::Mutex::new(Vec::new())), other_page) else {
        eprintln!("could not start the other site");
        return 1;
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("could not build a runtime: {e}");
            return 1;
        }
    };
    let seen = Arc::clone(&site_seen);
    let code = runtime.block_on(async move {
        let mut engine: GosubEngine = GosubEngine::new(
            None,
            Arc::new(NullBackend::new()),
            Arc::new(DefaultCompositor::default()),
        );
        for (key, on) in [
            ("security.cookie_vault", true),
            ("security.network_process", !in_process),
            ("security.image_decoder_process", false),
            ("security.renderer_process", false),
        ] {
            if let Err(e) = engine.settings().set(key, Setting::Bool(on)) {
                eprintln!("could not set {key}: {e}");
                return 1;
            }
        }
        let mut events = engine.subscribe_events();
        let Ok(run) = engine.start() else {
            eprintln!("engine failed to start");
            return 1;
        };
        tokio::spawn(run);
        if !engine.settings().get_bool("security.cookie_vault") {
            eprintln!("the vault did not start");
            return 1;
        }
        if !in_process && !engine.settings().get_bool("security.network_process") {
            eprintln!("the network process did not start");
            return 1;
        }
        let services = ZoneServices::default();
        let Ok(mut zone) = engine.zone_builder().services(services).create() else {
            eprintln!("could not create a zone");
            return 1;
        };
        let Ok(tab) = zone.tab_builder().create().await else {
            eprintln!("could not create a tab");
            return 1;
        };
        let _ = tab
            .send(TabCommand::SetViewport {
                x: 0,
                y: 0,
                width: 640,
                height: 480,
            })
            .await;

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let finished = |e: &EngineEvent| {
            matches!(
                e,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            )
        };
        let seen_at = |path: &'static str| {
            let seen = Arc::clone(&seen);
            async move {
                while tokio::time::Instant::now() < deadline {
                    if seen.lock().iter().any(|(p, _)| p == path) {
                        return true;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                eprintln!("timed out waiting for {path}; seen {:?}", seen.lock());
                false
            }
        };

        if tab.navigate(format!("http://127.0.0.1:{site_port}/set")).await.is_err() {
            eprintln!("navigate to the cookie site failed");
            return 1;
        }
        if let Err(e) = next_engine_event(&mut events, deadline, "the cookie page", finished).await {
            eprintln!("{e}");
            return 1;
        }
        if tab.navigate(format!("http://localhost:{other_port}/")).await.is_err() {
            eprintln!("navigate to the other site failed");
            return 1;
        }
        if let Err(e) = next_engine_event(&mut events, deadline, "the other site's page", finished).await {
            eprintln!("{e}");
            return 1;
        }
        if !seen_at("/img").await {
            return 1;
        }
        let key = |key: &str| TabCommand::KeyDown {
            key: key.to_string(),
            code: key.to_string(),
            modifiers: Modifiers::empty(),
        };
        let _ = tab.send(key("Tab")).await;
        let _ = tab.send(key("Enter")).await;
        if !seen_at("/link").await {
            return 1;
        }
        if tab
            .navigate(format!("http://127.0.0.1:{site_port}/direct"))
            .await
            .is_err()
        {
            eprintln!("the user's navigation failed");
            return 1;
        }
        if !seen_at("/direct").await {
            return 1;
        }
        let _ = engine.shutdown().await;
        0
    });
    if code != 0 {
        return code;
    }

    let seen = site_seen.lock().clone();
    println!("requests: {seen:?}");
    let cookie_at = |path: &str| -> String {
        seen.iter()
            .find(|(p, _)| p == path)
            .and_then(|(_, cookie)| cookie.clone())
            .unwrap_or_default()
    };
    let img = cookie_at("/img");
    if img.contains("lax=1") || img.contains("strict=1") {
        eprintln!("a cross-site image sent {img:?}");
        return 1;
    }
    let link = cookie_at("/link");
    if !link.contains("lax=1") || link.contains("strict=1") {
        eprintln!("a cross-site link sent {link:?}, wanted Lax only");
        return 1;
    }
    let direct = cookie_at("/direct");
    if !direct.contains("lax=1") || !direct.contains("strict=1") {
        eprintln!("the user's own navigation sent {direct:?}, wanted both");
        return 1;
    }
    let via = if in_process {
        "in process"
    } else {
        "the network process"
    };
    println!("SameSite followed who asked, through the vault and {via}");
    0
}

/// A server for the `SameSite` scenario: `/set` sets a `Strict` and a `Lax`
/// cookie, any other path is answered with `page`; every request's path and
/// `Cookie` header are recorded in `seen`.
fn serve_samesite_pages(seen: SeenRequests, page: String) -> std::io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
            let cookie = request
                .lines()
                .find(|l| l.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("cookie:")))
                .map(|l| l[7..].trim().to_string());
            seen.lock().push((path.clone(), cookie));
            let (extra, body) = if path == "/set" {
                (
                    "Set-Cookie: strict=1; SameSite=Strict; Path=/\r\nSet-Cookie: lax=1; SameSite=Lax; Path=/\r\n",
                    "<html><body>set</body></html>",
                )
            } else {
                ("", page.as_str())
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body.as_bytes());
        }
    });
    Ok(port)
}

/// Every request a test server saw: its path and `Cookie` header.
type SeenRequests = Arc<parking_lot::Mutex<Vec<(String, Option<String>)>>>;

/// A server whose page sets an HttpOnly cookie and references a stylesheet;
/// every request's path and `Cookie` header are recorded in `seen`.
fn serve_cookie_pages(seen: SeenRequests) -> std::io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
            let cookie = request
                .lines()
                .find(|l| l.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("cookie:")))
                .map(|l| l[7..].trim().to_string());
            seen.lock().push((path.clone(), cookie));
            if path == "/login" {
                let _ = stream.write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: /\r\nSet-Cookie: hop=1; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                continue;
            }
            let (content_type, extra, body): (&str, &str, &str) = if path == "/style.css" {
                ("text/css", "", "body { color: rgb(1, 2, 3); }")
            } else {
                (
                    "text/html",
                    "Set-Cookie: sid=abc; HttpOnly; Path=/\r\n",
                    "<html><head><link rel=\"stylesheet\" href=\"/style.css\"></head><body>vaulted</body></html>",
                )
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body.as_bytes());
        }
    });
    Ok(port)
}

/// A zone built with a plain `FileLocalStore` gets its local storage served
/// by the storage process without the embedder asking: the setting's default.
fn engine_storage_service() -> i32 {
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::storage::{FileLocalStore, InMemorySessionStore, PartitionKey, StorageService};
        use gosub_engine::zone::ZoneServices;
        use gosub_engine::GosubEngine;
        use gosub_render_pipeline::render::backends::null::NullBackend;
        use gosub_render_pipeline::render::DefaultCompositor;

        let dir = std::env::temp_dir().join(format!("gosub-engine-storage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let Ok(store) = FileLocalStore::open(&dir) else {
            eprintln!("could not open the file store");
            return 1;
        };
        let Ok(origin) = url::Url::parse("https://app.test").map(|u| u.origin()) else {
            return 1;
        };
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("could not build a runtime: {e}");
                return 1;
            }
        };
        let other_dir = dir.clone();
        let code = runtime.block_on(async move {
            let mut engine: GosubEngine = GosubEngine::new(
                None,
                Arc::new(NullBackend::new()),
                Arc::new(DefaultCompositor::default()),
            );
            let _events = engine.subscribe_events();
            let Ok(run) = engine.start() else {
                eprintln!("engine failed to start");
                return 1;
            };
            tokio::spawn(run);
            let storage = Arc::new(StorageService::new(
                Arc::new(store),
                Arc::new(InMemorySessionStore::new()),
            ));
            let services = ZoneServices {
                storage: Arc::clone(&storage),
                ..ZoneServices::default()
            };
            let zone = match engine.zone_builder().services(services).create() {
                Ok(zone) => zone,
                Err(e) => {
                    eprintln!("could not create a zone: {e}");
                    return 1;
                }
            };
            // The embedder's own handle sees the routed store.
            let area = match storage.local_for(zone.id, &PartitionKey::None, &origin) {
                Ok(area) => area,
                Err(e) => {
                    eprintln!("no area: {e}");
                    return 1;
                }
            };
            if let Err(e) = area.set_item("k", "v") {
                eprintln!("set failed: {e}");
                return 1;
            }
            if area.get_item("k").as_deref() != Some("v") {
                eprintln!("get did not round-trip");
                return 1;
            }
            if !has_child_named("gosub-storage") {
                eprintln!(
                    "no gosub-storage child process: storage stayed in-process (children: {:?}, routed dir: {:?})",
                    child_names(),
                    storage.local_store().service_directory()
                );
                return 1;
            }
            println!("localStorage of a FileLocalStore zone is served by gosub-storage");

            // Kill it: the next request brings a new one, reading the same files.
            let Some(pid) = storage.local_store().service_pid() else {
                eprintln!("the routed store has no service pid");
                return 1;
            };
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if area.get_item("k").as_deref() != Some("v") {
                eprintln!("the value did not survive the storage service dying");
                return 1;
            }
            let pid = match storage.local_store().service_pid() {
                Some(new_pid) if new_pid != pid => {
                    println!("storage service respawned: pid {pid} -> {new_pid}");
                    new_pid
                }
                other => {
                    eprintln!("the storage service was not respawned (pid {pid} -> {other:?})");
                    return 1;
                }
            };

            // A second zone on the same directory that stays in-process (its
            // storage handed out an area before the zone existed) holds no
            // reference to the service, and closing it must not end the
            // first zone's.
            let Ok(other_store) = FileLocalStore::open(&other_dir) else {
                eprintln!("could not open the second file store");
                return 1;
            };
            let other_storage = Arc::new(StorageService::new(
                Arc::new(other_store),
                Arc::new(InMemorySessionStore::new()),
            ));
            let _ = other_storage.local_for(gosub_engine::zone::ZoneId::new(), &PartitionKey::None, &origin);
            let other = match engine
                .zone_builder()
                .services(ZoneServices {
                    storage: other_storage,
                    ..ZoneServices::default()
                })
                .create()
            {
                Ok(zone) => zone,
                Err(e) => {
                    eprintln!("could not create the second zone: {e}");
                    return 1;
                }
            };
            engine.close_zone(other).await;
            if area.get_item("k").as_deref() != Some("v") || storage.local_store().service_pid() != Some(pid) {
                eprintln!(
                    "closing an in-process zone ended another zone's storage service (pid {pid} -> {:?})",
                    storage.local_store().service_pid()
                );
                return 1;
            }
            println!("an in-process zone on the same directory leaves the service alone");
            let _ = engine.shutdown().await;
            0
        });
        let files = std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0);
        let _ = std::fs::remove_dir_all(&dir);
        if code == 0 && files == 0 {
            eprintln!("the service wrote nothing to the storage directory");
            return 1;
        }
        code
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the storage service is Linux-only");
        2
    }
}

/// The `comm` of every direct child of this process.
#[cfg(target_os = "linux")]
fn child_names() -> Vec<String> {
    let me = std::process::id().to_string();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let status = std::fs::read_to_string(entry.path().join("status")).ok()?;
            let mut comm = String::new();
            let mut ppid = String::new();
            for line in status.lines() {
                if let Some(v) = line.strip_prefix("Name:\t") {
                    comm = v.trim().to_string();
                } else if let Some(v) = line.strip_prefix("PPid:\t") {
                    ppid = v.trim().to_string();
                }
            }
            (ppid == me).then_some(comm)
        })
        .collect()
}

/// Whether this process has a direct child whose `comm` is `name`.
#[cfg(target_os = "linux")]
fn has_child_named(name: &str) -> bool {
    let me = std::process::id().to_string();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    entries.flatten().any(|entry| {
        let status = std::fs::read_to_string(entry.path().join("status")).unwrap_or_default();
        let mut comm = "";
        let mut ppid = "";
        for line in status.lines() {
            if let Some(v) = line.strip_prefix("Name:\t") {
                comm = v.trim();
            } else if let Some(v) = line.strip_prefix("PPid:\t") {
                ppid = v.trim();
            }
        }
        ppid == me && comm == name
    })
}

/// Storage service round trip, origin isolation, a refused oversize write,
/// persistence across a restart of the service.
fn storage() -> i32 {
    #[cfg(target_os = "linux")]
    {
        use gosub_engine::storage::{
            InMemorySessionStore, LocalStore as _, PartitionKey, ServiceLocalStore, StorageService,
        };
        use gosub_engine::zone::ZoneId;

        let dir = std::env::temp_dir().join(format!("gosub-storage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let origin = |s: &str| url::Url::parse(s).map(|u| u.origin());
        let (Ok(a_origin), Ok(b_origin)) = (origin("https://a.test"), origin("https://b.test")) else {
            eprintln!("bad test origins");
            return 1;
        };
        let zone = ZoneId::new();

        let run = |expect_remote: bool| -> Result<(), String> {
            let store = Arc::new(ServiceLocalStore::new(&dir).map_err(|e| e.to_string())?);
            let a = store
                .area(zone, &PartitionKey::None, &a_origin)
                .map_err(|e| e.to_string())?;
            if expect_remote && !store.is_remote() {
                return Err("the storage service did not start; areas are in-process".into());
            }
            if a.get_item("k").is_none() {
                a.set_item("k", "1").map_err(|e| e.to_string())?;
                a.set_item("k2", "2").map_err(|e| e.to_string())?;
                let b = store
                    .area(zone, &PartitionKey::None, &b_origin)
                    .map_err(|e| e.to_string())?;
                if b.get_item("k").is_some() {
                    return Err("another origin must not see this origin's item".into());
                }
                if a.len() != 2 || a.get_item("k2").as_deref() != Some("2") {
                    return Err(format!("len/get wrong: len {} k2 {:?}", a.len(), a.get_item("k2")));
                }
                a.remove_item("k2").map_err(|e| e.to_string())?;
                if a.keys() != vec!["k".to_string()] {
                    return Err(format!("keys after remove: {:?}", a.keys()));
                }
                // `b` was handed out and never written: not one of the zone's areas.
                let areas = store.areas(zone).map_err(|e| e.to_string())?;
                if areas != vec![(PartitionKey::None, a_origin.clone())] {
                    return Err(format!("the zone's areas through the service: {areas:?}"));
                }
                // A site clear through the service: the site's own area and what a
                // third party stored under it go, the other site stays.
                let site_zone = ZoneId::new();
                let under_a = PartitionKey::TopLevel(a_origin.clone());
                for (part, origin) in [
                    (&PartitionKey::None, &a_origin),
                    (&under_a, &b_origin),
                    (&PartitionKey::None, &b_origin),
                ] {
                    store
                        .area(site_zone, part, origin)
                        .and_then(|area| area.set_item("k", "1"))
                        .map_err(|e| e.to_string())?;
                }
                let service = StorageService::new(Arc::clone(&store) as _, Arc::new(InMemorySessionStore::new()));
                service
                    .clear_local_site(site_zone, "a.test")
                    .map_err(|e| e.to_string())?;
                let left = service.local_areas(site_zone).map_err(|e| e.to_string())?;
                if left != vec![(PartitionKey::None, b_origin.clone())] {
                    return Err(format!("a site clear through the service left {left:?}"));
                }
                let huge = "v".repeat(gosub_engine::storage::file_store::MAX_VALUE_BYTES + 1);
                if a.set_item("huge", &huge).is_ok() {
                    return Err("an oversize value must be refused".into());
                }
                if a.get_item("k").as_deref() != Some("1") {
                    return Err("the service must survive a refused write".into());
                }
                // A partition name past its cap takes no first item: a zone's
                // listing must fit one frame.
                let long =
                    PartitionKey::Custom("p".repeat(gosub_engine::storage::file_store::MAX_PARTITION_NAME_BYTES));
                let refused = store
                    .area(site_zone, &long, &a_origin)
                    .and_then(|area| area.set_item("k", "1"));
                if refused.is_ok() {
                    return Err("a partition name past its cap must be refused".into());
                }
                if service.local_areas(site_zone).map_err(|e| e.to_string())? != left {
                    return Err("a refused partition must not be listed".into());
                }
                println!("set/get/keys/remove/quota through the service ok");
            } else {
                if a.get_item("k").as_deref() != Some("1") || a.len() != 1 {
                    return Err(format!("state did not persist across a restart: {:?}", a.keys()));
                }
                if store.areas(zone).map_err(|e| e.to_string())?.len() != 1 {
                    return Err("the zone's areas did not persist across a restart".into());
                }
                a.clear().map_err(|e| e.to_string())?;
                if !a.is_empty() {
                    return Err("clear must empty the area".into());
                }
                if !store.areas(zone).map_err(|e| e.to_string())?.is_empty() {
                    return Err("a cleared area must leave the zone's areas".into());
                }
                println!("state persisted across a service restart");
            }
            store.shutdown();
            Ok(())
        };
        let outcome = run(true).and_then(|()| run(true));
        let _ = std::fs::remove_dir_all(&dir);
        match outcome {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{e}");
                1
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("the storage service is Linux-only");
        2
    }
}

/// The transport on its own: does a request survive the round trip through a
/// separate, sandboxed process and come back intact?
fn direct() -> i32 {
    use gosub_engine::net::process::client::NetProcess;
    use gosub_engine::net::process::protocol::FetchOutcome;

    let Ok((port, server)) = serve_once() else {
        eprintln!("could not start the test server");
        return 1;
    };

    let net = match NetProcess::spawn(None, gosub_engine::net::FetcherSettings::default()) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("could not spawn the network process: {e}");
            return 1;
        }
    };

    // `fetch` is async (the broker awaits it on its I/O runtime); the harness
    // has no runtime of its own, so give it a small one.
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        eprintln!("could not start a runtime");
        return 1;
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let out = gosub_engine::net::process::client::Outbound {
        headers: vec![("accept".into(), "text/html".into())],
        ..gosub_engine::net::process::client::Outbound::get(format!("http://127.0.0.1:{port}/"))
    };
    let outcome = runtime.block_on(net.fetch(out, &cancel, None)).outcome;
    net.shutdown();
    drop(server);

    match outcome {
        FetchOutcome::Ok { status, body, .. } => {
            if status != 200 {
                eprintln!("expected status 200, got {status}");
                return 1;
            }
            if body != BODY.as_bytes() {
                eprintln!(
                    "body did not survive the round trip: {:?}",
                    String::from_utf8_lossy(&body)
                );
                return 1;
            }
            0
        }
        FetchOutcome::Streaming { .. } => {
            eprintln!("a buffered request came back streamed");
            1
        }
        FetchOutcome::Error(e)
        | FetchOutcome::Failed { message: e, .. }
        | FetchOutcome::CertificateChanged { message: e, .. }
        | FetchOutcome::IdentityAsked { message: e, .. } => {
            eprintln!("fetch through the network process failed: {e}");
            1
        }
        FetchOutcome::TooLarge { max } => {
            eprintln!("fetch through the network process failed: body over {max} bytes");
            1
        }
    }
}

/// What a request through the network process reports back: the same events
/// an in-process fetch raises, in order, ending exactly once - whether the
/// child ended it, the broker cancelled it, or the body streamed past the reply.
fn net_events() -> i32 {
    use gosub_engine::net::events::NetEvent;
    use gosub_engine::net::process::client::{NetProcess, Outbound};
    use gosub_engine::net::process::protocol::FetchOutcome;
    use gosub_sonar::net::observer::NetObserver;

    /// Records the name of every event, in order.
    #[derive(Default)]
    struct Recorder(parking_lot::Mutex<Vec<String>>);
    impl NetObserver for Recorder {
        fn on_event(&self, ev: NetEvent) {
            let name = match &ev {
                NetEvent::DnsResolved { .. } => "DnsResolved",
                NetEvent::Connected { .. } => "Connected",
                NetEvent::RequestSent { .. } => "RequestSent",
                NetEvent::Started { .. } => "Started",
                NetEvent::Redirected { .. } => "Redirected",
                NetEvent::ResponseHeaders { .. } => "ResponseHeaders",
                NetEvent::ResponseConnection { .. } => "ResponseConnection",
                NetEvent::Progress { .. } => "Progress",
                NetEvent::Finished { .. } => "Finished",
                NetEvent::Failed { .. } => "Failed",
                NetEvent::Cancelled { .. } => "Cancelled",
                NetEvent::Blocked { .. } => "Blocked",
                NetEvent::TlsFailed { .. } => "TlsFailed",
                NetEvent::BodyPreview { .. } => "BodyPreview",
                NetEvent::Retrying { .. } => "Retrying",
                NetEvent::SecurityUpgraded { .. } => "SecurityUpgraded",
                NetEvent::RequestModified { .. } => "RequestModified",
                NetEvent::CorsPreflight { .. } => "CorsPreflight",
                NetEvent::CorsPreflightDone { .. } => "CorsPreflightDone",
                NetEvent::AuthRequired { .. } => "AuthRequired",
                NetEvent::Cache { .. } => "Cache",
                _ => "Other",
            };
            self.0.lock().push(name.to_string());
        }
    }
    impl Recorder {
        fn names(&self) -> Vec<String> {
            self.0.lock().clone()
        }
        fn terminals(&self) -> Vec<String> {
            self.names()
                .into_iter()
                .filter(|n| matches!(n.as_str(), "Finished" | "Failed" | "Cancelled"))
                .collect()
        }
        /// Wait a little for the last event: it may still be on the link.
        fn wait_for_terminal(&self) -> bool {
            for _ in 0..50 {
                if !self.terminals().is_empty() {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            false
        }
    }
    fn position(names: &[String], what: &str) -> Option<usize> {
        names.iter().position(|n| n == what)
    }

    let Ok((port, server)) = serve_once() else {
        eprintln!("could not start the test server");
        return 1;
    };
    let net = match NetProcess::spawn(None, gosub_engine::net::FetcherSettings::default()) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("could not spawn the network process: {e}");
            return 1;
        }
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        eprintln!("could not start a runtime");
        return 1;
    };

    // 1. A buffered request: the events of a whole fetch, in order, one end.
    let recorder = Arc::new(Recorder::default());
    let cancel = tokio_util::sync::CancellationToken::new();
    let outcome = runtime
        .block_on(net.fetch(
            Outbound::get(format!("http://127.0.0.1:{port}/")),
            &cancel,
            Some(recorder.clone()),
        ))
        .outcome;
    drop(server);
    if !matches!(outcome, FetchOutcome::Ok { status: 200, .. }) {
        eprintln!("the buffered fetch did not succeed: {outcome:?}");
        net.shutdown();
        return 1;
    }
    recorder.wait_for_terminal();
    let names = recorder.names();
    println!("buffered: {}", names.join(" "));
    let order = [
        "Started",
        "RequestSent",
        "ResponseHeaders",
        "ResponseConnection",
        "Finished",
    ];
    let positions: Vec<Option<usize>> = order.iter().map(|w| position(&names, w)).collect();
    if positions.iter().any(Option::is_none) || positions.windows(2).any(|w| w[0] >= w[1]) {
        eprintln!("expected {} in order, got {}", order.join(" < "), names.join(" "));
        net.shutdown();
        return 1;
    }
    if recorder.terminals().len() != 1 {
        eprintln!("a buffered request must end exactly once: {:?}", recorder.terminals());
        net.shutdown();
        return 1;
    }

    // 2. A request the broker cancels before the server answers: the child
    // reports nothing terminal, so the broker ends it, once, as cancelled.
    let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:0") else {
        eprintln!("could not bind a silent server");
        net.shutdown();
        return 1;
    };
    let silent_port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    let silent = std::thread::spawn(move || {
        // Accept, say nothing, hold the socket until the test is over.
        if let Ok((socket, _)) = listener.accept() {
            std::thread::sleep(std::time::Duration::from_secs(3));
            drop(socket);
        }
    });
    let recorder2 = Arc::new(Recorder::default());
    let cancel2 = tokio_util::sync::CancellationToken::new();
    let outcome = runtime.block_on(async {
        let c = cancel2.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            c.cancel();
        });
        net.fetch(
            Outbound::get(format!("http://127.0.0.1:{silent_port}/")),
            &cancel2,
            Some(recorder2.clone()),
        )
        .await
        .outcome
    });
    if !matches!(outcome, FetchOutcome::Error(_)) {
        eprintln!("a cancelled fetch should not succeed: {outcome:?}");
        net.shutdown();
        return 1;
    }
    recorder2.wait_for_terminal();
    println!("cancelled: {}", recorder2.names().join(" "));
    if recorder2.terminals() != ["Cancelled"] {
        eprintln!(
            "a cancelled request must end exactly once, as cancelled: {:?}",
            recorder2.terminals()
        );
        net.shutdown();
        return 1;
    }
    let _ = silent.join();

    // 3. A streamed body: the reply carries the head, the end comes after it.
    #[cfg(target_os = "linux")]
    {
        let expected: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let Ok((port, server)) = serve_once_bytes(expected, "application/octet-stream") else {
            eprintln!("could not start the streaming server");
            net.shutdown();
            return 1;
        };
        let recorder3 = Arc::new(Recorder::default());
        let cancel3 = tokio_util::sync::CancellationToken::new();
        let out = Outbound {
            streaming: true,
            ..Outbound::get(format!("http://127.0.0.1:{port}/"))
        };
        let reply = runtime.block_on(net.fetch(out, &cancel3, Some(recorder3.clone())));
        let (FetchOutcome::Streaming { .. }, Some(ring)) = (&reply.outcome, reply.ring) else {
            eprintln!("expected a streamed reply with its ring: {:?}", reply.outcome);
            net.shutdown();
            return 1;
        };
        let mut consumer = match gosub_ipc::ring::RingConsumer::open(ring) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("could not open the ring: {e}");
                net.shutdown();
                return 1;
            }
        };
        let mut received = 0usize;
        let mut buf = [0u8; 4096];
        loop {
            match consumer.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => received += n,
                Err(e) => {
                    eprintln!("ring read failed: {e}");
                    net.shutdown();
                    return 1;
                }
            }
        }
        drop(server);
        if !recorder3.wait_for_terminal() {
            eprintln!("the streamed request never ended: {}", recorder3.names().join(" "));
            net.shutdown();
            return 1;
        }
        println!(
            "streamed {received} bytes past the peek: {}",
            recorder3.names().join(" ")
        );
        if recorder3.terminals() != ["Finished"] {
            eprintln!(
                "a streamed request must end exactly once, finished: {:?}",
                recorder3.terminals()
            );
            net.shutdown();
            return 1;
        }

        // 4. A streamed body nobody reads: the consumer is dropped at once
        // (the page was left while it loaded), as the broker's own consumer is
        // when its body is abandoned. Bigger than the ring, so the pump in the
        // network process is waiting for room when the consumer lets go, and
        // abandons the body. The request must still end, exactly once.
        let expected: Vec<u8> = (0..4_000_000u32).map(|i| (i % 253) as u8).collect();
        let Ok((port, server)) = serve_once_bytes(expected, "application/octet-stream") else {
            eprintln!("could not start the second streaming server");
            net.shutdown();
            return 1;
        };
        let recorder4 = Arc::new(Recorder::default());
        let cancel4 = tokio_util::sync::CancellationToken::new();
        let out = Outbound {
            streaming: true,
            ..Outbound::get(format!("http://127.0.0.1:{port}/"))
        };
        let reply = runtime.block_on(net.fetch(out, &cancel4, Some(recorder4.clone())));
        let (FetchOutcome::Streaming { .. }, Some(ring)) = (&reply.outcome, reply.ring) else {
            eprintln!("expected a streamed reply with its ring: {:?}", reply.outcome);
            net.shutdown();
            return 1;
        };
        match gosub_ipc::ring::RingConsumer::open(ring) {
            Ok(consumer) => drop(consumer),
            Err(e) => {
                eprintln!("could not open the ring: {e}");
                net.shutdown();
                return 1;
            }
        }
        drop(server);
        if !recorder4.wait_for_terminal() {
            eprintln!(
                "a streamed request whose body was abandoned never ended: {}",
                recorder4.names().join(" ")
            );
            net.shutdown();
            return 1;
        }
        println!("abandoned stream: {}", recorder4.names().join(" "));
        if recorder4.terminals().len() != 1 {
            eprintln!("an abandoned stream must end exactly once: {:?}", recorder4.terminals());
            net.shutdown();
            return 1;
        }
    }

    // 5. Two identical requests at once share one fetch in the child, and the one that
    // joined names the other by the id the engine gave it, not one the child made up.
    struct Joins(
        parking_lot::Mutex<Vec<Option<gosub_sonar::types::RequestId>>>,
        std::sync::mpsc::Sender<()>,
    );
    impl NetObserver for Joins {
        fn on_event(&self, ev: NetEvent) {
            if let NetEvent::Accepted { joined, .. } = ev {
                self.0.lock().push(joined);
                let _ = self.1.send(());
            }
        }
    }
    let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:0") else {
        eprintln!("could not bind a slow server");
        net.shutdown();
        return 1;
    };
    let slow_port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    let (accepted_tx, accepted) = std::sync::mpsc::channel();
    let slow = std::thread::spawn(move || {
        // Answer once both requests were taken, so the second finds the first still in
        // flight; a request that never comes is waited for a few seconds only.
        if let Ok((mut socket, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf);
            for _ in 0..2 {
                let _ = accepted.recv_timeout(std::time::Duration::from_secs(5));
            }
            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        }
    });
    let ids = [
        gosub_sonar::types::RequestId::new(),
        gosub_sonar::types::RequestId::new(),
    ];
    let joins = [
        Arc::new(Joins(Default::default(), accepted_tx.clone())),
        Arc::new(Joins(Default::default(), accepted_tx)),
    ];
    let request = |i: usize| Outbound {
        req_id: Some(ids[i]),
        ..Outbound::get(format!("http://127.0.0.1:{slow_port}/same"))
    };
    let cancel5 = tokio_util::sync::CancellationToken::new();
    let (first, second) = runtime.block_on(async {
        tokio::join!(
            net.fetch(request(0), &cancel5, Some(joins[0].clone())),
            net.fetch(request(1), &cancel5, Some(joins[1].clone())),
        )
    });
    // Only a server that answered has ended; one nothing reached is left behind.
    if !matches!(first.outcome, FetchOutcome::Ok { status: 200, .. })
        || !matches!(second.outcome, FetchOutcome::Ok { status: 200, .. })
    {
        eprintln!(
            "two identical requests did not both succeed: {:?} {:?}",
            first.outcome, second.outcome
        );
        net.shutdown();
        return 1;
    }
    let _ = slow.join();
    let seen: Vec<Vec<_>> = joins.iter().map(|j| j.0.lock().clone()).collect();
    println!("joined: {seen:?}");
    let named = match (&seen[0][..], &seen[1][..]) {
        ([None], [Some(leader)]) => *leader == ids[0],
        ([Some(leader)], [None]) => *leader == ids[1],
        _ => false,
    };
    if !named {
        eprintln!("expected one request to join the other's fetch and name it ({ids:?}), got {seen:?}");
        net.shutdown();
        return 1;
    }

    net.shutdown();
    0
}

/// A buffered body past the IPC frame cap: the network process cannot send it,
/// and must say so rather than leave the broker waiting out its reply timeout.
/// The link must still serve afterwards.
fn oversized() -> i32 {
    use gosub_engine::net::process::client::{NetProcess, Outbound};
    use gosub_engine::net::process::protocol::FetchOutcome;

    // Past one frame. On Linux it crosses whole, as a sealed memfd behind its head;
    // elsewhere there is no memfd, and it is refused before anything is written.
    let size = gosub_ipc::endpoint::MAX_FRAME_LEN as usize + 1024 * 1024;
    let body: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    let Ok((port, server)) = serve_once_bytes(body.clone(), "application/octet-stream") else {
        eprintln!("could not start the test server");
        return 1;
    };
    let net = match NetProcess::spawn(None, gosub_engine::net::FetcherSettings::default()) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("could not spawn the network process: {e}");
            return 1;
        }
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        eprintln!("could not start a runtime");
        return 1;
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let started = std::time::Instant::now();
    let outcome = runtime
        .block_on(net.fetch(Outbound::get(format!("http://127.0.0.1:{port}/")), &cancel, None))
        .outcome;
    let elapsed = started.elapsed();
    drop(server);
    match outcome {
        FetchOutcome::Ok { body: got, .. } if cfg!(target_os = "linux") => {
            if got != body {
                eprintln!("the {size}-byte body arrived as {} bytes, or changed", got.len());
                net.shutdown();
                return 1;
            }
            println!("{size}-byte body crossed whole in {elapsed:?}");
        }
        FetchOutcome::Error(e) if !cfg!(target_os = "linux") && e.contains("too large") => {
            println!("oversized body refused in {elapsed:?}: {e}");
        }
        FetchOutcome::Error(e)
        | FetchOutcome::Failed { message: e, .. }
        | FetchOutcome::CertificateChanged { message: e, .. }
        | FetchOutcome::IdentityAsked { message: e, .. } => {
            eprintln!("the oversized body failed: {e}");
            net.shutdown();
            return 1;
        }
        FetchOutcome::TooLarge { max } => {
            eprintln!("the oversized body failed: over {max} bytes, but nothing set a limit");
            net.shutdown();
            return 1;
        }
        FetchOutcome::Ok { body, .. } => {
            eprintln!("a {}-byte body cannot have crossed a frame here", body.len());
            net.shutdown();
            return 1;
        }
        FetchOutcome::Streaming { .. } => {
            eprintln!("a buffered request came back streamed");
            net.shutdown();
            return 1;
        }
    }
    if elapsed > std::time::Duration::from_secs(30) {
        eprintln!("the answer took {elapsed:?}: that is the reply timeout, not an answer");
        net.shutdown();
        return 1;
    }

    // Either way the link still works: nothing was left half-written on it.
    let Ok((port, server)) = serve_once() else {
        eprintln!("could not start the second test server");
        return 1;
    };
    let outcome = runtime
        .block_on(net.fetch(Outbound::get(format!("http://127.0.0.1:{port}/")), &cancel, None))
        .outcome;
    net.shutdown();
    drop(server);
    match outcome {
        FetchOutcome::Ok { status: 200, .. } => 0,
        FetchOutcome::Ok { status, .. } => {
            eprintln!("second fetch: status {status}");
            1
        }
        FetchOutcome::Error(e)
        | FetchOutcome::Failed { message: e, .. }
        | FetchOutcome::CertificateChanged { message: e, .. }
        | FetchOutcome::IdentityAsked { message: e, .. } => {
            eprintln!("the link did not survive the oversized body: {e}");
            1
        }
        FetchOutcome::TooLarge { max } => {
            eprintln!("second fetch: body over {max} bytes, but nothing set a limit");
            1
        }
        FetchOutcome::Streaming { .. } => {
            eprintln!("second fetch: a buffered request came back streamed");
            1
        }
    }
}

/// A server that answers every request with a page fresh for ten minutes and counts the
/// requests by path; `/big` is 4 KiB, `/img` shows the image `/i.png`, and `/nsimg` the image
/// `/ns.png`, which is `no-store`.
fn serve_cacheable() -> std::io::Result<(u16, Arc<parking_lot::Mutex<Vec<String>>>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let Some(path) = request.split_whitespace().nth(1).map(str::to_string) else {
                continue;
            };
            let (content_type, body) = match path.as_str() {
                "/big" => ("text/html", "x".repeat(4096).into_bytes()),
                "/img" => (
                    "text/html",
                    b"<html><body><img src=\"/i.png\" width=\"8\" height=\"8\"></body></html>".to_vec(),
                ),
                "/nsimg" => (
                    "text/html",
                    b"<html><body><img src=\"/ns.png\" width=\"8\" height=\"8\"></body></html>".to_vec(),
                ),
                "/i.png" | "/ns.png" => ("image/png", SAMPLE_PNG.to_vec()),
                _ => ("text/html", b"<html><body>page</body></html>".to_vec()),
            };
            let cache_control = if path == "/ns.png" { "no-store" } else { "max-age=600" };
            log.lock().push(path);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nCache-Control: {cache_control}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    Ok((port, seen))
}

/// A request's cache mode and body limit hold in the network process too: a reload of a
/// source view or of a page asks the server again although the page is fresh in the cache,
/// and a source fetch over `net.document.max_bytes` is refused.
fn engine_cache_mode() -> i32 {
    use gosub_config::settings::Setting;
    use gosub_engine::events::{EngineEvent, NavigationEvent, SourceToken, TabCommand};

    use gosub_engine::zone::ZoneServices;
    use gosub_engine::GosubEngine;
    use gosub_render_pipeline::render::backends::null::NullBackend;
    use gosub_render_pipeline::render::DefaultCompositor;

    let Ok((port, seen)) = serve_cacheable() else {
        eprintln!("could not start the test server");
        return 1;
    };
    let asked = |path: &str| seen.lock().iter().filter(|p| *p == path).count();
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("could not build a runtime: {e}");
            return 1;
        }
    };

    runtime.block_on(async move {
        let mut engine: GosubEngine = GosubEngine::new(
            None,
            Arc::new(NullBackend::new()),
            Arc::new(DefaultCompositor::default()),
        );
        for (key, value) in [
            ("security.network_process", Setting::Bool(true)),
            ("net.document.max_bytes", Setting::UInt(1024)),
        ] {
            if let Err(e) = engine.settings().set(key, value) {
                eprintln!("could not set {key}: {e}");
                return 1;
            }
        }
        let mut events = engine.subscribe_events();
        let Ok(run) = engine.start() else {
            eprintln!("engine failed to start");
            return 1;
        };
        tokio::spawn(run);
        // Without one the fetches below would be the in-process fetcher's, and pass as well.
        if engine.net_process_pid().await.is_none() {
            eprintln!("no network process is running");
            return 1;
        }
        let services = ZoneServices::default();
        let Ok(mut zone) = engine.zone_builder().services(services).create() else {
            eprintln!("could not create a zone");
            return 1;
        };
        let Ok(tab) = zone.tab_builder().create().await else {
            eprintln!("could not create a tab");
            return 1;
        };

        let page = format!("http://127.0.0.1:{port}/page");
        let mut next_token = 0;
        let mut source = async |url: &str, reload: Option<bool>| -> Result<bytes::Bytes, String> {
            next_token += 1;
            let token = SourceToken(next_token);
            tab.send(TabCommand::FetchSource {
                url: url.to_string(),
                token,
                reload,
            })
            .await
            .map_err(|e| format!("send: {e:?}"))?;
            let wait = async {
                loop {
                    if let Ok(EngineEvent::SourceFetched { token: t, result, .. }) = events.recv().await {
                        if t == token {
                            return result.map(|body| body.body);
                        }
                    }
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(30), wait)
                .await
                .map_err(|_| "no answer".to_string())?
        };

        let steps: [(&str, Option<bool>, usize); 4] = [
            ("first look", None, 1),
            ("second look, from the cache", None, 1),
            ("reload", Some(false), 2),
            ("reload ignoring the cache", Some(true), 3),
        ];
        for (what, reload, want) in steps {
            match source(&page, reload).await {
                Err(e) => {
                    eprintln!("{what}: {e}");
                    return 1;
                }
                Ok(body) if body != b"<html><body>page</body></html>"[..] => {
                    eprintln!("{what}: the source view came back with {body:?}, not the page");
                    return 1;
                }
                Ok(_) => {}
            }
            if asked("/page") != want {
                eprintln!("{what}: the server was asked {} times, not {want}", asked("/page"));
                return 1;
            }
        }
        // Refused by the limit, not by a timeout or a send that failed, and only after the
        // server was asked: the source view reports the error's text.
        let limit = gosub_sonar::net::types::NetError::BodyTooLarge { max: 1024 }.to_string();
        match source(&format!("http://127.0.0.1:{port}/big"), None).await {
            Err(e) if e == limit && asked("/big") == 1 => {}
            Err(e) if e == limit => {
                eprintln!(
                    "the 4 KiB source was refused, but the server was asked {} times, not once",
                    asked("/big")
                );
                return 1;
            }
            Err(e) => {
                eprintln!("the 4 KiB source failed with {e:?}, not the document limit's {limit:?}");
                return 1;
            }
            Ok(body) => {
                eprintln!(
                    "a {}-byte source over the 1024-byte document limit was read whole",
                    body.len()
                );
                return 1;
            }
        }
        drop(source);

        // The engine's own reload, the same way.
        let before = asked("/page");
        let finished = async |events: &mut tokio::sync::broadcast::Receiver<EngineEvent>| {
            let wait = async {
                loop {
                    if let Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    }) = events.recv().await
                    {
                        return;
                    }
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(30), wait)
                .await
                .is_ok()
        };
        let mut events = engine.subscribe_events();
        if tab.navigate(page.clone()).await.is_err() || !finished(&mut events).await {
            eprintln!("the page did not load");
            return 1;
        }
        // The source fetches left a fresh copy, which the navigation is answered from.
        let cached = asked("/page");
        if cached != before {
            eprintln!("the navigation asked the server ({before} times before it, {cached} after)");
            return 1;
        }
        if tab.send(TabCommand::Reload { ignore_cache: false }).await.is_err() || !finished(&mut events).await {
            eprintln!("the reload did not finish");
            return 1;
        }
        if asked("/page") != cached + 1 {
            eprintln!("a reload was answered from the cache (the server was asked {cached} times, as before it)");
            return 1;
        }

        engine.close_zone(zone).await;
        let _ = engine.shutdown().await;
        0
    })
}

/// A tab's disabled cache holds in the network process too: with it set, a page fresh in the
/// cache is asked for again, by a navigation and by a source view, and a page not in the cache
/// is stored all the same; cleared, the stored copies answer.
fn engine_cache_disabled() -> i32 {
    use gosub_config::settings::Setting;
    use gosub_engine::events::{EngineEvent, NavigationEvent, SourceToken, TabCommand};

    use gosub_engine::zone::ZoneServices;
    use gosub_engine::GosubEngine;
    use gosub_render_pipeline::render::backends::null::NullBackend;
    use gosub_render_pipeline::render::DefaultCompositor;

    let Ok((port, seen)) = serve_cacheable() else {
        eprintln!("could not start the test server");
        return 1;
    };
    let asked = |path: &str| seen.lock().iter().filter(|p| *p == path).count();
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("could not build a runtime: {e}");
            return 1;
        }
    };

    runtime.block_on(async move {
        let mut engine: GosubEngine = GosubEngine::new(
            None,
            Arc::new(NullBackend::new()),
            Arc::new(DefaultCompositor::default()),
        );
        if let Err(e) = engine.settings().set("security.network_process", Setting::Bool(true)) {
            eprintln!("could not set security.network_process: {e}");
            return 1;
        }
        let mut events = engine.subscribe_events();
        let Ok(run) = engine.start() else {
            eprintln!("engine failed to start");
            return 1;
        };
        tokio::spawn(run);
        let services = ZoneServices::default();
        let Ok(mut zone) = engine.zone_builder().services(services).create() else {
            eprintln!("could not create a zone");
            return 1;
        };
        let Ok(tab) = zone.tab_builder().create().await else {
            eprintln!("could not create a tab");
            return 1;
        };
        // Without one the requests below would be the in-process fetcher's, and pass as well.
        if engine.net_process_pid().await.is_none() {
            eprintln!("no network process is running");
            return 1;
        }

        let page = format!("http://127.0.0.1:{port}/page");
        let cold = format!("http://127.0.0.1:{port}/cold");
        let mut load = async |url: &str| -> bool {
            if tab.navigate(url).await.is_err() {
                return false;
            }
            let wait = async {
                loop {
                    if let Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    }) = events.recv().await
                    {
                        return;
                    }
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(30), wait)
                .await
                .is_ok()
        };

        for (what, want) in [("first load", 1), ("second load, from the cache", 1)] {
            if !load(&page).await {
                eprintln!("{what}: the page did not load");
                return 1;
            }
            if asked("/page") != want {
                eprintln!("{what}: the server was asked {} times, not {want}", asked("/page"));
                return 1;
            }
        }

        if tab.send(TabCommand::SetCacheDisabled { disabled: true }).await.is_err() {
            eprintln!("could not disable the cache");
            return 1;
        }
        if !load(&page).await {
            eprintln!("the page did not load with the cache disabled");
            return 1;
        }
        if asked("/page") != 2 {
            eprintln!("with the cache disabled the cache answered the navigation");
            return 1;
        }

        let token = SourceToken(1);
        let mut source_events = engine.subscribe_events();
        if tab
            .send(TabCommand::FetchSource {
                url: page.clone(),
                token,
                reload: None,
            })
            .await
            .is_err()
        {
            eprintln!("could not ask for the source");
            return 1;
        }
        let wait = async {
            loop {
                if let Ok(EngineEvent::SourceFetched { token: t, result, .. }) = source_events.recv().await {
                    if t == token {
                        return result.map(|source| source.body.len());
                    }
                }
            }
        };
        match tokio::time::timeout(std::time::Duration::from_secs(30), wait).await {
            Err(_) => {
                eprintln!("the source did not arrive");
                return 1;
            }
            Ok(Err(e)) => {
                eprintln!("the source view failed: {e:?}");
                return 1;
            }
            Ok(Ok(len)) if len != "<html><body>page</body></html>".len() => {
                eprintln!("the source view came back with {len} bytes, not the page");
                return 1;
            }
            Ok(Ok(_)) => {}
        }
        if asked("/page") != 3 {
            eprintln!("with the cache disabled the cache answered the source view");
            return 1;
        }
        // Not in the cache before: only a store made with the cache disabled answers it below.
        if !load(&cold).await || asked("/cold") != 1 {
            eprintln!("the first load of /cold with the cache disabled failed");
            return 1;
        }

        if tab
            .send(TabCommand::SetCacheDisabled { disabled: false })
            .await
            .is_err()
        {
            eprintln!("could not enable the cache");
            return 1;
        }
        for (url, path, want) in [(&page, "/page", 3), (&cold, "/cold", 1)] {
            if !load(url).await {
                eprintln!("{path} did not load with the cache enabled again");
                return 1;
            }
            if asked(path) != want {
                eprintln!(
                    "with the cache enabled again the server was asked for {path} {} times, not {want}",
                    asked(path)
                );
                return 1;
            }
        }

        engine.close_zone(zone).await;
        let _ = engine.shutdown().await;
        0
    })
}

/// The wiring: with isolation on, does an ordinary navigation still resolve -
/// through the child process rather than an in-process fetcher?
fn engine() -> i32 {
    use gosub_config::settings::Setting;
    use gosub_engine::events::{EngineEvent, NavigationEvent};

    use gosub_engine::zone::ZoneServices;
    use gosub_engine::GosubEngine;
    use gosub_render_pipeline::render::backends::null::NullBackend;
    use gosub_render_pipeline::render::DefaultCompositor;

    let Ok((port, server)) = serve_once() else {
        eprintln!("could not start the test server");
        return 1;
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("could not build a runtime: {e}");
            return 1;
        }
    };

    let code = runtime.block_on(async move {
        let mut engine: GosubEngine = GosubEngine::new(
            None,
            Arc::new(NullBackend::new()),
            Arc::new(DefaultCompositor::default()),
        );

        // Read once when the I/O runtime starts, so it must be set before start().
        if let Err(e) = engine.settings().set("security.network_process", Setting::Bool(true)) {
            eprintln!("could not enable process isolation: {e}");
            return 1;
        }

        let mut events = engine.subscribe_events();
        let Ok(run) = engine.start() else {
            eprintln!("engine failed to start");
            return 1;
        };
        tokio::spawn(run);

        let services = ZoneServices::default();
        let Ok(mut zone) = engine.zone_builder().services(services).create() else {
            eprintln!("could not create a zone");
            return 1;
        };
        let Ok(tab) = zone.tab_builder().create().await else {
            eprintln!("could not create a tab");
            return 1;
        };
        if tab.navigate(format!("http://127.0.0.1:{port}/")).await.is_err() {
            eprintln!("navigate failed");
            return 1;
        }

        // The navigation is only meaningful if it *finished*: a failure would
        // also end the wait, so the variant is what is asserted.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                eprintln!("timed out waiting for the navigation to finish");
                return 1;
            }
            match tokio::time::timeout(remaining, events.recv()).await {
                Ok(Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                })) => break,
                Ok(Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Failed { error, .. },
                    ..
                })) => {
                    eprintln!("navigation failed: {error}");
                    return 1;
                }
                Ok(Ok(_)) => continue,
                Ok(Err(e)) => {
                    eprintln!("event channel closed: {e}");
                    return 1;
                }
                Err(_) => {
                    eprintln!("timed out waiting for the navigation to finish");
                    return 1;
                }
            }
        }

        engine.close_zone(zone).await;
        let _ = engine.shutdown().await;
        0
    });

    drop(server);
    code
}

/// A navigation through the network process reaches the embedder's resource
/// stream like an in-process one: the document request starts, says what it
/// was answered over, and ends. argv[2] `in-process` runs the same navigation
/// without the network process.
fn engine_net_events() -> i32 {
    use gosub_config::settings::Setting;
    use gosub_engine::events::{ConnectionPeer, EngineEvent, HttpVersion, NavigationEvent, ResourceEvent};

    use gosub_engine::zone::ZoneServices;
    use gosub_engine::GosubEngine;
    use gosub_render_pipeline::render::backends::null::NullBackend;
    use gosub_render_pipeline::render::DefaultCompositor;
    use std::collections::HashMap;

    let in_process = std::env::args().nth(2).as_deref() == Some("in-process");
    let Ok((port, server)) = serve_once() else {
        eprintln!("could not start the test server");
        return 1;
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("could not build a runtime: {e}");
            return 1;
        }
    };

    let code = runtime.block_on(async move {
        let mut engine: GosubEngine = GosubEngine::new(
            None,
            Arc::new(NullBackend::new()),
            Arc::new(DefaultCompositor::default()),
        );
        if let Err(e) = engine
            .settings()
            .set("security.network_process", Setting::Bool(!in_process))
        {
            eprintln!("could not set the network process: {e}");
            return 1;
        }
        let mut events = engine.subscribe_events();
        let mut resources = engine.subscribe_resource_events();
        let Ok(run) = engine.start() else {
            eprintln!("engine failed to start");
            return 1;
        };
        tokio::spawn(run);

        let services = ZoneServices::default();
        let Ok(mut zone) = engine.zone_builder().services(services).create() else {
            eprintln!("could not create a zone");
            return 1;
        };
        let Ok(tab) = zone.tab_builder().create().await else {
            eprintln!("could not create a tab");
            return 1;
        };
        let url = format!("http://127.0.0.1:{port}/");
        if tab.navigate(url.clone()).await.is_err() {
            eprintln!("navigate failed");
            return 1;
        }

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                eprintln!("timed out waiting for the navigation to finish");
                return 1;
            }
            match tokio::time::timeout(remaining, events.recv()).await {
                Ok(Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                })) => break,
                Ok(Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Failed { error, .. },
                    ..
                })) => {
                    eprintln!("navigation failed: {error}");
                    return 1;
                }
                Ok(Ok(_)) => continue,
                Ok(Err(e)) => {
                    eprintln!("event channel closed: {e}");
                    return 1;
                }
                Err(_) => {
                    eprintln!("timed out waiting for the navigation to finish");
                    return 1;
                }
            }
        }

        // Everything the resource stream has by now, by request: a start and
        // how it ended.
        let mut started: HashMap<String, String> = HashMap::new();
        let mut ended: HashMap<String, &'static str> = HashMap::new();
        let mut connections: HashMap<String, Vec<(HttpVersion, ConnectionPeer)>> = HashMap::new();
        loop {
            match tokio::time::timeout(std::time::Duration::from_millis(500), resources.recv()).await {
                Ok(Ok(update)) => match &update.event {
                    ResourceEvent::Started { request_id, url, .. } => {
                        started.insert(format!("{request_id:?}"), url.clone());
                    }
                    ResourceEvent::ResponseConnection {
                        request_id,
                        version,
                        peer,
                        ..
                    } => {
                        connections
                            .entry(format!("{request_id:?}"))
                            .or_default()
                            .push((*version, *peer));
                    }
                    ResourceEvent::Finished { request_id, .. } => {
                        ended.insert(format!("{request_id:?}"), "finished");
                    }
                    ResourceEvent::Failed { request_id, .. } => {
                        ended.insert(format!("{request_id:?}"), "failed");
                    }
                    ResourceEvent::Cancelled { request_id, .. } => {
                        ended.insert(format!("{request_id:?}"), "cancelled");
                    }
                    _ => {}
                },
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                _ => break,
            }
        }
        for (id, u) in &started {
            println!(
                "request {id} for {u}: {}",
                ended.get(id).copied().unwrap_or("never ended")
            );
        }
        let document = started.iter().find(|(_, u)| **u == url).map(|(id, _)| id.clone());
        let Some(document) = document else {
            eprintln!("the document request was never reported as started");
            return 1;
        };
        if ended.get(&document).copied() != Some("finished") {
            eprintln!("the document request did not finish: {:?}", ended.get(&document));
            return 1;
        }
        let server_addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let expected = [(HttpVersion::Http11, ConnectionPeer::Origin(server_addr))];
        if connections.get(&document).map(Vec::as_slice) != Some(&expected[..]) {
            eprintln!(
                "the document request should report one HTTP/1.1 response from {server_addr}, got {:?}",
                connections.get(&document)
            );
            return 1;
        }
        if let Some((id, u)) = started.iter().find(|(id, _)| !ended.contains_key(*id)) {
            eprintln!("request {id} for {u} started and never ended");
            return 1;
        }

        engine.close_zone(zone).await;
        let _ = engine.shutdown().await;
        0
    });

    drop(server);
    code
}

/// The `net.*` settings reach the fetchers in the network process: a navigation
/// leaves it with the `User-Agent` the settings name, and a request timeout set
/// there ends a request the server never answers. argv[2] picks the variant:
/// `default` (nothing set: the compat UA), `empty` (`net.user_agent` set to ""),
/// `custom` (a UA of its own), `timeout` (`net.timeout.request_secs` of 1) or
/// `dns-override` (the host is only in `dns.local.table`).
fn engine_net_settings() -> i32 {
    use gosub_config::settings::Setting;
    use gosub_engine::events::{EngineEvent, NavigationEvent};

    use gosub_engine::zone::ZoneServices;
    use gosub_engine::{GosubEngine, LoadError};
    use gosub_render_pipeline::render::backends::null::NullBackend;
    use gosub_render_pipeline::render::DefaultCompositor;

    // The network process reports a failure as text, so a timeout there arrives as `Other`
    // with the timeout's message rather than as `Timeout`.
    fn is_timeout(error: &LoadError) -> bool {
        match error {
            LoadError::Timeout { .. } => true,
            LoadError::Other { message } => message.contains("timed out"),
            _ => false,
        }
    }

    const CUSTOM_UA: &str = "GosubHarness/1.0 (net-settings)";

    let variant = std::env::args().nth(2).unwrap_or_default();
    let (user_agent, expected_ua, hold) = match variant.as_str() {
        "default" => (None, gosub_engine::net::default_user_agent(None), false),
        "empty" => (Some(""), gosub_engine::net::default_user_agent(None), false),
        "custom" => (Some(CUSTOM_UA), CUSTOM_UA.to_string(), false),
        "timeout" => (None, gosub_engine::net::default_user_agent(None), true),
        "dns-override" => (None, gosub_engine::net::default_user_agent(None), false),
        other => {
            eprintln!("unknown variant {other:?}; one of default, empty, custom, timeout, dns-override");
            return 2;
        }
    };
    // Only dns.local.table knows this name, so the request only arrives if the network
    // process got the table.
    let host = if variant == "dns-override" {
        "harness.test"
    } else {
        "127.0.0.1"
    };

    // Records the `User-Agent` of each request; answers it, or with `hold`
    // never does, for longer than the scenario waits.
    let Ok(listener) = TcpListener::bind("127.0.0.1:0") else {
        eprintln!("could not start the test server");
        return 1;
    };
    let Ok(port) = listener.local_addr().map(|a| a.port()) else {
        eprintln!("the test server has no port");
        return 1;
    };
    let seen: Arc<parking_lot::Mutex<Vec<String>>> = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let seen_srv = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let seen = Arc::clone(&seen_srv);
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 64 * 1024 {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let ua = head
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.trim().eq_ignore_ascii_case("user-agent"))
                    .map(|(_, value)| value.trim().to_string())
                    .unwrap_or_default();
                seen.lock().push(ua);
                if hold {
                    std::thread::sleep(std::time::Duration::from_secs(60));
                    return;
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    BODY.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(BODY.as_bytes());
            });
        }
    });

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("could not build a runtime: {e}");
            return 1;
        }
    };

    runtime.block_on(async move {
        let mut engine: GosubEngine = GosubEngine::new(
            None,
            Arc::new(NullBackend::new()),
            Arc::new(DefaultCompositor::default()),
        );
        let mut settings = vec![("security.network_process", Setting::Bool(true))];
        if let Some(ua) = user_agent {
            settings.push(("net.user_agent", Setting::String(ua.to_string())));
        }
        if hold {
            settings.push(("net.timeout.request_secs", Setting::UInt(1)));
        }
        if host != "127.0.0.1" {
            settings.push(("dns.local.table", Setting::Map(vec![format!("{host}=127.0.0.1")])));
        }
        for (key, value) in settings {
            if let Err(e) = engine.settings().set(key, value) {
                eprintln!("could not set {key}: {e}");
                return 1;
            }
        }
        let mut events = engine.subscribe_events();
        let Ok(run) = engine.start() else {
            eprintln!("engine failed to start");
            return 1;
        };
        tokio::spawn(run);
        if engine.net_process_pid().await.is_none() {
            eprintln!("the network process is not running: the request would be served in process");
            return 1;
        }

        let services = ZoneServices::default();
        let Ok(mut zone) = engine.zone_builder().services(services).create() else {
            eprintln!("could not create a zone");
            return 1;
        };
        let Ok(tab) = zone.tab_builder().create().await else {
            eprintln!("could not create a tab");
            return 1;
        };
        if tab.navigate(format!("http://{host}:{port}/")).await.is_err() {
            eprintln!("navigate failed");
            return 1;
        }

        // Well under the defaults: a held request that fails inside this was
        // ended by the 1 s request timeout, not by sonar's 60 s one.
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    }) => return Ok(()),
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    }) => return Err(error),
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(e) => {
                        return Err(LoadError::Other {
                            message: format!("event channel closed: {e}"),
                        })
                    }
                }
            }
        })
        .await;

        let code = match (hold, outcome) {
            (_, Err(_)) => {
                eprintln!(
                    "the navigation neither finished nor failed within {:?}",
                    started.elapsed()
                );
                1
            }
            (false, Ok(Err(error))) => {
                eprintln!("navigation failed: {error}");
                1
            }
            (true, Ok(Ok(()))) => {
                eprintln!("a request the server never answered finished");
                1
            }
            (true, Ok(Err(error))) if is_timeout(&error) => {
                println!("the held request timed out after {:?}: {error}", started.elapsed());
                0
            }
            (true, Ok(Err(error))) => {
                eprintln!("the held request failed, but not on its timeout: {error:?}");
                1
            }
            (false, Ok(Ok(()))) => 0,
        };

        let seen = seen.lock().clone();
        let code = if seen.is_empty() {
            eprintln!("no request reached the server");
            1
        } else if let Some(ua) = seen.iter().find(|ua| **ua != expected_ua) {
            eprintln!("a request left with User-Agent {ua:?}, expected {expected_ua:?}");
            1
        } else {
            println!("{} request(s) with User-Agent {expected_ua:?}", seen.len());
            code
        };

        engine.close_zone(zone).await;
        let _ = engine.shutdown().await;
        code
    })
}

/// A gopher navigation served from the network process: the menu streams to its page, a binary
/// streams across to a download saved whole (over the socket's 4 MiB cap on Linux, under it
/// elsewhere, where bodies do not stream), the menu's link to a
/// server that does not answer is served by the mirror the menu named, and turning
/// `net.gopher.enabled` off refuses the next one before it reaches the server.
#[cfg(feature = "gopher")]
fn engine_gopher() -> i32 {
    use gosub_config::settings::Setting;
    use gosub_engine::events::{DownloadId, EngineEvent, NavigationEvent, TabCommand};

    use gosub_engine::zone::ZoneServices;
    use gosub_engine::GosubEngine;
    use gosub_render_pipeline::render::backends::null::NullBackend;
    use gosub_render_pipeline::render::DefaultCompositor;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // A gopher server answering `/big` with a binary of `BIG` bytes and anything else with the
    // same menu, counting requests.
    const BIG: usize = if cfg!(target_os = "linux") { 5 } else { 3 } * 1024 * 1024;
    let Ok(listener) = TcpListener::bind("127.0.0.1:0") else {
        eprintln!("could not start the test server");
        return 1;
    };
    let Ok(port) = listener.local_addr().map(|a| a.port()) else {
        return 1;
    };
    // A port nothing listens on: the menu's `Sub` item is there, its mirror on this server.
    let dead = match TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()) {
        Ok(addr) => addr.port(),
        Err(_) => return 1,
    };
    let requests = Arc::new(AtomicUsize::new(0));
    let served = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            served.fetch_add(1, Ordering::SeqCst);
            if buf.starts_with(b"/big") {
                std::thread::spawn(move || {
                    let _ = stream.write_all(&vec![7u8; BIG]);
                });
                continue;
            }
            // Longer than the first bytes read, so the page streams, and ended by its
            // terminator: the connection stays open.
            std::thread::spawn(move || {
                let mut menu = b"iFrom the network process\t\t\t\r\n".repeat(100);
                menu.extend(format!("1Sub\t/sub\t127.0.0.1\t{dead}\r\n+Sub\t/sub\t127.0.0.1\t{port}\r\n.\r\n").bytes());
                let _ = stream.write_all(&menu);
                std::thread::sleep(std::time::Duration::from_secs(60));
            });
        }
    });

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("could not build a runtime: {e}");
            return 1;
        }
    };
    runtime.block_on(async move {
        let mut engine: GosubEngine = GosubEngine::new(
            None,
            Arc::new(NullBackend::new()),
            Arc::new(DefaultCompositor::default()),
        );
        // The broker parses the page, so its title is there once the navigation finishes: a
        // forked renderer (on by default with `cairo-tiles`) reports it only on its first render.
        for (key, on) in [("security.network_process", true), ("security.renderer_process", false)] {
            if let Err(e) = engine.settings().set(key, Setting::Bool(on)) {
                eprintln!("could not set {key}: {e}");
                return 1;
            }
        }
        let mut events = engine.subscribe_events();
        let Ok(run) = engine.start() else {
            eprintln!("engine failed to start");
            return 1;
        };
        tokio::spawn(run);
        if engine.net_process_pid().await.is_none() {
            eprintln!("the network process is not running: the request would be served in process");
            return 1;
        }

        let services = ZoneServices::default();
        let Ok(mut zone) = engine.zone_builder().services(services).create() else {
            eprintln!("could not create a zone");
            return 1;
        };
        let Ok(tab) = zone.tab_builder().create().await else {
            eprintln!("could not create a tab");
            return 1;
        };

        // How the next navigation ends: `Ok` when it finished, the error when it failed.
        async fn outcome(
            events: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
        ) -> Result<Result<(), String>, &'static str> {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, events.recv()).await {
                    Ok(Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    })) => return Ok(Ok(())),
                    Ok(Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    })) => return Ok(Err(error.to_string())),
                    Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    Ok(Err(_)) => return Err("event channel closed"),
                    Err(_) => return Err("timed out waiting for the navigation"),
                }
            }
        }

        let url = format!("gopher://127.0.0.1:{port}/1/");
        if tab.navigate(url.clone()).await.is_err() {
            eprintln!("navigate failed");
            return 1;
        }
        match outcome(&mut events).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!("the gopher navigation failed: {error}");
                return 1;
            }
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
        let title = tab.title();
        if title != format!("127.0.0.1:{port}/1/") {
            eprintln!("the gopher menu did not load as its page: title {title:?}");
            return 1;
        }
        if requests.load(Ordering::SeqCst) != 1 {
            eprintln!("the server saw {} requests, not 1", requests.load(Ordering::SeqCst));
            return 1;
        }

        // A binary: offered as a download, its body spooled across the ring on Linux.
        if tab.navigate(format!("gopher://127.0.0.1:{port}/9/big")).await.is_err() {
            eprintln!("navigate failed");
            return 1;
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let offered = loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, events.recv()).await {
                Ok(Ok(EngineEvent::DownloadRequested { url, offer, .. })) => break Ok((url, offer)),
                Ok(Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Failed { error, .. },
                    ..
                })) => break Err(format!("the gopher binary failed: {error}")),
                Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(_)) => break Err("event channel closed".into()),
                Err(_) => break Err("timed out waiting for the download offer".into()),
            }
        };
        let (url, offer) = match offered {
            Ok(offered) => offered,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        let Ok(dir) = tempfile::tempdir() else {
            eprintln!("could not make a scratch dir");
            return 1;
        };
        let target = dir.path().join("big");
        let start = TabCommand::StartDownload {
            id: DownloadId(1),
            url: url.to_string(),
            target_path: target.clone(),
            offer: Some(offer),
        };
        if tab.send(start).await.is_err() {
            eprintln!("could not start the download");
            return 1;
        }
        let saved = loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, events.recv()).await {
                Ok(Ok(EngineEvent::DownloadFinished {
                    id: DownloadId(1),
                    received_bytes,
                    ..
                })) => break Ok(received_bytes),
                Ok(Ok(EngineEvent::DownloadFailed {
                    id: DownloadId(1),
                    error,
                    ..
                })) => break Err(format!("the download failed: {error}")),
                Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(_)) => break Err("event channel closed".into()),
                Err(_) => break Err("timed out waiting for the download".into()),
            }
        };
        match saved {
            Ok(received) if received == BIG as u64 => {}
            Ok(received) => {
                eprintln!("the download ended at {received} bytes, not {BIG}");
                return 1;
            }
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
        match std::fs::metadata(&target) {
            Ok(file) if file.len() == BIG as u64 => {}
            other => {
                eprintln!("the saved file is not {BIG} bytes: {other:?}");
                return 1;
            }
        }
        if requests.load(Ordering::SeqCst) != 2 {
            eprintln!("the server saw {} requests, not 2", requests.load(Ordering::SeqCst));
            return 1;
        }

        // The menu's link to a server that does not answer: served by the mirror the menu
        // named, which the network process remembered and declared to the broker, and committed
        // under the mirror's URL, which the broker accepts as one the menu declared.
        for key in ["Tab", "Enter"] {
            let press = TabCommand::KeyDown {
                key: key.into(),
                code: key.into(),
                modifiers: gosub_engine::events::Modifiers::empty(),
            };
            if tab.send(press).await.is_err() {
                eprintln!("could not press {key}");
                return 1;
            }
        }
        match outcome(&mut events).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!("the link to the mirrored item failed: {error}");
                return 1;
            }
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
        let title = tab.title();
        if title != format!("127.0.0.1:{port}/1/sub") {
            eprintln!("the mirrored item did not commit under its mirror's URL: title {title:?}");
            return 1;
        }
        if requests.load(Ordering::SeqCst) != 3 {
            eprintln!("the server saw {} requests, not 3", requests.load(Ordering::SeqCst));
            return 1;
        }

        // Off: refused by the broker, before anything reaches the server.
        if let Err(e) = engine.settings().set("net.gopher.enabled", Setting::Bool(false)) {
            eprintln!("could not turn gopher off: {e}");
            return 1;
        }
        if tab.navigate(format!("gopher://127.0.0.1:{port}/1/off")).await.is_err() {
            eprintln!("navigate failed");
            return 1;
        }
        match outcome(&mut events).await {
            Ok(Err(_)) => {}
            Ok(Ok(())) => {
                eprintln!("a gopher navigation finished with net.gopher.enabled off");
                return 1;
            }
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
        if requests.load(Ordering::SeqCst) != 3 {
            eprintln!("a refused gopher request reached the server");
            return 1;
        }

        engine.close_zone(zone).await;
        let _ = engine.shutdown().await;
        println!(
            "gopher served from the network process, a large binary streamed, a mirror used, and refused when off"
        );
        0
    })
}

#[cfg(not(feature = "gopher"))]
fn engine_gopher() -> i32 {
    eprintln!("this harness was built without the gopher feature");
    2
}

/// A gopher navigation to a name only `dns.local.table` knows, with the network process on.
/// It loads only if the network process resolves the name from the table.
#[cfg(feature = "gopher")]
fn engine_gopher_override() -> i32 {
    use gosub_config::settings::Setting;
    use std::sync::atomic::Ordering;

    let Ok(listener) = TcpListener::bind("127.0.0.1:0") else {
        eprintln!("could not start the test server");
        return 1;
    };
    let Ok(port) = listener.local_addr().map(|a| a.port()) else {
        return 1;
    };
    let requests = serve_gopher(listener);

    let runtime = match engine_runtime() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    exit_code(runtime.block_on(async move {
        let (mut engine, mut events) = start_engine([
            ("security.network_process", Setting::Bool(true)),
            ("dns.local.table", Setting::Map(vec!["gopher.test=127.0.0.1".into()])),
        ])
        .await?;
        net_process_is(&engine, true).await?;
        let mut zone = engine
            .zone_builder()
            .create()
            .map_err(|_| "could not create a zone".to_string())?;
        let tab = zone
            .tab_builder()
            .create()
            .await
            .map_err(|_| "could not create a tab".to_string())?;
        let url = format!("gopher://gopher.test:{port}/1/");
        let result = async {
            tab.navigate(url.clone())
                .await
                .map_err(|e| format!("navigate {url}: {e:?}"))?;
            finished(&mut events, &url).await?;
            if requests.load(Ordering::SeqCst) == 0 {
                return Err("the navigation finished but no request reached the server".to_string());
            }
            Ok(format!("{url} resolved from dns.local.table in the network process"))
        }
        .await;
        engine.close_zone(zone).await;
        let _ = engine.shutdown().await;
        result
    }))
}

#[cfg(not(feature = "gopher"))]
fn engine_gopher_override() -> i32 {
    eprintln!("this harness was built without the gopher feature");
    2
}

/// A gemini navigation served from the network process: the page loads over TLS from inside
/// the network process's sandbox, the certificate it showed crosses back and is pinned in the
/// zone, and a later visit to the same port showing another certificate is refused before the
/// request is sent, with the new certificate's fingerprint crossing back too. Trusting that
/// one lets the next visit through, and the redirect it follows commits under its target. A
/// redirect to another server is followed with that server's pin, which the network process
/// asks the broker for: a first visit there is pinned, and a later one held to the pin. A
/// third server asks for a client certificate: the request crosses back as a typed error,
/// and once the zone holds an identity for the place, its key goes into the network process
/// and the next visit there presents it.
#[cfg(feature = "gemini")]
fn engine_gemini() -> i32 {
    use gosub_config::settings::Setting;
    use gosub_engine::events::{EngineEvent, NavigationEvent};
    use gosub_engine::net::protocols::identities::{
        ClientIdentities, ClientIdentity, IdentityScope, InMemoryClientIdentities,
    };
    use gosub_engine::net::protocols::known_hosts::{CertPin, InMemoryKnownHosts, KnownHosts};

    use gosub_engine::zone::ZoneServices;
    use gosub_engine::GosubEngine;
    use gosub_render_pipeline::render::backends::null::NullBackend;
    use gosub_render_pipeline::render::DefaultCompositor;
    use rustls::client::danger::HandshakeSignatureValid;
    use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
    use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
    use rustls::server::{ClientHello, ResolvesServerCert};
    use rustls::sign::CertifiedKey;
    use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const A_CERT: &[u8] = include_bytes!("../net/gemini/testdata/a.crt.der");
    const A_KEY: &[u8] = include_bytes!("../net/gemini/testdata/a.key.der");
    const B_CERT: &[u8] = include_bytes!("../net/gemini/testdata/b.crt.der");
    const B_KEY: &[u8] = include_bytes!("../net/gemini/testdata/b.key.der");

    #[derive(Debug)]
    struct Fixed(Arc<CertifiedKey>);
    impl ResolvesServerCert for Fixed {
        fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            Some(self.0.clone())
        }
    }
    /// Asks for a client certificate, takes any, and checks only that the client holds its key.
    #[derive(Debug)]
    struct AnyClient(WebPkiSupportedAlgorithms);
    impl ClientCertVerifier for AnyClient {
        fn client_auth_mandatory(&self) -> bool {
            false
        }
        fn root_hint_subjects(&self) -> &[DistinguishedName] {
            &[]
        }
        fn verify_client_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _now: UnixTime,
        ) -> Result<ClientCertVerified, rustls::Error> {
            Ok(ClientCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls12_signature(message, cert, dss, &self.0)
        }
        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls13_signature(message, cert, dss, &self.0)
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.supported_schemes()
        }
    }
    fn acceptor(cert: &'static [u8], key: &'static [u8], asking: bool) -> Option<tokio_rustls::TlsAcceptor> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let algorithms = provider.signature_verification_algorithms;
        let key = provider
            .key_provider
            .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)))
            .ok()?;
        let certified = CertifiedKey::new(vec![CertificateDer::from(cert)], key);
        let builder = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .ok()?;
        let builder = if asking {
            builder.with_client_cert_verifier(Arc::new(AnyClient(algorithms)))
        } else {
            builder.with_no_client_auth()
        };
        let config = builder.with_cert_resolver(Arc::new(Fixed(Arc::new(certified))));
        Some(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("could not build a runtime: {e}");
            return 1;
        }
    };
    runtime.block_on(async move {
        // A gemini server showing certificate A to the first connection and B to the rest, on
        // the same port, handing back each request line (`None` for a failed handshake).
        let (Some(a), Some(b), Some(asking)) = (
            acceptor(A_CERT, A_KEY, false),
            acceptor(B_CERT, B_KEY, false),
            acceptor(A_CERT, A_KEY, true),
        ) else {
            eprintln!("could not set up the test server's TLS");
            return 1;
        };
        let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
            eprintln!("could not start the test server");
            return 1;
        };
        let Ok(port) = listener.local_addr().map(|a| a.port()) else {
            return 1;
        };
        // A second server, which the first redirects to.
        let Ok(elsewhere) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
            eprintln!("could not start the second test server");
            return 1;
        };
        let Ok(there_port) = elsewhere.local_addr().map(|a| a.port()) else {
            return 1;
        };
        // A third, which knows its visitors by their certificates.
        let Ok(members) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
            eprintln!("could not start the third test server");
            return 1;
        };
        let Ok(members_port) = members.local_addr().map(|a| a.port()) else {
            return 1;
        };
        // Each request line, with the client certificate its connection presented, if any.
        type Turn = Option<(Vec<u8>, Option<Vec<u8>>)>;
        fn serve(
            listener: tokio::net::TcpListener,
            turns: Vec<(tokio_rustls::TlsAcceptor, &'static [u8])>,
        ) -> tokio::task::JoinHandle<Vec<Turn>> {
            tokio::spawn(async move {
                let mut lines = Vec::new();
                for (acceptor, response) in turns {
                    let Ok((tcp, _)) = listener.accept().await else { break };
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        lines.push(None);
                        continue;
                    };
                    let presented = tls
                        .get_ref()
                        .1
                        .peer_certificates()
                        .and_then(|chain| chain.first())
                        .map(|der| der.to_vec());
                    let mut line = Vec::new();
                    let mut byte = [0u8; 1];
                    while tls.read_exact(&mut byte).await.is_ok() {
                        line.push(byte[0]);
                        if line.ends_with(b"\r\n") {
                            break;
                        }
                    }
                    let _ = tls.write_all(response).await;
                    let _ = tls.shutdown().await;
                    lines.push(Some((line, presented)));
                }
                lines
            })
        }
        let page: &'static [u8] = b"20 text/gemini\r\n# From the network process\r\n";
        let away: &'static [u8] = format!("30 gemini://127.0.0.1:{there_port}/there\r\n")
            .into_bytes()
            .leak();
        let server = serve(
            listener,
            vec![
                (a.clone(), page),
                (b.clone(), page),
                (b.clone(), b"31 /moved\r\n"),
                (b.clone(), b"20 text/gemini\r\n# Moved here\r\n"),
                (b.clone(), away),
                (b, away),
            ],
        );
        let there: &'static [u8] = b"20 text/gemini\r\n# Over there\r\n";
        let second_server = serve(elsewhere, vec![(a.clone(), there), (a, there)]);
        let third_server = serve(
            members,
            vec![
                (asking.clone(), b"60 Members only\r\n"),
                (asking.clone(), b"20 text/gemini\r\n# Welcome back\r\n"),
                (asking, b"61 Not a member\r\n"),
            ],
        );

        let mut engine: GosubEngine = GosubEngine::new(
            None,
            Arc::new(NullBackend::new()),
            Arc::new(DefaultCompositor::default()),
        );
        // The broker parses the page, so its title is there once the navigation finishes.
        for (key, on) in [("security.network_process", true), ("security.renderer_process", false)] {
            if let Err(e) = engine.settings().set(key, Setting::Bool(on)) {
                eprintln!("could not set {key}: {e}");
                return 1;
            }
        }
        let mut events = engine.subscribe_events();
        let Ok(run) = engine.start() else {
            eprintln!("engine failed to start");
            return 1;
        };
        tokio::spawn(run);
        if engine.net_process_pid().await.is_none() {
            eprintln!("the network process is not running: the request would be served in process");
            return 1;
        }

        let services = ZoneServices::default();
        let known_hosts = Arc::new(InMemoryKnownHosts::new());
        let identities = Arc::new(InMemoryClientIdentities::new());
        let Ok(mut zone) = engine
            .zone_builder()
            .services(services)
            .known_hosts(known_hosts.clone())
            .client_identities(identities.clone())
            .create()
        else {
            eprintln!("could not create a zone");
            return 1;
        };
        let Ok(tab) = zone.tab_builder().create().await else {
            eprintln!("could not create a tab");
            return 1;
        };

        // How the next navigation ends: `Ok` when it finished, the error when it failed.
        async fn outcome(
            events: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
        ) -> Result<Result<(), gosub_engine::LoadError>, &'static str> {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, events.recv()).await {
                    Ok(Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    })) => return Ok(Ok(())),
                    Ok(Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    })) => return Ok(Err(error)),
                    Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    Ok(Err(_)) => return Err("event channel closed"),
                    Err(_) => return Err("timed out waiting for the navigation"),
                }
            }
        }

        let first = format!("gemini://127.0.0.1:{port}/");
        if tab.navigate(first.clone()).await.is_err() {
            eprintln!("navigate failed");
            return 1;
        }
        match outcome(&mut events).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!("the gemini navigation failed: {error:?}");
                return 1;
            }
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
        let title = tab.title();
        if title != "From the network process" {
            eprintln!("the gemini page did not load as its page: title {title:?}");
            return 1;
        }
        if known_hosts.pin("127.0.0.1", port) != Ok(Some(CertPin::of(A_CERT))) {
            eprintln!(
                "the first visit's certificate was not pinned: {:?}",
                known_hosts.pin("127.0.0.1", port)
            );
            return 1;
        }

        // Another certificate on the same port: refused in the handshake.
        let again = format!("gemini://127.0.0.1:{port}/again");
        if tab.navigate(again.clone()).await.is_err() {
            eprintln!("navigate failed");
            return 1;
        }
        let fingerprint = match outcome(&mut events).await {
            Ok(Err(gosub_engine::LoadError::Tls {
                message,
                fingerprint: Some(fingerprint),
                ..
            })) if message.contains("changed since the first visit") => fingerprint,
            Ok(Err(error)) => {
                eprintln!("the second visit failed, but not on a changed certificate: {error:?}");
                return 1;
            }
            Ok(Ok(())) => {
                eprintln!("a gemini page showing another certificate than the pinned one loaded");
                return 1;
            }
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        if fingerprint != CertPin::of(B_CERT).digest() {
            eprintln!("the refusal names another certificate than the one the server showed");
            return 1;
        }
        if known_hosts.pin("127.0.0.1", port) != Ok(Some(CertPin::of(A_CERT))) {
            eprintln!("the refused certificate replaced the pin");
            return 1;
        }

        // The user trusts the new certificate: the next visit goes through, and the redirect
        // it meets is followed on the same server.
        let Some((host, key_port)) = url::Url::parse(&again)
            .ok()
            .and_then(|url| gosub_engine::net::protocols::known_hosts::key_for(&url))
        else {
            eprintln!("a gemini page has no known-hosts key");
            return 1;
        };
        known_hosts.remember(&host, key_port, &CertPin::from_digest(&fingerprint));
        if tab.navigate(format!("gemini://127.0.0.1:{port}/old")).await.is_err() {
            eprintln!("navigate failed");
            return 1;
        }
        match outcome(&mut events).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!("the visit after trusting the certificate failed: {error:?}");
                return 1;
            }
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
        let moved = format!("gemini://127.0.0.1:{port}/moved");
        if tab.url().map(|u| u.to_string()).as_deref() != Some(moved.as_str()) || tab.title() != "Moved here" {
            eprintln!(
                "the redirect did not commit under its target: {:?} {:?}",
                tab.url(),
                tab.title()
            );
            return 1;
        }

        // A redirect to another server, visited for the first time: followed, and that
        // server's certificate pinned too.
        let there_url = format!("gemini://127.0.0.1:{there_port}/there");
        if tab.navigate(format!("gemini://127.0.0.1:{port}/away")).await.is_err() {
            eprintln!("navigate failed");
            return 1;
        }
        match outcome(&mut events).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!("the redirect to another server failed: {error:?}");
                return 1;
            }
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
        if tab.url().map(|u| u.to_string()).as_deref() != Some(there_url.as_str()) || tab.title() != "Over there" {
            eprintln!(
                "the redirect to another server did not commit under its target: {:?} {:?}",
                tab.url(),
                tab.title()
            );
            return 1;
        }
        if known_hosts.pin("127.0.0.1", there_port) != Ok(Some(CertPin::of(A_CERT))) {
            eprintln!(
                "the other server's first visit was not pinned: {:?}",
                known_hosts.pin("127.0.0.1", there_port)
            );
            return 1;
        }

        // That server's pin holds on the next redirect there: it shows A, the zone now
        // expects B, and since it is not the server the page was asked for, nothing is
        // offered for trusting.
        known_hosts.remember("127.0.0.1", there_port, &CertPin::of(B_CERT));
        if tab.navigate(format!("gemini://127.0.0.1:{port}/away")).await.is_err() {
            eprintln!("navigate failed");
            return 1;
        }
        // A TLS failure without a fingerprint crosses the link as a message, not a TLS error.
        match outcome(&mut events).await {
            Ok(Err(error))
                if !matches!(
                    error,
                    gosub_engine::LoadError::Tls {
                        fingerprint: Some(_),
                        ..
                    }
                ) && error.to_string().contains("than the one pinned for it") => {}
            other => {
                eprintln!("a server a redirect led to was not held to its pin: {other:?}");
                return 1;
            }
        }

        // A server asking for a certificate: the navigation fails with what it asked.
        let private = format!("gemini://127.0.0.1:{members_port}/private/");
        if tab.navigate(private.clone()).await.is_err() {
            eprintln!("navigate failed");
            return 1;
        }
        let asked_at = match outcome(&mut events).await {
            Ok(Err(gosub_engine::LoadError::ClientCertificate {
                url,
                status: 60,
                message,
                presented: false,
            })) if message == "Members only" => url,
            other => {
                eprintln!("a request for a certificate did not cross back as one: {other:?}");
                return 1;
            }
        };
        if asked_at != private {
            eprintln!("the certificate was asked for at {asked_at}, not {private}");
            return 1;
        }
        // The server that asked was reached: the identity goes to the certificate it showed.
        if known_hosts.pin("127.0.0.1", members_port) != Ok(Some(CertPin::of(A_CERT))) {
            eprintln!(
                "the server asking for a certificate was not pinned: {:?}",
                known_hosts.pin("127.0.0.1", members_port)
            );
            return 1;
        }

        // The user makes an identity for the place: the next visit inside it presents it.
        let Some(scope) = url::Url::parse(&asked_at)
            .ok()
            .and_then(|url| IdentityScope::for_url(&url))
        else {
            eprintln!("a gemini page has no identity scope");
            return 1;
        };
        let identity = match ClientIdentity::generate(scope, "Visitor") {
            Ok(identity) => identity,
            Err(e) => {
                eprintln!("could not make an identity: {e}");
                return 1;
            }
        };
        let certificate = identity.certificate.clone();
        identities.add(identity);
        if tab.navigate(format!("{private}page")).await.is_err() {
            eprintln!("navigate failed");
            return 1;
        }
        match outcome(&mut events).await {
            Ok(Ok(())) if tab.title() == "Welcome back" => {}
            other => {
                eprintln!("the visit with an identity did not load: {other:?} {:?}", tab.title());
                return 1;
            }
        }
        // A server refusing the identity: the error says one was presented.
        if tab.navigate(format!("{private}other")).await.is_err() {
            eprintln!("navigate failed");
            return 1;
        }
        match outcome(&mut events).await {
            Ok(Err(gosub_engine::LoadError::ClientCertificate {
                status: 61,
                presented: true,
                ..
            })) => {}
            other => {
                eprintln!("a refused identity did not cross back as one: {other:?}");
                return 1;
            }
        }

        let line = |port: u16, path: &str| Some(format!("gemini://127.0.0.1:{port}{path}\r\n").into_bytes());
        let lines_of = |turns: Vec<Turn>| -> Vec<Option<Vec<u8>>> {
            turns.into_iter().map(|turn| turn.map(|(line, _)| line)).collect()
        };
        match server.await.map(lines_of) {
            Ok(lines)
                if lines
                    == [
                        line(port, "/"),
                        None,
                        line(port, "/old"),
                        line(port, "/moved"),
                        line(port, "/away"),
                        line(port, "/away"),
                    ] => {}
            Ok(lines) => {
                eprintln!("the server saw {lines:?}: the refused visit must send no request");
                return 1;
            }
            Err(e) => {
                eprintln!("the test server failed: {e}");
                return 1;
            }
        }
        match second_server.await.map(lines_of) {
            Ok(lines) if lines == [line(there_port, "/there"), None] => {}
            Ok(lines) => {
                eprintln!("the second server saw {lines:?}: the visit held to a pin it fails must send nothing");
                return 1;
            }
            Err(e) => {
                eprintln!("the second test server failed: {e}");
                return 1;
            }
        }
        let presented =
            |path: &str, certificate: Option<&Vec<u8>>| Some((line(members_port, path)?, certificate.cloned()));
        match third_server.await {
            Ok(turns)
                if turns
                    == [
                        presented("/private/", None),
                        presented("/private/page", Some(&certificate)),
                        presented("/private/other", Some(&certificate)),
                    ] => {}
            Ok(turns) => {
                eprintln!("the third server saw {turns:?}: the identity must go out once the zone holds it");
                return 1;
            }
            Err(e) => {
                eprintln!("the third test server failed: {e}");
                return 1;
            }
        }

        engine.close_zone(zone).await;
        let _ = engine.shutdown().await;
        println!(
            "gemini served from the network process, pinned, a changed certificate refused and \
trusted, redirects followed on the same server and to another, held to its own pin, and \
a client certificate asked for and presented"
        );
        0
    })
}

/// A tab's security state with the network process fetching: a page over http is cleartext
/// and loaded, and a failed handshake, on the first hop or on the one a redirect leads to,
/// names the hop that failed. The failure crosses the link as a string, so it is a plain
/// `Failed` here, not `TlsFailed`; GOS-219 types it. The shell's page for a failure, loaded
/// at the failed address, keeps the failure's state. A loopback page's http stylesheet and
/// image on another host are listed as blocked and upgraded mixed content.
fn engine_security() -> i32 {
    use gosub_config::settings::Setting;
    use gosub_engine::events::{
        EngineEvent, MixedContentOutcome, NavigationEvent, ResourceEvent, ResourceUpdate, SecurityInfo,
        SecurityOutcome, TabCommand,
    };
    use gosub_engine::net::protocols::Transport;
    use gosub_engine::net::types::ResourceKind;

    use gosub_engine::zone::ZoneServices;
    use gosub_engine::GosubEngine;
    use gosub_render_pipeline::render::backends::null::NullBackend;
    use gosub_render_pipeline::render::DefaultCompositor;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("could not build a runtime: {e}");
            return 1;
        }
    };
    runtime.block_on(async move {
        // Serves `head` to every connection, whatever it is sent: an https client fails its
        // handshake.
        async fn serve(head: String) -> Option<u16> {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.ok()?;
            let port = listener.local_addr().ok()?.port();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream.write_all(head.as_bytes()).await;
                }
            });
            Some(port)
        }
        let page = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (Some(http), Some(not_tls)) = (serve(page.into()).await, serve(page.into()).await) else {
            eprintln!("could not start the test servers");
            return 1;
        };
        let Some(redirect) = serve(format!(
            "HTTP/1.1 302 Found\r\nLocation: https://127.0.0.1:{not_tls}/landing\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        ))
        .await
        else {
            eprintln!("could not start the redirecting server");
            return 1;
        };
        let body = r#"<!DOCTYPE html><link rel="stylesheet" href="http://mixed.test/a.css"><img src="http://mixed.test/b.png">"#;
        let Some(mixed) = serve(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ))
        .await
        else {
            eprintln!("could not start the mixed-content server");
            return 1;
        };

        let mut engine: GosubEngine = GosubEngine::new(
            None,
            Arc::new(NullBackend::new()),
            Arc::new(DefaultCompositor::default()),
        );
        for (key, on) in [("security.network_process", true), ("security.renderer_process", false)] {
            if let Err(e) = engine.settings().set(key, Setting::Bool(on)) {
                eprintln!("could not set {key}: {e}");
                return 1;
            }
        }
        let mut events = engine.subscribe_events();
        let mut resources = engine.subscribe_resource_events();
        let Ok(run) = engine.start() else {
            eprintln!("engine failed to start");
            return 1;
        };
        tokio::spawn(run);
        if engine.net_process_pid().await.is_none() {
            eprintln!("the network process is not running: the request would be served in process");
            return 1;
        }
        let services = ZoneServices::default();
        let Ok(mut zone) = engine.zone_builder().services(services).create() else {
            eprintln!("could not create a zone");
            return 1;
        };
        let Ok(tab) = zone.tab_builder().create().await else {
            eprintln!("could not create a tab");
            return 1;
        };

        // The state the tab shows once a navigation to `url` ends, which `SecurityChanged`
        // announced before the end.
        async fn security_after(
            tab: &gosub_engine::tab::TabHandle,
            events: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
            url: String,
        ) -> Result<Arc<SecurityInfo>, String> {
            tab.navigate(url.clone())
                .await
                .map_err(|e| format!("navigate {url}: {e}"))?;
            let mut changed = false;
            loop {
                match tokio::time::timeout(Duration::from_secs(10), events.recv()).await {
                    Ok(Ok(EngineEvent::SecurityChanged { tab_id })) if tab_id == tab.tab_id => changed = true,
                    Ok(Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. } | NavigationEvent::Failed { .. },
                        ..
                    })) => break,
                    Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    Ok(Err(_)) => return Err("event channel closed".into()),
                    Err(_) => return Err(format!("timed out waiting for {url}")),
                }
            }
            if !changed {
                return Err(format!("no SecurityChanged before {url} ended"));
            }
            tab.security().ok_or_else(|| format!("no security state after {url}"))
        }

        // The state the tab shows once an error page loaded at `url` finished, and whether a
        // `SecurityChanged` came before that.
        async fn security_after_error_page(
            tab: &gosub_engine::tab::TabHandle,
            events: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
            url: String,
        ) -> Result<(bool, Option<Arc<SecurityInfo>>), String> {
            tab.send(TabCommand::LoadHtml {
                html: "<html><head><title>Problem loading page</title></head><body>offline</body></html>".into(),
                base_url: url.clone(),
                failed_nav_id: None,
            })
            .await
            .map_err(|e| format!("load html at {url}: {e}"))?;
            let mut changed = false;
            loop {
                match tokio::time::timeout(Duration::from_secs(10), events.recv()).await {
                    Ok(Ok(EngineEvent::SecurityChanged { tab_id })) if tab_id == tab.tab_id => changed = true,
                    Ok(Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    })) => break,
                    Ok(Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    })) => return Err(format!("the error page at {url} failed: {error}")),
                    Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    Ok(Err(_)) => return Err("event channel closed".into()),
                    Err(_) => return Err(format!("timed out waiting for the error page at {url}")),
                }
            }
            Ok((changed, tab.security()))
        }

        let checks = async {
            let info = security_after(&tab, &mut events, format!("http://127.0.0.1:{http}/")).await?;
            if info.transport != Some(Transport::Cleartext) || info.outcome != SecurityOutcome::Loaded {
                return Err(format!("the http page: {info:?}"));
            }
            let handshake = format!("https://127.0.0.1:{not_tls}/");
            let info = security_after(&tab, &mut events, handshake.clone()).await?;
            if info.transport != Some(Transport::Encrypted) || info.outcome != SecurityOutcome::Failed {
                return Err(format!("the failed handshake: {info:?}"));
            }
            let (changed, shown) = security_after_error_page(&tab, &mut events, handshake).await?;
            if changed || shown.as_ref() != Some(&info) {
                return Err(format!(
                    "the failed handshake's error page (changed: {changed}): {shown:?}"
                ));
            }
            let info = security_after(&tab, &mut events, format!("http://127.0.0.1:{redirect}/")).await?;
            if info.url.as_str() != format!("https://127.0.0.1:{not_tls}/landing")
                || info.outcome != SecurityOutcome::Failed
            {
                return Err(format!("the failed redirect hop: {info:?}"));
            }
            security_after(&tab, &mut events, format!("http://127.0.0.1:{mixed}/")).await?;
            // Both loads end first: an upgraded image whose host has no https is retried, and
            // each attempt reports its upgrade again.
            let mut ended = [false; 2];
            while ended != [true, true] {
                match tokio::time::timeout(Duration::from_secs(20), resources.recv()).await {
                    Ok(Ok(ResourceUpdate {
                        event: ResourceEvent::Failed { url, .. },
                        ..
                    })) => {
                        ended[0] |= url.contains("mixed.test/a.css");
                        ended[1] |= url.contains("mixed.test/b.png");
                    }
                    Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    Ok(Err(_)) => return Err("resource channel closed".into()),
                    Err(_) => return Err(format!("the mixed-content loads never ended: {ended:?}")),
                }
            }
            let findings = tab.security().map(|info| info.mixed_content.clone()).unwrap_or_default();
            let outcome = |at: &str| {
                findings
                    .iter()
                    .find(|f| f.url.as_str() == at)
                    .map(|f| (f.kind, f.outcome.clone()))
            };
            let stylesheet_blocked =
                outcome("http://mixed.test/a.css") == Some((ResourceKind::Stylesheet, MixedContentOutcome::Blocked));
            let image_upgraded = matches!(
                outcome("http://mixed.test/b.png"),
                Some((ResourceKind::Image { .. }, MixedContentOutcome::Upgraded { to }))
                    if to.as_str() == "https://mixed.test/b.png"
            );
            if findings.len() != 2 || !stylesheet_blocked || !image_upgraded {
                return Err(format!("the mixed-content page: {findings:?}"));
            }
            Ok(())
        };
        let result = checks.await;
        engine.close_zone(zone).await;
        let _ = engine.shutdown().await;
        match result {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{e}");
                1
            }
        }
    })
}

#[cfg(not(feature = "gemini"))]
fn engine_gemini() -> i32 {
    eprintln!("this harness was built without the gemini feature");
    2
}
