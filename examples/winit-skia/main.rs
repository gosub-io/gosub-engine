//! Minimal browser window: Skia (CPU) rasterizer + winit toolkit + softbuffer presentation.
//!
//! Usage: cargo run -p example-winit-skia -- https://example.com
//!
//! No GTK dependency - Skia has its own font system.
//! The page URL is given as the first argument; there is no in-window chrome.

use gosub_engine::events::{EngineEvent, MouseButton, NavigationEvent, TabCommand};
use gosub_engine::storage::{InMemorySessionStore, PartitionPolicy, SqliteLocalStore, StorageService};
use gosub_engine::tab::{TabHandle, TabId};
use gosub_engine::zone::{DnsCache, Zone, ZoneConfig, ZoneId, ZoneServices};
use gosub_engine::DefaultRenderConfig;
use gosub_engine::GosubEngine;
use gosub_render_pipeline::render::backend::ExternalHandle;
use gosub_render_pipeline::render::{composite_tiles, DefaultCompositor, TileTarget};
use gosub_renderer_skia::{SkiaBackend, SkiaFontSystem};
use once_cell::sync::Lazy;
use softbuffer::Surface;
use std::num::NonZeroU32;
use std::sync::Arc;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::watch;
use uuid::uuid;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton as WinitMouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowAttributes, WindowId};

const DEFAULT_ZONE: uuid::Uuid = uuid!("f1234567-abcd-4000-8000-00000000000a");
const SCROLL_MULTIPLIER: f32 = 134.0;

type AppConfig = DefaultRenderConfig<SkiaBackend, SkiaFontSystem>;

static TOKIO_RT: Lazy<Runtime> = Lazy::new(|| {
    Builder::new_multi_thread()
        .enable_io()
        .enable_time()
        .thread_name("gosub-winit-skia-rt")
        .build()
        .expect("tokio runtime")
});

struct BrowserApp {
    #[allow(dead_code)]
    engine: GosubEngine<AppConfig>,
    #[allow(dead_code)]
    zone: Zone<AppConfig>,
    tab: TabHandle,
    tab_id: TabId,
    compositor: Arc<DefaultCompositor>,
    #[allow(dead_code)]
    proxy: EventLoopProxy<()>,
    mouse_tx: watch::Sender<Option<(f32, f32)>>,

    window: Option<Arc<Window>>,
    surface: Option<Surface<Arc<Window>, Arc<Window>>>,
    surface_size: (u32, u32),

    cursor: PhysicalPosition<f64>,
    scroll: (f32, f32),
    page_height: f32,
    viewport: (u32, u32),
}

impl BrowserApp {
    fn redraw(&mut self) {
        let Some(surface) = &mut self.surface else { return };
        let (win_w, win_h) = self.surface_size;
        if win_w == 0 || win_h == 0 {
            return;
        }

        let Ok(nw) = NonZeroU32::try_from(win_w) else { return };
        let Ok(nh) = NonZeroU32::try_from(win_h) else { return };
        if surface.resize(nw, nh).is_err() {
            return;
        }

        let Ok(mut buf) = surface.buffer_mut() else { return };
        // Opaque white: a valid premultiplied background for source-over blending.
        buf.fill(0xFFFF_FFFF);

        if let Some(handle) = self.compositor.frame_for(self.tab_id) {
            blit_to_buffer(&mut buf, win_w, 0, win_h, handle, &mut self.page_height, self.scroll);
        }
        buf.present().unwrap_or_default();
    }

    fn to_css_x(&self, x: f64) -> f32 {
        x as f32
    }

    fn to_css_y(&self, y: f64) -> f32 {
        y as f32
    }
}

impl ApplicationHandler<()> for BrowserApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let attrs = WindowAttributes::default()
            .with_title("Gosub Browser — winit + Skia")
            .with_inner_size(LogicalSize::new(1024u32, 768u32));

        let window = Arc::new(event_loop.create_window(attrs).expect("create window"));
        let ctx = softbuffer::Context::new(window.clone()).expect("softbuffer context");
        let surface = Surface::new(&ctx, window.clone()).expect("softbuffer surface");

        let size = window.inner_size();
        self.surface_size = (size.width, size.height);
        let content_h = size.height;
        self.viewport = (size.width, content_h);

        let tab = self.tab.clone();
        TOKIO_RT.spawn(async move {
            let _ = tab
                .send(TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: size.width,
                    height: content_h,
                })
                .await;
            let _ = tab.send(TabCommand::ResumeDrawing { fps: 30 }).await;
        });

        self.window = Some(window);
        self.surface = Some(surface);
    }

    fn user_event(&mut self, _: &ActiveEventLoop, _: ()) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => self.redraw(),

            WindowEvent::Resized(PhysicalSize { width, height }) => {
                if width == 0 || height == 0 {
                    return;
                }
                self.surface_size = (width, height);
                let content_h = height;
                self.viewport = (width, content_h);
                self.scroll = (0.0, 0.0);
                let tab = self.tab.clone();
                TOKIO_RT.spawn(async move {
                    let _ = tab
                        .send(TabCommand::SetViewport {
                            x: 0,
                            y: 0,
                            width,
                            height: content_h,
                        })
                        .await;
                });
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }

            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = position;
                let (x, y) = (self.to_css_x(position.x), self.to_css_y(position.y));
                let _ = self.mouse_tx.send(Some((x, y)));
            }

            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: WinitMouseButton::Left,
                ..
            } => {
                let (x, y) = (self.to_css_x(self.cursor.x), self.to_css_y(self.cursor.y));
                let tab = self.tab.clone();
                TOKIO_RT.spawn(async move {
                    let _ = tab
                        .send(TabCommand::MouseDown {
                            x,
                            y,
                            button: MouseButton::Left,
                        })
                        .await;
                });
            }

            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: WinitMouseButton::Left,
                ..
            } => {
                let (x, y) = (self.to_css_x(self.cursor.x), self.to_css_y(self.cursor.y));
                let tab = self.tab.clone();
                TOKIO_RT.spawn(async move {
                    let _ = tab
                        .send(TabCommand::MouseUp {
                            x,
                            y,
                            button: MouseButton::Left,
                        })
                        .await;
                });
            }

            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy, precise) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x * SCROLL_MULTIPLIER, y * SCROLL_MULTIPLIER, false),
                    MouseScrollDelta::PixelDelta(p) => (p.x as f32, p.y as f32, true),
                };
                let max_y = (self.page_height - self.viewport.1 as f32).max(0.0);
                self.scroll.0 = (self.scroll.0 + dx).max(0.0);
                self.scroll.1 = (self.scroll.1 + dy).clamp(0.0, max_y);
                let tab = self.tab.clone();
                TOKIO_RT.spawn(async move {
                    let _ = tab
                        .send(TabCommand::MouseScroll {
                            delta_x: dx,
                            delta_y: dy,
                            precise,
                        })
                        .await;
                });
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }

            _ => {}
        }
    }
}

fn blit_to_buffer(
    buf: &mut softbuffer::Buffer<Arc<Window>, Arc<Window>>,
    win_w: u32,
    addr_h: u32,
    content_h: u32,
    handle: ExternalHandle,
    page_height: &mut f32,
    _scroll: (f32, f32),
) {
    match handle {
        ExternalHandle::CpuPixelsOwned {
            width,
            height,
            stride,
            pixels,
            ..
        } => {
            let copy_rows = height.min(content_h) as usize;
            let cols = (width as usize).min(win_w as usize);
            for row in 0..copy_rows {
                let dst_base = (addr_h as usize + row) * win_w as usize;
                for col in 0..cols {
                    let off = row * stride as usize + col * 4;
                    let b = pixels[off] as u32;
                    let g = pixels[off + 1] as u32;
                    let r = pixels[off + 2] as u32;
                    buf[dst_base + col] = (r << 16) | (g << 8) | b;
                }
            }
        }
        ExternalHandle::TileCache {
            tiles,
            page_height: ph,
            scale,
            scroll_x,
            scroll_y,
            ..
        } => {
            *page_height = ph;
            // Composite the visible tiles onto the white-filled content region, below the address
            // bar (origin_y = addr_h). softbuffer ignores the high (alpha) byte of each ARGB pixel.
            composite_tiles(
                &tiles,
                scale,
                (scroll_x, scroll_y),
                &mut TileTarget {
                    buf: &mut buf[..],
                    stride: win_w as usize,
                    origin_x: 0,
                    origin_y: addr_h as usize,
                    width: win_w as usize,
                    height: content_h as usize,
                },
            );
        }
        _ => {}
    }
}

fn main() {
    // First, before any window or thread: a child role must never run this startup.
    gosub_engine::child_process::dispatch_with::<AppConfig>();
    eprintln!(
        "{} v{} — winit browser window, Skia (CPU) rendering via softbuffer",
        env!("CARGO_BIN_NAME"),
        env!("CARGO_PKG_VERSION")
    );

    simple_logger::SimpleLogger::new()
        .with_level(log::LevelFilter::Warn)
        .env()
        .init()
        .unwrap_or_default();

    let initial_url = {
        let raw = std::env::args()
            .nth(1)
            .unwrap_or_else(|| "https://example.com".to_string());
        if raw.contains("://") {
            raw
        } else {
            format!("https://{raw}")
        }
    };

    let _rt_guard = TOKIO_RT.enter();
    let event_loop = EventLoop::<()>::with_user_event().build().expect("event loop");
    let proxy = event_loop.create_proxy();

    let compositor = Arc::new(DefaultCompositor::new({
        let p = proxy.clone();
        move || {
            let _ = p.send_event(());
        }
    }));

    let backend = SkiaBackend::new();
    let mut engine = GosubEngine::<AppConfig>::new(None, Arc::new(backend), compositor.clone());
    // GOSUB_COLOR_SCHEME=dark renders pages and native controls in the dark scheme.
    if std::env::var("GOSUB_COLOR_SCHEME").is_ok_and(|v| v.eq_ignore_ascii_case("dark")) {
        let _ = engine.settings().set(
            "renderer.color_scheme",
            gosub_config::settings::Setting::String("dark".into()),
        );
    }
    let _engine_task = TOKIO_RT.spawn(engine.start().expect("engine start"));

    let proxy_ev = proxy.clone();
    let mut event_rx = engine.subscribe_events();
    TOKIO_RT.spawn(async move {
        loop {
            match event_rx.recv().await {
                Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. } | NavigationEvent::Started { .. },
                    ..
                }) => {
                    let _ = proxy_ev.send_event(());
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    // Dropped events can include TabCrashed, so do not swallow this.
                    log::warn!("event receiver lagged, {n} engine events dropped");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let zone_cfg = ZoneConfig::builder().do_not_track(true).build().expect("ZoneConfig");
    let zone_services = ZoneServices {
        storage: Arc::new(StorageService::new(
            Arc::new(SqliteLocalStore::new(":memory:").expect("local store")),
            Arc::new(InMemorySessionStore::new()),
        )),
        cookie_store: None,
        cookie_jar: None,
        partition_policy: PartitionPolicy::None,
        places: None,
        dns_cache: DnsCache::Shared,
    };

    let mut zone = engine
        .zone_builder()
        .config(zone_cfg)
        .id(ZoneId::from(DEFAULT_ZONE))
        .services(zone_services)
        .create()
        .expect("create_zone");

    let tab = TOKIO_RT
        .block_on(zone.tab_builder().title("Gosub").create())
        .expect("create_tab");

    let tab_id = tab.tab_id;
    let nav_tab = tab.clone();
    let nav_url = initial_url.clone();
    TOKIO_RT.spawn(async move {
        let _ = nav_tab.send(TabCommand::Navigate { url: nav_url }).await;
    });

    let (mouse_tx, mut mouse_rx) = watch::channel::<Option<(f32, f32)>>(None);
    let hover_tab = tab.clone();
    TOKIO_RT.spawn(async move {
        while mouse_rx.changed().await.is_ok() {
            // Copy the value out before awaiting so the Ref guard is dropped.
            let pos = *mouse_rx.borrow_and_update();
            if let Some((x, y)) = pos {
                let _ = hover_tab.send(TabCommand::MouseMove { x, y }).await;
            }
        }
    });

    let mut app = BrowserApp {
        engine,
        zone,
        tab,
        tab_id,
        compositor,
        proxy,
        mouse_tx,
        window: None,
        surface: None,
        surface_size: (0, 0),
        cursor: PhysicalPosition::default(),
        scroll: (0.0, 0.0),
        page_height: 0.0,
        viewport: (1024, 768),
    };

    event_loop.run_app(&mut app).expect("event loop");
}
