//! [`GosubEngine`]: the entry point that owns the zones, the I/O thread, and the
//! [`EngineCommand`]/[`EngineEvent`] bus.

use crate::cookies::CookieStoreHandle;
use crate::engine::events::{ConsoleMessage, EngineCommand, EngineEvent, ResourceUpdate};
use crate::engine::internal_pages::InternalPages;
use crate::engine::types::{ConsoleChannel, EventChannel, IoChannel, ResourceChannel};
use crate::engine::{CONSOLE_CHANNEL_CAPACITY, DEFAULT_CHANNEL_CAPACITY, RESOURCE_CHANNEL_CAPACITY};
use crate::html::RenderConfiguration;
use crate::net::req_ref_tracker::RequestReferenceMap;
use crate::net::tab_identity::TabIdentityRegistry;
use crate::net::{spawn_io_thread, IoHandle};
use crate::zone::{Zone, ZoneConfig, ZoneId, ZoneServices, ZoneSink};
use crate::{EngineConfig, EngineError};
use anyhow::Result;
use gosub_config::Config;
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;
use tracing::instrument;

/// The one switch over the five process settings; see
/// [`GosubEngine::set_process_isolation`].
pub const PROCESS_ISOLATION_SWITCH: &str = "security.process_isolation";

/// The run-only switch's three states; see `GosubEngine::process_isolation_this_run`.
const RUN_SWITCH_UNSET: u8 = 0;
const RUN_SWITCH_OFF: u8 = 1;
const RUN_SWITCH_ON: u8 = 2;

/// The settings that each run one of the engine's components in a sandboxed
/// process of its own.
pub const PROCESS_SETTINGS: [&str; 5] = [
    "security.network_process",
    "security.image_decoder_process",
    "security.renderer_process",
    "security.cookie_vault",
    "security.storage_service",
];

/// Main Gosub engine struct
pub struct GosubEngine<C: RenderConfiguration = crate::html::DefaultRenderConfig> {
    /// Context is what can be shared downstream
    context: Arc<EngineContext>,
    /// Active render backend, concrete per the module config `C`.
    render_backend: Arc<C::RenderBackend>,
    /// Compositor sink that receives finished frames, concrete per the module config `C`.
    /// Shared behind a plain `Arc`: the sink is interior-mutable (`submit_frame(&self)`), so no
    /// outer `RwLock` is required.
    compositor: Arc<C::CompositorSink>,
    /// The engine's single font system (the config's `FontSystem`), shared with the layouter
    /// (measurement) and the renderer (drawing) so the two agree.
    font_system: Arc<Mutex<C::FontSystem>>,
    /// Zones managed by this engine, indexed by [`ZoneId`].
    zones: HashMap<ZoneId, Arc<ZoneSink>>,
    /// Cookie stores of zones that requested persistence, flushed on shutdown.
    cookie_stores: HashMap<ZoneId, CookieStoreHandle>,
    /// The storage service each zone's localStorage was routed through: the
    /// one reference `close_zone` gives back. A zone that stayed in-process
    /// has none, whatever directory its store names.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    local_storage_routes: HashMap<ZoneId, std::path::PathBuf>,
    /// `security.process_isolation` chosen for this run only
    /// ([`Self::set_process_isolation_for_this_run`]): a command-line flag's
    /// choice, which must not become the persisted setting. Outranks the
    /// stored value while set. Three states (unset, off, on) in an atomic,
    /// so the engine stays `Sync` for embedders that share it across threads.
    process_isolation_this_run: std::sync::atomic::AtomicU8,
    /// Command sender used to send commands to the engine run loop.
    cmd_tx: mpsc::Sender<EngineCommand>,
    /// Command receiver (owned by the engine run loop).
    cmd_rx: Option<mpsc::Receiver<EngineCommand>>,
    /// Is the engine running?
    running: bool,

    /// I/O thread handle
    io_handle: Option<IoHandle>,
}

// Engine context that is shared downwards to zones. Renderer-agnostic: the render backend and
// compositor are concrete (per the module config) and live on `GosubEngine`/`ZoneContext`, so the
// network I/O runtime can share this context without being generic.
#[derive(Clone)]
pub struct EngineContext {
    /// Event sender for the low-volume control bus.
    pub event_tx: EventChannel,
    /// Event sender for the high-volume resource stream.
    pub resource_tx: ResourceChannel,
    /// Event sender for the console lines of page scripts.
    pub console_tx: ConsoleChannel,
    /// Global engine configuration
    pub config: Arc<EngineConfig>,
    /// Per-engine settings store (key/value config with persistence and change subscriptions).
    /// A clone of this handle is threaded down to each zone and tab.
    pub config_store: Config,
    /// I/O submission channel, installed once when the engine starts (`start()`), read by each
    /// zone at creation. A `OnceLock` rather than `Arc<RwLock<Option<..>>>`: it is set exactly once
    /// and never swapped, and `EngineContext` is already shared behind an `Arc`, so no inner lock
    /// or `Arc` is needed. Reading before `start()` yields `None` (`EngineError::IoNotStarted`).
    pub(crate) io_tx: OnceLock<IoChannel>,
    /// Map for requests to tabs
    pub request_reference_map: Arc<RwLock<RequestReferenceMap>>,
    /// `gosub://` page registry (built-ins + embedder overrides), shared with every tab.
    pub internal_pages: InternalPages,
    /// Which cookie jar and top-level document each tab has. The I/O side reads
    /// this to attach cookies itself, so no cookie value is ever handled by tab
    /// code - see [`TabIdentityRegistry`].
    pub tab_identities: Arc<TabIdentityRegistry>,
    /// The disk every tab's download spools hold together, which
    /// `net.download.max_total_spool_bytes` bounds.
    pub(crate) download_spool: Arc<crate::net::SpoolBudget>,
    /// The fork server renderers are forked from, if `security.renderer_process`
    /// is on and it started (set once at [`GosubEngine::start`], like `io_tx`).
    /// One per engine: what it holds (a warmed font system, a confinement tier)
    /// is engine-wide state. On the shared context so tab workers can route
    /// their renders through it; behind a `Mutex` because its request/reply
    /// protocol is strictly serial.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub renderer_process: OnceLock<Arc<Mutex<crate::fork_server::client::ForkServer>>>,
    /// The resident renderers forked from it, one per (zone, site); set
    /// together with `renderer_process`. Tabs render through this.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub renderer_pool: OnceLock<Arc<crate::fork_server::pool::RendererPool>>,
    /// The cookie vault, when `security.cookie_vault` started one: zones the
    /// engine provisions jars for keep them there.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub cookie_vault: OnceLock<Arc<crate::cookie_vault::client::CookieVault>>,
    /// The network process's end of its line to the vault, waiting for the I/O
    /// thread to spawn that process.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub net_vault_link: Arc<Mutex<Option<crate::cookie_vault::client::NetVaultLink>>>,
    /// Storage service processes, one per directory, shared by the zones
    /// whose local store lives there.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub storage_services: Arc<Mutex<StorageServices>>,
    /// The DNS fallback question (`dns.remote.fallback = ask`), one for the engine.
    pub(crate) dns_fallback: Arc<crate::net::dns_fallback::DnsFallbackPrompt>,
}

/// Storage service per directory, with how many open zones use it.
#[cfg(all(feature = "process-isolation", target_os = "linux"))]
pub type StorageServices =
    std::collections::HashMap<std::path::PathBuf, (Arc<crate::storage_service::client::ServiceLocalStore>, usize)>;

impl Default for EngineContext {
    fn default() -> Self {
        Self {
            event_tx: broadcast::channel::<EngineEvent>(DEFAULT_CHANNEL_CAPACITY).0,
            resource_tx: broadcast::channel::<ResourceUpdate>(RESOURCE_CHANNEL_CAPACITY).0,
            console_tx: broadcast::channel::<ConsoleMessage>(CONSOLE_CHANNEL_CAPACITY).0,
            config: Arc::new(EngineConfig::default()),
            config_store: crate::engine::settings_store::default_config(),
            io_tx: OnceLock::new(),
            request_reference_map: Arc::new(RwLock::new(RequestReferenceMap::new())),
            internal_pages: InternalPages::with_builtins(),
            tab_identities: Arc::new(TabIdentityRegistry::new()),
            download_spool: Arc::default(),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            renderer_process: OnceLock::new(),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            renderer_pool: OnceLock::new(),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            cookie_vault: OnceLock::new(),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            net_vault_link: Arc::new(Mutex::new(None)),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            storage_services: Arc::new(Mutex::new(std::collections::HashMap::new())),
            dns_fallback: Arc::default(),
        }
    }
}

/// The storage-service registry key for a directory: one process per directory,
/// so two spellings of the same path must land on one entry.
#[cfg(all(feature = "process-isolation", target_os = "linux"))]
fn storage_service_key(dir: std::path::PathBuf) -> std::path::PathBuf {
    std::fs::canonicalize(&dir).unwrap_or(dir)
}

impl<C: RenderConfiguration> GosubEngine<C> {
    /// Create a new engine.
    ///
    /// If `config` is `None`, [`EngineConfig::default`] is used.
    ///
    /// ```
    /// # use gosub_engine as ge;
    /// # use std::sync::Arc;
    /// # use gosub_render_pipeline::render::backends::null::NullBackend;
    /// # use gosub_render_pipeline::render::DefaultCompositor;
    /// let backend = NullBackend::new();
    /// let compositor = DefaultCompositor::default();
    /// let engine = ge::GosubEngine::<ge::DefaultRenderConfig>::new(None, Arc::new(backend), Arc::new(compositor));
    /// ```
    pub fn new(
        config: Option<EngineConfig>,
        backend: Arc<C::RenderBackend>,
        compositor: Arc<C::CompositorSink>,
    ) -> Self {
        // Timed stages go on the telemetry bus from here on, for an embedder that shows
        // what the engine is doing live. Free until someone subscribes.
        crate::telemetry::forward_timing_stages();
        let resolved_config = config.unwrap_or_default();

        // Command channel on which to send and receive engine commands from the UA.
        let (cmd_tx, cmd_rx) = mpsc::channel::<EngineCommand>(DEFAULT_CHANNEL_CAPACITY);

        // Separate buses so per-chunk resource progress and page console output cannot evict
        // control events.
        let (event_tx, _first_rx) = broadcast::channel::<EngineEvent>(DEFAULT_CHANNEL_CAPACITY);
        let (resource_tx, _first_res_rx) = broadcast::channel::<ResourceUpdate>(RESOURCE_CHANNEL_CAPACITY);
        let (console_tx, _first_console_rx) = broadcast::channel::<ConsoleMessage>(CONSOLE_CHANNEL_CAPACITY);

        Self {
            context: Arc::new(EngineContext {
                event_tx: event_tx.clone(),
                resource_tx,
                console_tx,
                config: Arc::new(resolved_config),
                config_store: crate::engine::settings_store::default_config(),
                io_tx: OnceLock::new(),
                request_reference_map: Arc::new(RwLock::new(RequestReferenceMap::new())),
                internal_pages: InternalPages::with_builtins(),
                tab_identities: Arc::new(TabIdentityRegistry::new()),
                download_spool: Arc::default(),
                #[cfg(all(feature = "process-isolation", target_os = "linux"))]
                renderer_process: OnceLock::new(),
                #[cfg(all(feature = "process-isolation", target_os = "linux"))]
                renderer_pool: OnceLock::new(),
                #[cfg(all(feature = "process-isolation", target_os = "linux"))]
                cookie_vault: OnceLock::new(),
                #[cfg(all(feature = "process-isolation", target_os = "linux"))]
                net_vault_link: Arc::new(Mutex::new(None)),
                #[cfg(all(feature = "process-isolation", target_os = "linux"))]
                storage_services: Arc::new(Mutex::new(std::collections::HashMap::new())),
                dns_fallback: Arc::default(),
            }),
            render_backend: backend,
            compositor,
            font_system: Arc::new(Mutex::new(C::FontSystem::default())),
            zones: HashMap::new(),
            cookie_stores: HashMap::new(),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            local_storage_routes: HashMap::new(),
            process_isolation_this_run: std::sync::atomic::AtomicU8::new(RUN_SWITCH_UNSET),
            cmd_tx,
            cmd_rx: Some(cmd_rx),
            io_handle: None,
            running: false,
        }
    }

    /// Starts the engine's I/O runtime and returns the main run-loop future.
    ///
    /// The returned future is intentionally not spawned: the caller decides how to drive it -
    /// `tokio::spawn` it onto a background task, `.await` it inline, or poll it inside a `select!`.
    /// This keeps the engine from imposing a runtime/threading model on the embedder (it can be
    /// driven on the caller's current task/thread). The engine is considered running as soon as
    /// this returns `Ok`; driving the future processes engine commands such as shutdown.
    pub fn start(&mut self) -> Result<impl std::future::Future<Output = ()> + 'static, EngineError> {
        if self.running {
            return Err(EngineError::AlreadyRunning);
        }

        // Which `security.*` process settings survive into this run. Decided
        // before the I/O thread, which is what spawns the network process.
        self.resolve_isolation_settings();

        // The vault before the I/O thread: the network process, spawned there,
        // inherits its line to the vault.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        self.start_cookie_vault();

        // Start the I/O thread. The fetcher config is read from the settings store
        // when a zone first fetches, not here, so `net.*` set after `start()` applies.
        let io_handle = spawn_io_thread(self.context.clone());
        // Set once; `start()` already refuses to run twice, so this never races or overwrites.
        let _ = self.context.io_tx.set(io_handle.subscribe());
        self.io_handle = Some(io_handle);

        // Start metrics HTTP server (GET http://127.0.0.1:9090/metrics)
        #[cfg(feature = "metrics")]
        if self.context.config_store.get_bool("telemetry.metrics_enabled") {
            crate::metrics::start(9090, Arc::clone(&self.context));
        }

        // Spawn the renderer fork server if asked to. Blocks briefly (spawn
        // plus font warm-up, ~200 ms typical) - acceptable at startup, and
        // the answer decides engine-wide behaviour, so it belongs here.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        self.start_renderer_process();

        // Hand the run-loop future to the caller to drive (spawn / await / select!) rather than
        // spawning it ourselves. `run()` yields `None` only if the loop was already taken, which
        // cannot happen here since `self.running` was false above.
        self.run().ok_or(EngineError::AlreadyRunning)
    }

    /// Whether `key` still holds its schema default, i.e. the embedder never
    /// chose it. A default that cannot apply here is dropped quietly; an
    /// explicit choice that cannot apply gets a warning.
    #[cfg_attr(not(feature = "process-isolation"), allow(dead_code))]
    fn setting_at_default(&self, key: &str) -> bool {
        // Not "equals the default": an embedder that sets the default value
        // explicitly (turning the network process on where it is off by
        // default) has still made a choice. The one switch, set, is that
        // choice for all five.
        let store = &self.context.config_store;
        !store.is_overridden(key) && self.process_isolation_switch().is_none()
    }

    /// The switch as chosen: for this run, else as stored; `None` when unset.
    fn process_isolation_switch(&self) -> Option<bool> {
        let store = &self.context.config_store;
        match self
            .process_isolation_this_run
            .load(std::sync::atomic::Ordering::Acquire)
        {
            RUN_SWITCH_OFF => Some(false),
            RUN_SWITCH_ON => Some(true),
            _ => store
                .is_overridden(PROCESS_ISOLATION_SWITCH)
                .then(|| store.get_bool(PROCESS_ISOLATION_SWITCH)),
        }
    }

    /// `security.process_isolation`, when the embedder set it, decides the five
    /// process settings for this run: `false` is the single-process engine,
    /// `true` asks for every component process. The five keep their own
    /// values only while the switch is unset. Transient, like every value the
    /// engine resolves itself: the user's persisted per-component choices stay
    /// what they were for a run with the switch unset.
    fn apply_process_isolation_switch(&self) {
        let store = &self.context.config_store;
        let Some(on) = self.process_isolation_switch() else {
            return;
        };
        for key in PROCESS_SETTINGS {
            let _ = store.set_transient(key, gosub_config::settings::Setting::Bool(on));
        }
        log::info!(
            "{PROCESS_ISOLATION_SWITCH} is {}: {}",
            if on { "on" } else { "off" },
            if on {
                "every component process requested"
            } else {
                "single process, no component processes"
            }
        );
    }

    /// For this run only: what this process cannot do must not be written back as
    /// the embedder's persisted choice, or a run that can would inherit the `false`.
    fn turn_off(&self, key: &str) {
        let _ = self
            .context
            .config_store
            .set_transient(key, gosub_config::settings::Setting::Bool(false));
    }

    /// The `security.*` process settings default to on; here the defaults meet
    /// this process, platform and configuration. Without the embedder's
    /// `child_process::dispatch()` nothing may spawn (a child is this binary
    /// re-exec'd, and would run the embedder's own `main()` - for a GUI
    /// embedder, a phantom window per spawn); the network and decoder
    /// processes are on by default on Linux only, until the macOS and Windows
    /// backends have run in CI; the renderer tier has conditions of its own,
    /// checked in `start_renderer_process`.
    #[allow(clippy::needless_return)] // the cfg arms need explicit returns
    fn resolve_isolation_settings(&self) {
        self.apply_process_isolation_switch();

        #[cfg(not(feature = "process-isolation"))]
        {
            for key in PROCESS_SETTINGS {
                self.turn_off(key);
            }
        }

        #[cfg(feature = "process-isolation")]
        {
            let store = &self.context.config_store;
            if !crate::child_process::was_dispatched() {
                let requested: Vec<&str> = PROCESS_SETTINGS.into_iter().filter(|key| store.get_bool(key)).collect();
                if requested.is_empty() {
                    return;
                }
                if requested.iter().any(|key| !self.setting_at_default(key)) {
                    log::warn!(
                        "{} requested, but gosub_engine::child_process::dispatch() was not called at the \
                         top of main(); running without process isolation",
                        requested.join(", ")
                    );
                } else {
                    log::info!(
                        "process isolation is off: this embedder does not call \
                         gosub_engine::child_process::dispatch() at the top of main()"
                    );
                }
                for key in requested {
                    self.turn_off(key);
                }
                return;
            }

            if !gosub_sandbox::CONFINES_CHILDREN {
                self.refuse_unconfined_children();
                return;
            }

            if !cfg!(target_os = "linux") {
                for key in PROCESS_SETTINGS {
                    if store.get_bool(key) && self.setting_at_default(key) {
                        self.turn_off(key);
                    }
                }
                if PROCESS_SETTINGS.iter().any(|key| store.get_bool(key)) {
                    log::info!(
                        "process isolation was requested explicitly on a platform where it is not on by default"
                    );
                }
            }
        }
    }

    /// A platform with no sandbox backend (Android, the BSDs) starts no component
    /// process, asked for or not: unconfined, a child parsing page content holds
    /// every right this process has, which is worse than parsing it here.
    #[cfg(feature = "process-isolation")]
    fn refuse_unconfined_children(&self) {
        let store = &self.context.config_store;
        let requested: Vec<&str> = PROCESS_SETTINGS.into_iter().filter(|key| store.get_bool(key)).collect();
        if requested.iter().any(|key| !self.setting_at_default(key)) {
            log::warn!(
                "{} requested, but this platform has no sandbox for component processes and they \
                 would run unconfined; running without process isolation",
                requested.join(", ")
            );
        }
        for key in requested {
            self.turn_off(key);
        }
    }

    /// Spawn the cookie vault when `security.cookie_vault` asks for it. With
    /// the network process also on, the two get a direct line so cookie values
    /// on requests bypass this process entirely.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn start_cookie_vault(&self) {
        use crate::cookie_vault::client::CookieVault;
        let store = &self.context.config_store;
        if !store.get_bool("security.cookie_vault") {
            return;
        }
        let with_net = store.get_bool("security.network_process");
        match CookieVault::spawn(with_net) {
            Ok((vault, net_link)) => {
                log::info!(
                    "cookie jars live in a separate, sandboxed vault process{}",
                    if with_net {
                        " (the network process talks to it directly)"
                    } else {
                        ""
                    }
                );
                *self.context.net_vault_link.lock() = net_link;
                let _ = self.context.cookie_vault.set(Arc::new(vault));
            }
            Err(e) => {
                log::error!("security.cookie_vault is on but the vault could not start ({e}); cookies stay in-process");
                self.turn_off("security.cookie_vault");
            }
        }
    }

    /// Spawn the fork server when `security.renderer_process` asks for it.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn start_renderer_process(&mut self) {
        use crate::fork_server::client::ForkServer;
        use crate::fork_server::protocol::ConfinementTier;

        if !self.context.config_store.get_bool("security.renderer_process") {
            return;
        }

        let by_default = self.setting_at_default("security.renderer_process");

        // The configured font system's (static) tier decides the mechanism:
        // only `Full` systems benefit from a warmed fork server.
        // `FontPathsReadable` renders in throwaway exec'd processes spawned
        // per render (see `render_process`) - nothing to start here, and not
        // by default either: that tier has no resident renderers (every scroll
        // and hover is a full render in a fresh process), so an embedder opts
        // into it knowingly.
        let exec_per_render = {
            use gosub_interface::font_system::{Confinement, FontSystem as _};
            match C::FontSystem::confinement() {
                Confinement::Full => false,
                Confinement::FontPathsReadable if by_default => {
                    log::info!(
                        "renderer isolation is off by default for this font system (it reads font \
                         files while operating, so renderers would be exec'd per render); set \
                         security.renderer_process explicitly to opt in"
                    );
                    self.turn_off("security.renderer_process");
                    return;
                }
                // Explicitly asked for: exec-per-render, once the rasterizer check
                // below has passed - that mode ships pixels as much as the fork
                // server's does.
                Confinement::FontPathsReadable => true,
                Confinement::Unsupported(reason) => {
                    if by_default {
                        log::info!(
                            "renderer isolation is off: the configured font system cannot run isolated ({reason})"
                        );
                    } else {
                        log::warn!(
                            "security.renderer_process is on, but the configured font system cannot run \
                             isolated ({reason}); rendering stays in-process"
                        );
                    }
                    self.turn_off("security.renderer_process");
                    return;
                }
            }
        };

        // A renderer that cannot rasterize would ship geometry and no pixels:
        // blank tabs with no way back. Better to say so and stay in-process.
        {
            let fonts: Arc<Mutex<dyn gosub_interface::font_system::FontSystem>> =
                Arc::new(Mutex::new(C::FontSystem::default()));
            if C::forked_tile_rasterizer(fonts).is_none() {
                if by_default {
                    log::info!(
                        "renderer isolation is off: this RenderConfiguration provides no \
                         forked_tile_rasterizer (enable the engine's `cairo-tiles`/`skia-tiles` feature)"
                    );
                } else {
                    log::warn!(
                        "security.renderer_process is on, but this RenderConfiguration provides no \
                         forked_tile_rasterizer (enable the engine's `cairo-tiles`/`skia-tiles` feature, \
                         or implement it); rendering stays in-process"
                    );
                }
                self.turn_off("security.renderer_process");
                return;
            }
        }

        if exec_per_render {
            log::info!(
                "renderer isolation active in exec-per-render mode \
                 (the configured font system reads font files while operating)"
            );
            return;
        }

        match ForkServer::spawn() {
            Ok(mut server) => {
                let tier = server.confinement().clone();
                match tier {
                    ConfinementTier::Unsupported(reason) => {
                        log::warn!(
                            "security.renderer_process is on, but the configured font system cannot run \
                             isolated ({reason}); rendering stays in-process"
                        );
                        self.turn_off("security.renderer_process");
                        server.shutdown();
                    }
                    tier => {
                        log::info!("renderer fork server ready (confinement tier: {tier:?})");
                        // Set once, like `io_tx`; `start()` refuses to run twice.
                        let server = Arc::new(Mutex::new(server));
                        let _ = self
                            .context
                            .renderer_pool
                            .set(Arc::new(crate::fork_server::pool::RendererPool::new(
                                Arc::clone(&server),
                                Some(self.context.event_tx.clone()),
                            )));
                        let _ = self.context.renderer_process.set(server);
                    }
                }
            }
            Err(e) => {
                log::warn!(
                    "security.renderer_process is on, but the fork server could not be started ({e}); \
                     rendering stays in-process. The most likely cause is an embedder that has not \
                     called gosub_engine::child_process::dispatch_with() first thing in main()."
                );
            }
        }
    }

    /// The running renderer fork server, when `security.renderer_process` is on
    /// and it started - the handle render routing goes through. `None` means
    /// this engine renders in-process.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn renderer_process(&self) -> Option<&Arc<Mutex<crate::fork_server::client::ForkServer>>> {
        self.context.renderer_process.get()
    }

    /// The escape audit in the network process; `None` when networking is
    /// in-process (tools and tests).
    #[cfg(feature = "process-isolation")]
    pub async fn audit_net_process(&self) -> Option<gosub_sandbox::audit::AuditReport> {
        self.io_handle.as_ref()?.audit_net().await
    }

    /// The network process's pid; `None` when networking is in-process
    /// (tools and tests).
    #[cfg(feature = "process-isolation")]
    pub async fn net_process_pid(&self) -> Option<u32> {
        self.io_handle.as_ref()?.net_pid().await
    }

    /// Drop the cached DNS answers, in this process and in the network process, so the next
    /// lookup of every name asks again. Nothing to do before `start()`.
    pub async fn clear_dns_cache(&self) {
        if let Some(io) = &self.io_handle {
            io.clear_dns_cache().await;
        }
    }

    /// Whether this embedder answers the DNS fallback question
    /// ([`EngineEvent::DnsFallbackAsked`](crate::events::EngineEvent::DnsFallbackAsked)). Off at
    /// first: with `dns.remote.fallback = ask` and no one to answer, lookups fail while the DoH
    /// or DoT server cannot be used, as with `off`. Returns once the resolvers know.
    pub async fn set_dns_fallback_prompt(&self, enabled: bool) {
        self.context.dns_fallback.set_enabled(enabled);
        if let Some(io) = &self.io_handle {
            io.dns_prompt_changed().await;
        }
    }

    /// The answer to the DNS fallback question with `token`
    /// ([`EngineEvent::DnsFallbackAsked`](crate::events::EngineEvent::DnsFallbackAsked)). An
    /// allow is in force when this returns, and starts each navigation that failed waiting for
    /// it again; for `ThisName`, those that failed on its host, or every one when the host is
    /// the proxy the DNS queries go through. A failed form submission is not sent again. For a
    /// question that is no longer out it does nothing.
    pub fn answer_dns_fallback(&self, token: u64, answer: crate::net::dns_fallback::DnsFallbackAnswer) {
        self.context.dns_fallback.answer(token, answer, &self.context.event_tx);
    }

    /// The DNS fallback question out, as the last
    /// [`EngineEvent::DnsFallbackAsked`](crate::events::EngineEvent::DnsFallbackAsked) told it,
    /// for an embedder that missed the event.
    pub fn dns_fallback_question(&self) -> Option<crate::net::dns_fallback::DnsFallbackQuestion> {
        self.context.dns_fallback.question(&self.context.event_tx)
    }

    /// The cookie vault, when one runs (tools and tests).
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn cookie_vault(&self) -> Option<&Arc<crate::cookie_vault::client::CookieVault>> {
        self.context.cookie_vault.get()
    }

    /// The pool of resident renderers, when `security.renderer_process` is on
    /// and the fork server started: one process per (zone, site), listable
    /// for diagnostics.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn renderer_pool(&self) -> Option<&Arc<crate::fork_server::pool::RendererPool>> {
        self.context.renderer_pool.get()
    }

    /// The confinement tier the renderer fork server announced, when one is
    /// running: how confined this engine's forked renderers are.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn renderer_process_tier(&self) -> Option<crate::fork_server::protocol::ConfinementTier> {
        self.context
            .renderer_process
            .get()
            .map(|server| server.lock().confinement().clone())
    }

    /// Return a receiver for engine events.
    ///
    /// The control bus: navigation, tab and zone lifecycle, downloads, input feedback,
    /// crashes. Per-resource detail and page console output are on streams of their own - see
    /// [`subscribe_resource_events`](Self::subscribe_resource_events) and
    /// [`subscribe_console_events`](Self::subscribe_console_events).
    ///
    /// Bounded: a receiver that falls behind gets
    /// [`RecvError::Lagged`](broadcast::error::RecvError::Lagged) and loses the oldest
    /// events, which can include [`TabCrashed`](EngineEvent::TabCrashed). Keep the receive
    /// loop short.
    pub fn subscribe_events(&self) -> broadcast::Receiver<EngineEvent> {
        self.context.event_tx.subscribe()
    }

    /// Return a receiver for the per-resource stream: one [`ResourceUpdate`] per fetch
    /// lifecycle step, including a `Progress` per chunk of every subresource.
    ///
    /// Separate from [`subscribe_events`](Self::subscribe_events) because these arrive at
    /// network rate and would otherwise evict control events from a bounded buffer. Opt-in:
    /// a shell that shows no per-resource detail never subscribes.
    pub fn subscribe_resource_events(&self) -> broadcast::Receiver<ResourceUpdate> {
        self.context.resource_tx.subscribe()
    }

    /// Return a receiver for what page scripts write to their console: one
    /// [`ConsoleMessage`] per `console.*` call.
    ///
    /// Separate from [`subscribe_events`](Self::subscribe_events) because a page that logs in
    /// a loop would otherwise evict control events from a bounded buffer. A receiver that falls
    /// behind loses the oldest lines. A line is sent before the
    /// [`ScriptResult`](EngineEvent::ScriptResult) or
    /// [`JavaScriptError`](EngineEvent::JavaScriptError) that follows it, so it is in this
    /// stream by the time that event arrives, unless the receiver lagged past it. The order
    /// between the two streams is not kept otherwise.
    pub fn subscribe_console_events(&self) -> broadcast::Receiver<ConsoleMessage> {
        self.context.console_tx.subscribe()
    }

    /// The `gosub://` page registry. Register a provider to add an internal page or override
    /// a built-in one (e.g. a branded `home`); see [`InternalPages`]. Registration works at
    /// any time - pages are resolved when navigated to.
    pub fn internal_pages(&self) -> &InternalPages {
        &self.context.internal_pages
    }

    /// The engine's settings store, for reading or overriding settings (e.g.
    /// `net.user_agent`). Usable before or after [`start`](Self::start). `net.*` settings
    /// are read when a zone makes its first request, so an override applies to zones that
    /// start fetching after it; zones already fetching keep the values they were built with.
    pub fn settings(&self) -> &Config {
        &self.context.config_store
    }

    /// Run the engine's components in separate sandboxed processes (`true`),
    /// or everything in this process as the engine always has (`false`). The
    /// same as setting `security.process_isolation`: it decides all five
    /// `security.*` process settings at [`start`](Self::start). **Persisted**
    /// like any setting: with a persistent settings adapter it holds for
    /// later runs too, until the key is removed - the user's preference. A
    /// command-line flag is a choice for this run and belongs to
    /// [`Self::set_process_isolation_for_this_run`]. The per-component
    /// settings are for finer choices while this one is unset. Needs
    /// `child_process::dispatch_with()` first in `main()` to take effect, like
    /// the settings it governs.
    pub fn set_process_isolation(&self, enabled: bool) -> Result<(), EngineError> {
        self.context
            .config_store
            .set(PROCESS_ISOLATION_SWITCH, gosub_config::settings::Setting::Bool(enabled))
            .map_err(|e| EngineError::InvalidConfiguration(e.to_string()))
    }

    /// [`Self::set_process_isolation`] for this run only: nothing is written
    /// to the settings storage, and the choice outranks whatever is stored.
    /// What an embedder's `--single-process` or `--isolated` flag maps to.
    pub fn set_process_isolation_for_this_run(&self, enabled: bool) -> Result<(), EngineError> {
        self.context
            .config_store
            .set_transient(PROCESS_ISOLATION_SWITCH, gosub_config::settings::Setting::Bool(enabled))
            .map_err(|e| EngineError::InvalidConfiguration(e.to_string()))?;
        self.process_isolation_this_run.store(
            if enabled { RUN_SWITCH_ON } else { RUN_SWITCH_OFF },
            std::sync::atomic::Ordering::Release,
        );
        Ok(())
    }

    pub fn backend(&self) -> Arc<C::RenderBackend> {
        Arc::clone(&self.render_backend)
    }

    /// Give this to zones/tabs when constructing them.
    pub fn compositor(&self) -> Arc<C::CompositorSink> {
        Arc::clone(&self.compositor)
    }

    /// Get a clone of the engine’s command sender (mainly for testing or
    /// custom handles).
    #[cfg(test)]
    #[allow(unused)]
    fn command_sender(&self) -> mpsc::Sender<EngineCommand> {
        self.cmd_tx.clone()
    }

    /// Build the engine’s inbound command-loop future (owns everything it needs, hence `'static`).
    ///
    /// Returns `None` if the loop was already taken (engine already started). The caller drives the
    /// future; this method does not spawn it.
    pub fn run(&mut self) -> Option<impl std::future::Future<Output = ()> + 'static> {
        self.running = true;

        let _ = self.context.event_tx.send(EngineEvent::EngineStarted);

        let mut cmd_rx = self.cmd_rx.take()?;

        Some(async move {
            // `Shutdown` is currently the only engine command; turn this back into a
            // dispatch loop once more commands exist.
            if let Some(EngineCommand::Shutdown { reply }) = cmd_rx.recv().await {
                log::trace!("Engine received shutdown command. Shutting down main engine::run() loop");
                let _ = reply.send(Ok(()));
            }
        })
    }

    /// Shuts down the engine
    ///
    #[instrument(name = "engine.shutdown", level = "debug", skip(self))]
    pub async fn shutdown(&mut self) -> Result<(), EngineError> {
        if !self.running {
            return Err(EngineError::NotRunning);
        }

        // Ask the fork server for a clean exit (it kills-and-reaps on drop
        // regardless, but a Shutdown lets it leave without a SIGKILL).
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        {
            if let Some(pool) = self.context.renderer_pool.get() {
                log::trace!("signal: shutting down the resident renderers");
                pool.shutdown_all();
            }
            if let Some(server) = self.context.renderer_process.get() {
                log::trace!("signal: shutting down the renderer fork server");
                server.lock().shutdown();
            }
            for (store, _) in self.context.storage_services.lock().values() {
                store.shutdown();
            }
        }

        // Shutdown I/O thread
        log::trace!("signal: shutting down I/O thread");
        let shutdown_secs = self.context.config_store.get_uint("engine.io_shutdown_secs") as u64;
        if let Some(io) = self.io_handle.take() {
            if let Err(e) = timeout(Duration::from_secs(shutdown_secs), io.shutdown()).await {
                log::warn!("I/O shutdown timed out: {e}");
            }
        } else {
            log::debug!("I/O handle already gone");
        }

        // The vault after I/O, so a response still in flight stores its
        // cookies first; its shutdown waits for the snapshots it sent.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        if let Some(vault) = self.context.cookie_vault.get() {
            log::trace!("signal: shutting down the cookie vault");
            vault.shutdown();
        }

        // Persist cookie stores once nothing can change them any more.
        self.flush_persistence();

        // Send shutdown command to the run loop
        log::trace!("signal: sending shutdown to run loop");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = self.cmd_tx.try_send(EngineCommand::Shutdown { reply: tx });

        // Wait for confirmation that the run loop has exited
        let _ = rx.await.map_err(|e| EngineError::Internal(e.into()))?;
        log::trace!("engine shutdown complete");

        Ok(())
    }

    /// Flush all persistent state (currently: cookie stores) to disk.
    fn flush_persistence(&self) {
        for (zone_id, store) in &self.cookie_stores {
            log::trace!("persisting cookie store of zone {zone_id}");
            store.persist_all();
        }
    }

    /// Create and register a new zone, returning a [`Zone`] for userland code.
    ///
    /// Start building a zone. Everything is optional: the default is an ephemeral profile
    /// with the engine's default [`ZoneConfig`] and a fresh id.
    ///
    /// ```rust,no_run
    /// # use gosub_engine::GosubEngine;
    /// # fn f(engine: &mut GosubEngine) -> Result<(), gosub_engine::EngineError> {
    /// let zone = engine.zone_builder().create()?;
    /// # Ok(()) }
    /// ```
    pub fn zone_builder(&mut self) -> ZoneBuilder<'_, C> {
        ZoneBuilder {
            engine: self,
            config: None,
            id: None,
            services: ZoneServices::default(),
            known_hosts: None,
            client_identities: None,
        }
    }

    /// `None` for `config` uses the engine's [`EngineConfig::default_zone_config`];
    /// `None` for `zone_id` generates a fresh id. Fails with
    /// [`EngineError::ZoneLimitExceeded`] once the engine holds
    /// [`EngineConfig::max_zones`] zones, with [`EngineError::ZoneAlreadyExists`]
    /// for the id of a zone it still holds, and with [`EngineError::CookieStore`]
    /// when the given cookie store cannot provision the zone's jar. The returned handle carries the [`ZoneId`]
    /// and a clone of the engine's command sender, so the caller can send zone
    /// commands without holding a reference to the engine.
    pub(crate) fn create_zone(
        &mut self,
        config: Option<ZoneConfig>,
        services: ZoneServices,
        zone_id: Option<ZoneId>,
    ) -> Result<Zone<C>, EngineError> {
        if self.zones.len() >= self.context.config.max_zones {
            return Err(EngineError::ZoneLimitExceeded);
        }
        // One live zone per id: the vault, the cookie stores and the zone map
        // all key on it, and a second zone would share (and on its way out
        // close) the first one's.
        let zone_id = zone_id.unwrap_or_default();
        if self.zones.contains_key(&zone_id) {
            return Err(EngineError::ZoneAlreadyExists);
        }
        let config = config.unwrap_or_else(|| self.context.config.default_zone_config.clone());
        let cookie_store = services.cookie_store.clone();

        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        let routed = self.route_local_storage(&services);

        // A zone whose jar the engine provisions keeps it in the vault, behind a
        // jar handle that forwards; an embedder-supplied jar is the embedder's.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        let services = match self.context.cookie_vault.get() {
            Some(vault) if services.cookie_jar.is_none() => {
                let vault = Arc::clone(vault);
                let id = zone_id;
                vault.open_zone(id, cookie_store.clone());
                let jar = crate::cookie_vault::client::VaultCookieJar::new(Arc::clone(&vault), id).handle();
                let created = self
                    .create_zone_with_services(
                        config,
                        ZoneServices {
                            cookie_jar: Some(jar),
                            ..services
                        },
                        Some(id),
                        cookie_store,
                    )
                    .map(|mut zone| {
                        // The zone gives the jar back when it goes, closed or dropped.
                        zone.vault_lease = Some(vault.lease(id));
                        zone
                    });
                // No zone came of it: the vault must not keep (or respawn
                // with) a jar nothing will ever close, nor the storage
                // service a reference nothing will give back.
                if created.is_err() {
                    vault.close_zone(id);
                }
                self.settle_local_storage(&created, routed);
                return created;
            }
            _ => services,
        };
        // Without the vault the engine still provisions one jar for the whole
        // zone: its cookie store's, so cookies persist, or else one in memory.
        // Left to the tabs, each would get a fresh jar and share no cookies.
        let services = match services.cookie_jar {
            Some(_) => services,
            None => {
                let jar = match &cookie_store {
                    None => crate::cookies::DefaultCookieJar::new().into(),
                    Some(store) => match store.jar_for(zone_id) {
                        Some(jar) => jar,
                        // The store could not provision the jar. One in memory
                        // would take cookies it never persists, so no zone.
                        None => {
                            let failed = Err(EngineError::CookieStore(anyhow::anyhow!(
                                "the cookie store could not provision a jar for zone {zone_id}"
                            )));
                            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
                            self.settle_local_storage(&failed, routed);
                            return failed;
                        }
                    },
                };
                ZoneServices {
                    cookie_jar: Some(jar),
                    ..services
                }
            }
        };
        let created = self.create_zone_with_services(config, services, Some(zone_id), cookie_store);
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        self.settle_local_storage(&created, routed);
        created
    }

    /// Record which storage service a new zone holds a reference to, for
    /// `close_zone`. A zone that never came to exist is never closed, so its
    /// reference is given back here instead.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn settle_local_storage(&mut self, created: &Result<Zone<C>, EngineError>, routed: Option<std::path::PathBuf>) {
        match (created, routed) {
            (Ok(zone), Some(dir)) => {
                self.local_storage_routes.insert(zone.id, dir);
            }
            (Err(_), routed) => self.release_local_storage(routed),
            (Ok(_), None) => {}
        }
    }

    /// Route a zone's local storage through the storage service process when
    /// its store can be served from a directory. One process per directory.
    /// Returns the registry key it counted the zone under, for
    /// [`Self::release_local_storage`].
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn route_local_storage(&self, services: &ZoneServices) -> Option<std::path::PathBuf> {
        use crate::storage_service::client::ServiceLocalStore;
        if !self.context.config_store.get_bool("security.storage_service") {
            return None;
        }
        let dir = storage_service_key(services.storage.local_store().service_directory()?);
        let mut processes = self.context.storage_services.lock();
        let store = match processes.get_mut(&dir) {
            Some((store, zones)) => {
                *zones += 1;
                Arc::clone(store)
            }
            None => match ServiceLocalStore::new(&dir) {
                Ok(store) => {
                    let store = Arc::new(store);
                    processes.insert(dir.clone(), (Arc::clone(&store), 1));
                    store
                }
                Err(e) => {
                    log::warn!("localStorage stays in-process for {}: {e}", dir.display());
                    return None;
                }
            },
        };
        drop(processes);
        if !services.storage.route_local_through(store) {
            log::warn!(
                "localStorage stays in-process for {}: this zone's storage already handed out an area, \
                 and a second store over the same files would lose writes",
                dir.display()
            );
            self.release_local_storage(Some(dir));
            return None;
        }
        Some(dir)
    }

    /// Give back one zone's reference to a storage service process, ending the
    /// process with its last zone.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn release_local_storage(&self, dir: Option<std::path::PathBuf>) {
        let Some(dir) = dir else {
            return;
        };
        let mut processes = self.context.storage_services.lock();
        let last = match processes.get_mut(&dir) {
            Some((_, zones)) => {
                *zones = zones.saturating_sub(1);
                *zones == 0
            }
            None => false,
        };
        if last {
            if let Some((store, _)) = processes.remove(&dir) {
                store.shutdown();
            }
        }
    }

    fn create_zone_with_services(
        &mut self,
        config: ZoneConfig,
        services: ZoneServices,
        zone_id: Option<ZoneId>,
        cookie_store: Option<crate::cookies::CookieStoreHandle>,
    ) -> Result<Zone<C>, EngineError> {
        let zone = match zone_id {
            Some(zone_id) => Zone::new_with_id(
                zone_id,
                config,
                services,
                self.context.clone(),
                self.render_backend.clone(),
                self.compositor.clone(),
                self.font_system.clone(),
            )?,
            None => Zone::new(
                config,
                services,
                self.context.clone(),
                self.render_backend.clone(),
                self.compositor.clone(),
                self.font_system.clone(),
            )?,
        };

        let zone_id = zone.id;
        self.zones.insert(zone.id, zone.sink.clone());
        // Through the queue its fetches take, so the first of them already finds it.
        let _ = zone.context.io_tx.send(crate::engine::events::IoCommand::RegisterZone {
            zone_id,
            dns_cache: zone.context.services.dns_cache,
        });
        if let Some(store) = cookie_store {
            self.cookie_stores.insert(zone_id, store);
        }

        // Nobody listening is not a reason to fail: the zone exists and is
        // registered, and an error here would hand back no zone to close it with.
        if self
            .context
            .event_tx
            .send(EngineEvent::ZoneCreated { zone_id })
            .is_err()
        {
            log::debug!("zone {zone_id} created with no event subscriber");
        }

        Ok(zone)
    }

    /// Close a zone: stop its tabs and fetcher, release its cookie jar, and free
    /// its [`EngineConfig::max_zones`] slot.
    ///
    /// Persisted cookie data stays on disk (the zone can be reopened later with the
    /// same [`ZoneId`]); only the in-memory state is released. Emits
    /// [`EngineEvent::ZoneClosed`] when done.
    #[instrument(name = "engine.close_zone", level = "debug", skip(self, zone))]
    pub async fn close_zone(&mut self, zone: Zone<C>) {
        let zone_id = zone.id;

        // Stop all tab workers first, so nothing fetches or mutates cookies below.
        // The zone goes with it, and its vault lease, if the engine provisioned
        // its jar there: the vault drops the jar once its last snapshot is with
        // the store.
        zone.close().await;

        // Shut down the zone's fetcher on the I/O thread (ack'd).
        if let Some(io) = &self.io_handle {
            let secs = self.context.config_store.get_uint("engine.io_shutdown_secs") as u64;
            match timeout(Duration::from_secs(secs), io.shutdown_zone(zone_id)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => log::warn!("Zone {zone_id} I/O shutdown failed: {e}"),
                Err(_) => log::warn!("Zone {zone_id} I/O shutdown timed out after {secs}s"),
            }
        }

        // Final cookie snapshot + cache eviction; durable data stays on disk.
        if let Some(store) = self.cookie_stores.remove(&zone_id) {
            store.release_zone(zone_id);
        }

        // The storage service outlives its last zone by nothing.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        {
            let routed = self.local_storage_routes.remove(&zone_id);
            self.release_local_storage(routed);
        }

        self.zones.remove(&zone_id);

        let _ = self.context.event_tx.send(EngineEvent::ZoneClosed { zone_id });
    }
}

/// Builds a [`Zone`]; obtained from [`GosubEngine::zone_builder`].
///
/// Starts from [`ZoneServices::default`] (ephemeral, in-memory). Either replace the whole
/// services struct with [`services`](Self::services), or adjust one piece at a time.
pub struct ZoneBuilder<'a, C: RenderConfiguration> {
    engine: &'a mut GosubEngine<C>,
    config: Option<ZoneConfig>,
    id: Option<ZoneId>,
    services: ZoneServices,
    known_hosts: Option<crate::net::protocols::known_hosts::KnownHostsHandle>,
    client_identities: Option<crate::net::protocols::identities::ClientIdentitiesHandle>,
}

impl<C: RenderConfiguration> ZoneBuilder<'_, C> {
    /// Limits and settings for the zone. Defaults to the engine's `default_zone_config`.
    pub fn config(mut self, config: ZoneConfig) -> Self {
        self.config = Some(config);
        self
    }

    /// A fixed id, to restore a persisted profile across runs. Defaults to a fresh UUID.
    pub fn id(mut self, id: ZoneId) -> Self {
        self.id = Some(id);
        self
    }

    /// Replace the whole services struct.
    pub fn services(mut self, services: ZoneServices) -> Self {
        self.services = services;
        self
    }

    /// Local and session storage.
    pub fn storage(mut self, storage: Arc<crate::storage::StorageService>) -> Self {
        self.services.storage = storage;
        self
    }

    /// The cookie jar. `None` (the default) lets the engine provision the zone's
    /// jar: in the cookie vault when `security.cookie_vault` runs one, else from
    /// the zone's cookie store, else in memory. A jar given here stays in this
    /// process and is never moved into the vault.
    pub fn cookie_jar(mut self, jar: Option<crate::cookies::CookieJarHandle>) -> Self {
        self.services.cookie_jar = jar;
        self
    }

    /// A persistent cookie store, for cookies that survive the process.
    pub fn cookie_store(mut self, store: Option<CookieStoreHandle>) -> Self {
        self.services.cookie_store = store;
        self
    }

    /// How storage is keyed (e.g. per top-level origin).
    pub fn partition_policy(mut self, policy: crate::storage::PartitionPolicy) -> Self {
        self.services.partition_policy = policy;
        self
    }

    /// Bookmarks and visited history. `None` records nothing, as a private profile would.
    pub fn places(mut self, places: Option<crate::places::PlacesHandle>) -> Self {
        self.services.places = places;
        self
    }

    /// Whether the zone's lookups are kept in the engine's DNS cache. `Shared` (the default)
    /// keeps them; `Off` keeps nothing, as a private profile would.
    pub fn dns_cache(mut self, dns_cache: crate::zone::DnsCache) -> Self {
        self.services.dns_cache = dns_cache;
        self
    }

    /// Where the zone keeps the certificates it trusted on first use (`gemini://`). The
    /// default keeps them in memory for the zone's life, so every run trusts anew; pass a
    /// persistent store for a profile. Never share one between a private zone and others.
    pub fn known_hosts(mut self, known_hosts: crate::net::protocols::known_hosts::KnownHostsHandle) -> Self {
        self.known_hosts = Some(known_hosts);
        self
    }

    /// Where the zone keeps the client certificates it presents to servers that ask for one
    /// (`gemini://`, `net::protocols::identities`). The default keeps them in memory for the
    /// zone's life; pass a persistent store for a profile, encrypted, since it holds private
    /// keys. Never share one between a private zone and others.
    pub fn client_identities(mut self, identities: crate::net::protocols::identities::ClientIdentitiesHandle) -> Self {
        self.client_identities = Some(identities);
        self
    }

    /// Create the zone. Fails with [`EngineError::ZoneLimitExceeded`] past `max_zones`, with
    /// [`EngineError::ZoneAlreadyExists`] for the [`id`](Self::id) of a zone the engine still
    /// holds, and with [`EngineError::CookieStore`] when the
    /// [`cookie_store`](Self::cookie_store) cannot provision the zone's jar.
    pub fn create(self) -> Result<Zone<C>, EngineError> {
        let (known_hosts, identities) = (self.known_hosts, self.client_identities);
        let mut zone = self.engine.create_zone(self.config, self.services, self.id)?;
        if let Some(known_hosts) = known_hosts {
            zone.certificates.known_hosts = known_hosts;
        }
        if let Some(identities) = identities {
            zone.certificates.identities = identities;
        }
        Ok(zone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{InMemoryLocalStore, InMemorySessionStore, PartitionPolicy, StorageService};
    use gosub_render_pipeline::render::backends::null::NullBackend;
    use gosub_render_pipeline::render::DefaultCompositor;

    fn services() -> ZoneServices {
        ZoneServices {
            storage: Arc::new(StorageService::new(
                Arc::new(InMemoryLocalStore::new()),
                Arc::new(InMemorySessionStore::new()),
            )),
            cookie_store: None,
            cookie_jar: None,
            partition_policy: PartitionPolicy::None,
            places: None,
            dns_cache: crate::zone::DnsCache::Shared,
        }
    }

    /// A tab closed while its failed navigation waits for the DNS fallback answer leaves nothing
    /// behind, whether it closes alone or with its zone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_closed_tab_no_longer_waits_for_the_dns_fallback() {
        use crate::net::dns_fallback::{DnsFallbackAnswer, DnsFallbackReason, Reply};

        struct Waits;
        impl Reply for Waits {
            fn wanted(&self) -> bool {
                true
            }
            fn answer(self: Box<Self>, _: DnsFallbackAnswer) {}
        }

        let mut engine: GosubEngine = GosubEngine::new(
            None,
            Arc::new(NullBackend::new()),
            Arc::new(DefaultCompositor::default()),
        );
        let _ = engine
            .settings()
            .set_transient("security.network_process", gosub_config::settings::Setting::Bool(false));
        let _join = tokio::spawn(engine.start().expect("start"));
        let context = Arc::clone(&engine.context);
        let prompt = &context.dns_fallback;
        prompt.set_enabled(true);
        let question = gosub_dns::FallbackQuestion {
            server: "dns.test".into(),
            host: "a.test".into(),
            reason: DnsFallbackReason::Unreachable,
            proxy: false,
        };
        assert!(prompt.ask(question, Box::new(Waits), &context.event_tx).is_ok());
        prompt.note_pending("a.test");
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let error = format!(
            "host a.test did not resolve: {}",
            gosub_dns::ResolveError::FallbackPending
        );
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut tabs = Vec::new();
        for _ in 0..2 {
            let tab = zone.tab_builder().create().await.expect("tab");
            assert!(prompt.note_failed(tab.tab_id, &error, tx.downgrade()));
            tabs.push(tab);
        }
        assert_eq!(prompt.waiting_tabs(), 2);
        assert!(zone.close_tab(tabs[0].tab_id).await);
        assert_eq!(prompt.waiting_tabs(), 1);
        engine.close_zone(zone).await;
        assert_eq!(prompt.waiting_tabs(), 0);
        let _ = engine.shutdown().await;
    }

    /// A shared bus would drop the oldest event - possibly `TabCrashed` - once more than
    /// `DEFAULT_CHANNEL_CAPACITY` piled up behind a busy shell.
    #[tokio::test(flavor = "current_thread")]
    async fn resource_flood_does_not_evict_control_events() {
        use crate::engine::events::{ResourceEvent, ResourceUpdate};
        use crate::net::req_ref_tracker::RequestReference;

        let engine = engine_with_max_zones(1);
        let mut control = engine.subscribe_events();

        // A control event, then more resource traffic than the control bus could hold.
        let tab_id = crate::tab::TabId::new();
        let zone_id = ZoneId::new();
        let _ = engine.context.event_tx.send(EngineEvent::TabCrashed {
            tab_id,
            zone_id,
            error: "boom".into(),
        });
        for i in 0..(DEFAULT_CHANNEL_CAPACITY * 4) {
            let _ = engine.context.resource_tx.send(ResourceUpdate {
                tab_id,
                event: ResourceEvent::Progress {
                    request_id: crate::engine::types::RequestId::new(),
                    reference: RequestReference::Navigation(crate::engine::types::NavigationId::new()),
                    received_bytes: i as u64,
                    expected_length: None,
                    elapsed: Duration::from_millis(1),
                },
            });
        }

        match control.try_recv() {
            Ok(EngineEvent::TabCrashed { error, .. }) => assert_eq!(error, "boom"),
            other => panic!("control event was evicted by resource traffic: {other:?}"),
        }
    }

    /// A failing navigation must reach the embedder classified, not as a string it has to
    /// parse. A port with nothing bound to it refuses connections, so this is a transport failure.
    #[tokio::test(flavor = "current_thread")]
    async fn failed_navigation_reports_a_typed_error() {
        use crate::events::NavigationEvent;
        use crate::LoadError;

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        // A port nothing listens on, and not a bad port (Fetch §2.9): port 9, which this used,
        // is one, and gosub-sonar refuses those before connecting from #149 on. Bound, then let
        // go: keeping it bound without listening is refused on Linux, but macOS drops the SYN and
        // the connect times out instead.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("a free port")
            .port();
        tab.navigate(format!("http://127.0.0.1:{port}/nope"))
            .await
            .expect("navigate");

        let error = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    }) => return error,
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for NavigationEvent::Failed");

        assert!(
            matches!(error, LoadError::Connect { .. }),
            "a refused connection should classify as Connect, got {error:?}"
        );
        // And it still prints something a shell can show.
        assert!(!error.to_string().is_empty());

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// An unparseable URL is a different kind of failure from a transport one.
    #[tokio::test(flavor = "current_thread")]
    async fn unparseable_url_reports_invalid_url() {
        use crate::events::NavigationEvent;
        use crate::LoadError;

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        tab.navigate("not a url at all").await.expect("navigate");

        let error = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::FailedUrl { error, .. },
                        ..
                    }) => return error,
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for NavigationEvent::FailedUrl");

        assert!(
            matches!(error, LoadError::InvalidUrl { .. }),
            "expected InvalidUrl, got {error:?}"
        );

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn zone_tab_looks_up_a_live_handle_by_id() {
        let mut engine = engine_with_max_zones(1);
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let created = zone.tab_builder().create().await.expect("tab");

        let looked_up = zone.tab(created.tab_id).expect("tab exists");
        assert_eq!(looked_up.tab_id, created.tab_id);
        // Same sink, so state read through either handle agrees.
        looked_up.set_title("via lookup").await.expect("send");
        tokio::time::timeout(Duration::from_secs(5), async {
            while created.title() != "via lookup" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("title should propagate");

        assert!(zone.tab(crate::tab::TabId::new()).is_none(), "unknown id yields None");
        assert!(zone.close_tab(created.tab_id).await);
        assert!(zone.tab(created.tab_id).is_none(), "closed tab is gone");

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A detached tab gives its `max_tabs` slot back at once, before its worker has
    /// stopped, so a zone that keeps opening and closing tabs never runs out.
    #[tokio::test]
    async fn detached_tab_frees_its_slot() {
        let mut engine = engine_with_max_zones(1);
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let max = ZoneConfig::default().max_tabs;

        let mut tabs = Vec::new();
        for _ in 0..max {
            tabs.push(zone.tab_builder().create().await.expect("tab"));
        }
        assert!(matches!(
            zone.tab_builder().create().await,
            Err(EngineError::TabLimitExceeded)
        ));

        for _ in 0..max * 2 {
            let closing = zone.detach_tab(tabs.remove(0).tab_id).expect("known tab");
            assert!(zone.detach_tab(crate::tab::TabId::new()).is_none(), "unknown id");
            tabs.push(zone.tab_builder().create().await.expect("the slot is free"));
            tokio::time::timeout(Duration::from_secs(10), closing)
                .await
                .expect("the worker stops");
        }

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A page served as an attachment is offered as a download; `RenderDownload` overrides
    /// that and loads the already-spooled body as the page. No second request is made.
    #[tokio::test(flavor = "current_thread")]
    async fn render_download_loads_a_misclassified_page() {
        use crate::events::NavigationEvent;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let hits_srv = hits_srv.clone();
                tokio::spawn(async move {
                    hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let body = "<html><head><title>Actually a page</title></head><body>hi</body></html>";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                         Content-Disposition: attachment; filename=\"page.bin\"\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        tab.navigate(format!("http://127.0.0.1:{port}/page"))
            .await
            .expect("navigate");
        let (offered_url, offer) = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadRequested { url, offer, .. }) => return (url, offer),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for DownloadRequested");
        let served = hits.load(std::sync::atomic::Ordering::SeqCst);
        // The offer is readable off the handle - the recovery path for a lagged receiver.
        assert_eq!(
            tab.pending_downloads().iter().map(|p| p.offer).collect::<Vec<_>>(),
            vec![offer]
        );

        tab.render_download(offer).await.expect("render");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    }) => return,
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    }) => panic!("render failed: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for the rendered page");

        assert_eq!(tab.title(), "Actually a page");
        assert!(tab.pending_downloads().is_empty(), "rendering consumes the offer");
        assert_eq!(tab.url().map(|u| u.to_string()), Some(offered_url.to_string()));
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            served,
            "must not re-fetch"
        );

        // The offer is consumed: a second override has nothing to render.
        tab.render_download(offer).await.expect("send");
        let error = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Failed { error, .. },
                    ..
                }) = events.recv().await
                {
                    return error;
                }
            }
        })
        .await
        .expect("expected a Failed for a consumed offer");
        assert!(matches!(error, crate::LoadError::Content { .. }), "got {error:?}");

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A gopher menu goes through the whole tab pipeline - protocol, routing, parsing - and
    /// lands as a document like any web page.
    #[cfg(feature = "gopher")]
    #[tokio::test]
    async fn a_gopher_menu_loads_as_a_page() {
        use crate::events::NavigationEvent;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(b"iWelcome\t\t\t\r\n0Read me\t/readme\t127.0.0.1\t70\r\n.\r\n")
                        .await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        tab.navigate(format!("gopher://127.0.0.1:{port}/1/"))
            .await
            .expect("navigate");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    }) => return,
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    }) => panic!("gopher navigation failed: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for the gopher page");

        assert_eq!(tab.title(), format!("127.0.0.1:{port}/1/"));
        assert_eq!(
            tab.url().map(|u| u.to_string()),
            Some(format!("gopher://127.0.0.1:{port}/1/"))
        );

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A gopher menu longer than the first bytes read streams through the pipeline, and the
    /// page ends at the menu's terminator though the server keeps the connection open.
    #[cfg(feature = "gopher")]
    #[tokio::test]
    async fn a_long_gopher_menu_streams_to_its_page() {
        use crate::events::NavigationEvent;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let mut menu = b"iWelcome\t\t\t\r\n".repeat(200);
                    menu.extend(b"0Read me\t/readme\t127.0.0.1\t70\r\n.\r\n");
                    let _ = stream.write_all(&menu).await;
                    tokio::time::sleep(Duration::from_secs(60)).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        tab.navigate(format!("gopher://127.0.0.1:{port}/1/"))
            .await
            .expect("navigate");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    }) => return,
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    }) => panic!("gopher navigation failed: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for the gopher page");
        assert_eq!(tab.title(), format!("127.0.0.1:{port}/1/"));

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A gopher binary over the socket's 4 MiB cap is offered as a download and saved whole.
    #[cfg(feature = "gopher")]
    #[tokio::test]
    async fn a_gopher_binary_over_the_cap_downloads_in_full() {
        use crate::events::{DownloadId, NavigationEvent, TabCommand};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const SIZE: usize = 5 * 1024 * 1024;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream.write_all(&vec![7u8; SIZE]).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        tab.navigate(format!("gopher://127.0.0.1:{port}/9/big.bin"))
            .await
            .expect("navigate");
        let (url, offer) = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadRequested { url, offer, .. }) => return (url, offer),
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    }) => panic!("gopher navigation failed: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("no offer");

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("big.bin");
        tab.send(TabCommand::StartDownload {
            id: DownloadId(31),
            url: url.to_string(),
            target_path: target.clone(),
            offer: Some(offer),
        })
        .await
        .expect("start download");
        let received = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadFinished {
                        id: DownloadId(31),
                        received_bytes,
                        ..
                    }) => return received_bytes,
                    Ok(EngineEvent::DownloadFailed {
                        id: DownloadId(31),
                        error,
                        ..
                    }) => panic!("the download failed: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for DownloadFinished");
        assert_eq!(received, SIZE as u64);
        assert_eq!(std::fs::metadata(&target).unwrap().len(), SIZE as u64);

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A finger answer goes through the whole tab pipeline and lands as a page of text, titled
    /// like a page from the web.
    #[cfg(feature = "finger")]
    #[tokio::test]
    async fn a_finger_answer_loads_as_a_page() {
        use crate::events::NavigationEvent;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (line_tx, line_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 64];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let _ = line_tx.send(buf[..n].to_vec());
            let _ = stream.write_all(b"Login: bob\r\nNo plan.\r\n").await;
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        tab.navigate(format!("finger://127.0.0.1:{port}/bob"))
            .await
            .expect("navigate");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    }) => return,
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    }) => panic!("finger navigation failed: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for the finger page");

        assert_eq!(line_rx.await.unwrap(), b"bob\r\n");
        assert_eq!(tab.title(), format!("127.0.0.1:{port}/bob"));
        assert_eq!(
            tab.url().map(|u| u.to_string()),
            Some(format!("finger://127.0.0.1:{port}/bob"))
        );

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A gemini page loads through the whole tab pipeline, its certificate lands in the
    /// zone's known hosts, and a later visit to the same port showing another certificate
    /// fails before the request is sent, with the new certificate's fingerprint. Trusting
    /// that one lets the next visit through, and a redirect it follows commits the page
    /// under where it ended.
    #[cfg(feature = "gemini")]
    #[tokio::test]
    async fn a_gemini_page_loads_and_its_certificate_is_pinned() {
        use crate::events::NavigationEvent;
        use crate::net::gemini::testing::{serve_each, A, A_CERT, B, B_CERT};
        use crate::net::protocols::known_hosts::{key_for, CertPin, InMemoryKnownHosts, KnownHosts};

        let page: &[u8] = b"20 text/gemini\r\n# Hello gemini\r\ntext\r\n";
        let (port, server) = serve_each(
            &[
                (A, page),
                (B, page),
                (B, b"31 /moved\r\n"),
                (B, b"20 text/gemini\r\n# Moved here\r\n"),
            ],
            true,
        )
        .await;
        let store = Arc::new(InMemoryKnownHosts::new());

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine
            .zone_builder()
            .services(services())
            .known_hosts(store.clone())
            .create()
            .expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        let mut outcome = async |url: String| {
            tab.navigate(url).await.expect("navigate");
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match events.recv().await {
                        Ok(EngineEvent::Navigation {
                            event: NavigationEvent::Finished { .. },
                            ..
                        }) => return None,
                        Ok(EngineEvent::Navigation {
                            event: NavigationEvent::Failed { error, .. },
                            ..
                        }) => return Some(error),
                        Ok(_) => continue,
                        Err(e) => panic!("event stream closed: {e}"),
                    }
                }
            })
            .await
            .expect("timed out waiting for the gemini page")
        };

        let first = format!("gemini://127.0.0.1:{port}/");
        assert!(outcome(first.clone()).await.is_none(), "the first visit failed");
        assert_eq!(tab.title(), "Hello gemini");
        assert_eq!(store.pin("127.0.0.1", port), Ok(Some(CertPin::of(A_CERT))));

        let again = format!("gemini://127.0.0.1:{port}/again");
        let error = outcome(again.clone()).await;
        let Some(crate::LoadError::Tls {
            message,
            fingerprint: Some(fingerprint),
            ..
        }) = &error
        else {
            panic!("not a changed certificate: {error:?}");
        };
        assert!(message.contains("changed since the first visit"), "{message}");
        assert_eq!(*fingerprint, CertPin::of(B_CERT).digest());
        assert_eq!(store.pin("127.0.0.1", port), Ok(Some(CertPin::of(A_CERT))));

        // What an embedder does when the user trusts the new certificate.
        let (host, key_port) = key_for(&url::Url::parse(&again).unwrap()).unwrap();
        store.remember(&host, key_port, &CertPin::from_digest(fingerprint));
        assert!(
            outcome(format!("gemini://127.0.0.1:{port}/old")).await.is_none(),
            "the trusted certificate was refused"
        );
        assert_eq!(tab.title(), "Moved here");
        assert_eq!(
            tab.url().map(|u| u.to_string()),
            Some(format!("gemini://127.0.0.1:{port}/moved"))
        );
        let line = |path: &str| Some(format!("gemini://127.0.0.1:{port}{path}\r\n").into_bytes());
        assert_eq!(server.await.unwrap(), [line("/"), None, line("/old"), line("/moved")]);

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A gemini page's link to its own URL loads it again in place of its entry. Its origin is
    /// opaque, so this goes through the link path that carries the page as initiator.
    #[cfg(feature = "gemini")]
    #[tokio::test]
    async fn a_gemini_self_link_replaces_its_entry() {
        use crate::events::{Modifiers, NavigationEvent, TabCommand};
        use crate::net::gemini::testing::{serve_each, A};

        let page: &[u8] = b"20 text/gemini\r\n# Self\r\n=> / again\r\n";
        let (port, server) = serve_each(&[(A, page), (A, page)], true).await;

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        // The last history snapshot once a navigation finishes.
        let mut finished = async || {
            let mut last = None;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match events.recv().await {
                        Ok(EngineEvent::Navigation {
                            event: NavigationEvent::HistoryChanged { history },
                            ..
                        }) => last = Some(history),
                        Ok(EngineEvent::Navigation {
                            event: NavigationEvent::Finished { .. },
                            ..
                        }) => break,
                        Ok(EngineEvent::Navigation {
                            event: NavigationEvent::Failed { error, .. },
                            ..
                        }) => panic!("the gemini page failed: {error:?}"),
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(e) => panic!("event stream closed: {e}"),
                    }
                }
            })
            .await
            .expect("timed out waiting for the gemini page");
            tokio::time::sleep(Duration::from_millis(300)).await;
            while let Ok(e) = events.try_recv() {
                if let EngineEvent::Navigation {
                    event: NavigationEvent::HistoryChanged { history },
                    ..
                } = e
                {
                    last = Some(history);
                }
            }
            last.expect("a history snapshot")
        };

        let url = format!("gemini://127.0.0.1:{port}/");
        tab.navigate(url.clone()).await.expect("navigate");
        assert_eq!(finished().await.entries.len(), 1);

        for key in ["Tab", "Enter"] {
            let _ = tab
                .send(TabCommand::KeyDown {
                    key: key.into(),
                    code: key.into(),
                    modifiers: Modifiers::empty(),
                })
                .await;
        }
        let h = finished().await;
        assert_eq!(h.entries.len(), 1, "the self-link pushed an entry");
        assert_eq!(h.entries[0].url.as_str(), url);
        let line = Some(format!("{url}\r\n").into_bytes());
        assert_eq!(
            server.await.unwrap(),
            [line.clone(), line],
            "the link did not load the page again"
        );

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A gemini server asking for a client certificate fails the navigation with what it
    /// asked; once the embedder adds an identity for that place to the zone's store, the
    /// next visit presents it, and a visit outside its scope does not.
    #[cfg(feature = "gemini")]
    #[tokio::test]
    async fn a_gemini_identity_is_presented_once_the_zone_holds_one() {
        use crate::events::NavigationEvent;
        use crate::net::gemini::testing::{serve_tls, Tls, A, A_CERT};
        use crate::net::protocols::identities::{
            ClientIdentities, ClientIdentity, IdentityScope, InMemoryClientIdentities,
        };
        use crate::net::protocols::known_hosts::{CertPin, InMemoryKnownHosts, KnownHosts};

        let (port, server) = serve_tls(
            &[
                (A, b"60 Who are you?\r\n"),
                (A, b"20 text/gemini\r\n# Welcome back\r\n"),
                (A, b"20 text/gemini\r\n# Public\r\n"),
            ],
            Tls::AskingClients,
            true,
        )
        .await;
        let identities = Arc::new(InMemoryClientIdentities::new());
        let known_hosts = Arc::new(InMemoryKnownHosts::new());

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine
            .zone_builder()
            .services(services())
            .client_identities(identities.clone())
            .known_hosts(known_hosts.clone())
            .create()
            .expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        let mut outcome = async |url: String| {
            tab.navigate(url).await.expect("navigate");
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match events.recv().await {
                        Ok(EngineEvent::Navigation {
                            event: NavigationEvent::Finished { .. },
                            ..
                        }) => return None,
                        Ok(EngineEvent::Navigation {
                            event: NavigationEvent::Failed { error, .. },
                            ..
                        }) => return Some(error),
                        Ok(_) => continue,
                        Err(e) => panic!("event stream closed: {e}"),
                    }
                }
            })
            .await
            .expect("timed out waiting for the gemini page")
        };

        let private = format!("gemini://127.0.0.1:{port}/private/");
        let error = outcome(private.clone()).await;
        let Some(crate::LoadError::ClientCertificate {
            url,
            status: 60,
            message,
            presented: false,
        }) = &error
        else {
            panic!("not a certificate request: {error:?}");
        };
        assert_eq!(url.as_str(), private);
        assert_eq!(message, "Who are you?");
        // The server that asked was reached: the identity goes to the certificate it showed.
        assert_eq!(known_hosts.pin("127.0.0.1", port), Ok(Some(CertPin::of(A_CERT))));

        // What an embedder does when the user makes an identity for the place.
        let identity = ClientIdentity::generate(
            IdentityScope::for_url(&url::Url::parse(url).unwrap()).unwrap(),
            "Visitor",
        )
        .unwrap();
        let certificate = identity.certificate.clone();
        identities.add(identity);
        assert!(
            outcome(format!("{private}page")).await.is_none(),
            "the identity was refused"
        );
        assert_eq!(tab.title(), "Welcome back");
        assert!(outcome(format!("gemini://127.0.0.1:{port}/")).await.is_none());

        let presented: Vec<_> = server.await.unwrap().into_iter().map(|turn| turn.unwrap().1).collect();
        assert_eq!(presented, [None, Some(certificate), None]);

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A link on a gopher menu leads to another menu: a page may take its tab around
    /// gopherspace, and a menu served from this machine may reach this machine.
    #[cfg(feature = "gopher")]
    #[tokio::test]
    async fn a_gopher_link_leads_to_another_menu() {
        use crate::events::{Modifiers, TabCommand};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let selectors = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = selectors.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 1024];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let selector = String::from_utf8_lossy(&buf[..n]).trim_end().to_string();
                    let menu = if selector == "/next" {
                        "iThe next menu\t\t\t\r\n.\r\n".to_string()
                    } else {
                        format!("1Next\t/next\t127.0.0.1\t{port}\r\n.\r\n")
                    };
                    seen.lock().push(selector);
                    let _ = stream.write_all(menu.as_bytes()).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        let first = gopher_page_finished(events.resubscribe());
        tab.navigate(format!("gopher://127.0.0.1:{port}/1/"))
            .await
            .expect("navigate");
        first.await;

        let next = gopher_page_finished(events.resubscribe());
        for key in ["Tab", "Enter"] {
            let _ = tab
                .send(TabCommand::KeyDown {
                    key: key.into(),
                    code: key.into(),
                    modifiers: Modifiers::empty(),
                })
                .await;
        }
        assert_eq!(next.await.as_str(), format!("gopher://127.0.0.1:{port}/1/next"));
        assert_eq!(*selectors.lock(), ["/", "/next"]);

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A menu link whose server does not answer is served by the mirror the menu named for
    /// it, under the mirror's URL.
    #[cfg(feature = "gopher")]
    #[tokio::test]
    async fn a_gopher_link_falls_back_on_its_mirror() {
        use crate::events::{Modifiers, TabCommand};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dead = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 1024];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let menu = if &buf[..n] == b"/next\r\n" {
                        "iThe mirrored menu\t\t\t\r\n.\r\n".to_string()
                    } else {
                        format!("1Next\t/next\t127.0.0.1\t{dead}\r\n+Next\t/next\t127.0.0.1\t{port}\r\n.\r\n")
                    };
                    let _ = stream.write_all(menu.as_bytes()).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        let first = gopher_page_finished(events.resubscribe());
        tab.navigate(format!("gopher://127.0.0.1:{port}/1/"))
            .await
            .expect("navigate");
        first.await;

        let next = gopher_page_finished(events.resubscribe());
        for key in ["Tab", "Enter"] {
            let _ = tab
                .send(TabCommand::KeyDown {
                    key: key.into(),
                    code: key.into(),
                    modifiers: Modifiers::empty(),
                })
                .await;
        }
        assert_eq!(next.await.as_str(), format!("gopher://127.0.0.1:{port}/1/next"));
        assert_eq!(tab.title(), format!("127.0.0.1:{port}/1/next"));

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// The URL of the next gopher page `events` sees finish; panics on a failed one.
    #[cfg(feature = "gopher")]
    async fn gopher_page_finished(mut events: tokio::sync::broadcast::Receiver<EngineEvent>) -> url::Url {
        use crate::events::NavigationEvent;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { url, .. },
                        ..
                    }) => return url,
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    }) => panic!("gopher navigation failed: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for a gopher page")
    }

    /// Whether the next focus change focused something editable.
    async fn focus_moved(mut events: tokio::sync::broadcast::Receiver<EngineEvent>) -> bool {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::FocusChanged { focused, editable, .. }) => return focused && editable,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for focus to move")
    }

    /// A search prompt on a named host submits to that host. The prompt is served without a
    /// connection, and is placed by what its host resolves to: placed public, its submit
    /// could not reach `localhost`.
    #[cfg(feature = "gopher")]
    #[tokio::test]
    async fn a_gopher_search_on_localhost_submits() {
        use crate::events::{Modifiers, TabCommand};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = lines.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 1024];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    seen.lock()
                        .push(String::from_utf8_lossy(&buf[..n]).trim_end().to_string());
                    let _ = stream.write_all(b"iA hit\t\t\t\r\n.\r\n").await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        // Autofocus runs with the rendering, so the tab draws.
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        })
        .await
        .expect("viewport");
        tab.send(TabCommand::ResumeDrawing { fps: 60 }).await.expect("drawing");
        let prompt = gopher_page_finished(events.resubscribe());
        let focused = focus_moved(events.resubscribe());
        tab.navigate(format!("gopher://localhost:{port}/7/find"))
            .await
            .expect("navigate");
        prompt.await;
        // The search field has `autofocus`, honoured once the page has laid out.
        assert!(focused.await, "autofocus focused nothing editable");
        assert!(lines.lock().is_empty(), "the prompt connected: {:?}", lines.lock());

        let results = gopher_page_finished(events.resubscribe());
        tab.send(TabCommand::TextInput { text: "x".into() })
            .await
            .expect("text");
        tab.send(TabCommand::KeyDown {
            key: "Enter".into(),
            code: "Enter".into(),
            modifiers: Modifiers::empty(),
        })
        .await
        .expect("enter");
        assert_eq!(results.await.as_str(), format!("gopher://localhost:{port}/7/find?q=x"));
        assert_eq!(*lines.lock(), ["/find\tx"]);

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A Gopher+ form posts back to its own URL, and its answers, a password here, go to the
    /// server in the data block, not into the URL.
    #[cfg(feature = "gopher")]
    #[tokio::test]
    async fn a_gopher_plus_form_posts_its_answers() {
        use crate::events::{Modifiers, TabCommand};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut asked = Vec::new();
                    let mut byte = [0u8; 1];
                    while stream.read_exact(&mut byte).await.is_ok() {
                        asked.push(byte[0]);
                        let done = if asked.starts_with(b"/f\t+\t1\r\n") {
                            asked.ends_with(b"\r\n.\r\n")
                        } else {
                            asked.ends_with(b"\r\n")
                        };
                        if done {
                            break;
                        }
                    }
                    let reply: &[u8] = if asked.ends_with(b"\t!\r\n") {
                        b"+-1\r\n+ASK:\r\n AskP: Password\r\n.\r\n"
                    } else {
                        b"+-2\r\nwelcome\r\n"
                    };
                    seen.lock().push(String::from_utf8_lossy(&asked).into_owned());
                    let _ = stream.write_all(reply).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        })
        .await
        .expect("viewport");
        tab.send(TabCommand::ResumeDrawing { fps: 60 }).await.expect("drawing");

        let form_url = format!("gopher://localhost:{port}/0/f%09%09%3F");
        let form = gopher_page_finished(events.resubscribe());
        let focused = focus_moved(events.resubscribe());
        tab.navigate(form_url.clone()).await.expect("navigate");
        form.await;
        assert!(focused.await, "autofocus focused nothing editable");

        let result = gopher_page_finished(events.resubscribe());
        tab.send(TabCommand::TextInput { text: "s3cret".into() })
            .await
            .expect("text");
        tab.send(TabCommand::KeyDown {
            key: "Enter".into(),
            code: "Enter".into(),
            modifiers: Modifiers::empty(),
        })
        .await
        .expect("enter");
        assert_eq!(result.await.as_str(), form_url);
        assert_eq!(
            *requests.lock(),
            ["/f\t!\r\n", "/f\t!\r\n", "/f\t+\t1\r\n+-1\r\ns3cret\r\n.\r\n"]
        );

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// `net.*` settings are read when a zone first fetches, so an override made after
    /// `start()` must reach the wire for a zone created afterwards.
    #[tokio::test(flavor = "current_thread")]
    async fn user_agent_set_after_start_is_used_by_new_zones() {
        use crate::events::NavigationEvent;
        use crate::Setting;
        use cow_utils::CowUtils;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let seen = std::sync::Arc::new(parking_lot::Mutex::new(String::new()));
        let seen_srv = seen.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen_srv = seen_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    *seen_srv.lock() = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let body = "<html><body>ok</body></html>";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));

        // After start, before any zone exists.
        engine
            .settings()
            .set("net.user_agent", Setting::String("GosubTest/9.0".into()))
            .expect("set user agent");

        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{port}/"))
            .await
            .expect("navigate");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. } | NavigationEvent::Failed { .. },
                        ..
                    }) => return,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for navigation");

        let request = seen.lock().clone();
        assert!(
            request.cow_to_ascii_lowercase().contains("user-agent: gosubtest/9.0"),
            "override did not reach the wire; request was:\n{request}"
        );

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// The builder with nothing set must yield a working zone: an embedder's first program
    /// should not need to know what `ZoneServices` is.
    #[tokio::test(flavor = "current_thread")]
    async fn zone_builder_defaults_produce_a_usable_zone() {
        use crate::events::{NavigationEvent, TabCommand};

        let mut engine = engine_with_max_zones(2);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));

        let mut zone = engine.zone_builder().create().expect("default zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.send(TabCommand::LoadHtml {
            html: "<html><head><title>Default</title></head><body></body></html>".into(),
            base_url: "https://example.test/".into(),
        })
        .await
        .expect("load");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }) = events.recv().await
                {
                    return;
                }
            }
        })
        .await
        .expect("navigation should finish");
        assert_eq!(tab.title(), "Default");

        // A fixed id is honoured; a per-field override replaces just that field.
        let wanted = ZoneId::new();
        let custom = engine
            .zone_builder()
            .id(wanted)
            .cookie_jar(None)
            .create()
            .expect("custom zone");
        assert_eq!(custom.id, wanted);

        engine.close_zone(custom).await;
        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A per-tab `Accept-Language` set through the builder must reach the wire.
    #[tokio::test(flavor = "current_thread")]
    async fn tab_builder_accept_language_reaches_the_wire() {
        use crate::events::NavigationEvent;
        use cow_utils::CowUtils;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let seen = std::sync::Arc::new(parking_lot::Mutex::new(String::new()));
        let seen_srv = seen.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen_srv = seen_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    *seen_srv.lock() = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let body = "<html><body>ok</body></html>";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().create().expect("zone");
        let tab = zone
            .tab_builder()
            .accept_language("xx-TEST,xx;q=0.5")
            .url(format!("http://127.0.0.1:{port}/"))
            .create()
            .await
            .expect("tab");

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. } | NavigationEvent::Failed { .. },
                    ..
                }) = events.recv().await
                {
                    return;
                }
            }
        })
        .await
        .expect("navigation should complete");

        let request = seen.lock().clone();
        assert!(
            request
                .cow_to_ascii_lowercase()
                .contains("accept-language: xx-test,xx;q=0.5"),
            "per-tab Accept-Language missing; request was:\n{request}"
        );
        let _ = tab;
        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A download body is spooled before the embedder answers, so it is capped: past
    /// `net.download.max_spool_bytes` the navigation fails instead of filling the temp dir.
    #[tokio::test(flavor = "current_thread")]
    async fn oversized_download_fails_instead_of_spooling() {
        use crate::events::NavigationEvent;
        use crate::Setting;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let payload: Vec<u8> = vec![7u8; 64 * 1024];
        let payload_srv = payload.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let payload = payload_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                         Content-Disposition: attachment; filename=\"big.bin\"\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&payload).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        engine
            .settings()
            .set("net.download.max_spool_bytes", Setting::UInt(1024))
            .expect("set cap");
        let mut zone = engine.zone_builder().create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{port}/big.bin"))
            .await
            .expect("navigate");

        let outcome = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadRequested { .. }) => return Err("offer was made past the cap"),
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    }) => return Ok(error),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out");
        let error = outcome.expect("navigation should fail, not offer");
        assert!(error.to_string().contains("max_spool_bytes"), "got {error}");
        assert!(tab.pending_downloads().is_empty());

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// Spooled offers wait on the embedder, 8 to a tab, so `net.download.max_total_spool_bytes`
    /// bounds them across tabs. A body that would go over stops spooling: one that says its
    /// length fails the navigation at the headers, one that does not fails the download once
    /// accepted, as a body past `max_spool_bytes` does. The offers already made stay, and
    /// accepting one or closing its tab gives its bytes back.
    #[tokio::test(flavor = "current_thread")]
    async fn download_spools_share_one_budget_across_tabs() {
        use crate::events::{DownloadId, NavigationEvent, TabCommand};
        use crate::Setting;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        const SIZE: usize = 64 * 1024;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    // `/sized.bin` says its length; anything else is read to the end.
                    let sized = String::from_utf8_lossy(&buf[..n]).starts_with("GET /sized.bin");
                    let length = if sized {
                        format!("Content-Length: {SIZE}\r\n")
                    } else {
                        String::new()
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                         Content-Disposition: attachment; filename=\"a.bin\"\r\n\
                         {length}Connection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&[7u8; SIZE]).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        // Room for one body, not two.
        engine
            .settings()
            .set("net.download.max_total_spool_bytes", Setting::UInt(SIZE + SIZE / 2))
            .expect("set cap");
        let budget = Arc::clone(&engine.context.download_spool);
        let mut zone = engine.zone_builder().create().expect("zone");
        let url = format!("http://127.0.0.1:{port}/a.bin");
        let sized_url = format!("http://127.0.0.1:{port}/sized.bin");
        let dir = tempfile::tempdir().unwrap();

        // What the next navigation of `tab` comes to: its offer, or why it failed.
        async fn offered(
            events: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
            tab: crate::tab::TabId,
        ) -> Result<crate::events::DownloadOfferId, String> {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match events.recv().await {
                        Ok(EngineEvent::DownloadRequested { tab_id, offer, .. }) if tab_id == tab => return Ok(offer),
                        Ok(EngineEvent::Navigation {
                            tab_id,
                            event: NavigationEvent::Failed { error, .. },
                            ..
                        }) if tab_id == tab => return Err(error.to_string()),
                        Ok(_) => continue,
                        Err(e) => panic!("event stream closed: {e}"),
                    }
                }
            })
            .await
            .expect("timed out")
        }
        // How the download `id` ends: finished, or why it failed.
        async fn saved(
            events: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
            id: DownloadId,
        ) -> Result<(), String> {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match events.recv().await {
                        Ok(EngineEvent::DownloadFinished { id: done, .. }) if done == id => return Ok(()),
                        Ok(EngineEvent::DownloadFailed { id: failed, error, .. }) if failed == id => return Err(error),
                        Ok(_) => continue,
                        Err(e) => panic!("event stream closed: {e}"),
                    }
                }
            })
            .await
            .expect("timed out")
        }
        async fn settles(budget: &crate::net::SpoolBudget, at: u64) {
            tokio::time::timeout(Duration::from_secs(10), async {
                while budget.used() != at {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("the spools hold {} bytes, expected {at}", budget.used()));
        }
        let accept = |id: u64, offer| TabCommand::StartDownload {
            id: DownloadId(id),
            url: url.clone(),
            target_path: dir.path().join(format!("{id}.bin")),
            offer: Some(offer),
        };

        let first = zone.tab_builder().create().await.expect("tab");
        first.navigate(url.clone()).await.expect("navigate");
        let first_offer = offered(&mut events, first.tab_id).await.expect("the first offer fits");
        settles(&budget, SIZE as u64).await;

        // A second body of unknown length is offered, but stops spooling at the total.
        let second = zone.tab_builder().create().await.expect("tab");
        second.navigate(url.clone()).await.expect("navigate");
        let second_offer = offered(&mut events, second.tab_id)
            .await
            .expect("offered at the headers");
        second.send(accept(2, second_offer)).await.expect("accept");
        let error = saved(&mut events, DownloadId(2))
            .await
            .expect_err("its body did not fit beside the first");
        assert!(error.contains("net.download.max_total_spool_bytes"), "got {error}");
        // One that says its length does not get as far as an offer.
        second.navigate(sized_url.clone()).await.expect("navigate");
        let error = offered(&mut events, second.tab_id)
            .await
            .expect_err("a declared length over the total fails at the headers");
        assert!(error.contains("net.download.max_total_spool_bytes"), "got {error}");
        assert_eq!(first.pending_downloads().len(), 1, "the first offer stays");
        settles(&budget, SIZE as u64).await;

        // Accepting the first moves its file out of the temp dir, and frees its bytes.
        first.send(accept(1, first_offer)).await.expect("accept");
        saved(&mut events, DownloadId(1)).await.expect("the first is saved");
        settles(&budget, 0).await;

        second.navigate(sized_url).await.expect("navigate");
        offered(&mut events, second.tab_id)
            .await
            .expect("with the first saved, the second fits");
        settles(&budget, SIZE as u64).await;

        // A tab that closes drops its offers, and their bytes with them.
        assert!(zone.close_tab(second.tab_id).await);
        settles(&budget, 0).await;

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A navigation streams its body, so a download is not held to the fetcher's cap on a
    /// buffered body (64 MiB): it spools to disk and is offered, up to `max_spool_bytes`.
    #[tokio::test]
    async fn a_download_past_the_buffered_body_cap_is_offered() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        const SIZE: usize = 80 * 1024 * 1024;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                         Content-Disposition: attachment; filename=\"big.iso\"\r\n\
                         Content-Length: {SIZE}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let chunk = vec![7u8; 1024 * 1024];
                    for _ in 0..SIZE / chunk.len() {
                        if stream.write_all(&chunk).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{port}/big.iso"))
            .await
            .expect("navigate");

        let total = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadRequested { total_bytes, .. }) => return total_bytes,
                    Ok(EngineEvent::Navigation {
                        event: crate::events::NavigationEvent::Failed { error, .. },
                        ..
                    }) => panic!("navigation failed instead of offering: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for DownloadRequested");
        assert_eq!(total, Some(SIZE as u64));

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A download is offered at its response headers, not once its body is in: the shell can
    /// show it while it arrives, and an accepted offer reports progress until it is whole.
    #[tokio::test]
    async fn a_download_is_offered_before_its_body_is_in() {
        use crate::events::{DownloadId, TabCommand};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let payload: Vec<u8> = (0..1024 * 1024).map(|i| (i % 249) as u8).collect();
        let payload_srv = payload.clone();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let release_rx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let payload = payload_srv.clone();
                let release_rx = release_rx.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                         Content-Disposition: attachment; filename=\"held.bin\"\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&payload[..300 * 1024]).await;
                    // The rest only once the test has seen the offer and some progress.
                    if let Some(rx) = release_rx.lock().await.take() {
                        let _ = rx.await;
                    }
                    let _ = stream.write_all(&payload[300 * 1024..]).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{port}/held.bin"))
            .await
            .expect("navigate");

        // The body is held back, so an offer now can only have come at the headers.
        let (url, offer) = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadRequested { url, offer, .. }) => return (url, offer),
                    Ok(EngineEvent::Navigation {
                        event: crate::events::NavigationEvent::Failed { error, .. },
                        ..
                    }) => panic!("navigation failed instead of offering: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("no offer while the body was held back");

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("held.bin");
        tab.send(TabCommand::StartDownload {
            id: DownloadId(11),
            url: url.to_string(),
            target_path: target.clone(),
            offer: Some(offer),
        })
        .await
        .expect("start download");

        // Still held: what has arrived is reported as progress.
        let received = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadProgress {
                        id: DownloadId(11),
                        received_bytes,
                        total_bytes,
                        ..
                    }) => {
                        assert_eq!(total_bytes, Some(payload.len() as u64));
                        return received_bytes;
                    }
                    Ok(EngineEvent::DownloadFinished { id: DownloadId(11), .. }) => {
                        panic!("finished while the body was held back")
                    }
                    Ok(EngineEvent::DownloadFailed { error, .. }) => panic!("download failed: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("no progress while the body was arriving");
        assert!(received < payload.len() as u64, "progress {received} is the whole body");

        release_tx.send(()).unwrap();
        let finished = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadFinished {
                        id: DownloadId(11),
                        received_bytes,
                        ..
                    }) => return received_bytes,
                    Ok(EngineEvent::DownloadFailed { error, .. }) => panic!("download failed: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for DownloadFinished");
        assert_eq!(finished, payload.len() as u64);
        assert_eq!(std::fs::read(&target).unwrap(), payload, "file content must match");

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A server for cancel tests: `/page` is a page with a link, `/flowing.bin` an attachment
    /// that keeps coming, anything else a 1 MiB attachment of which the first 300 KiB come at
    /// once and the rest never.
    async fn held_download_server() -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if buf[..n].starts_with(b"GET /page ") {
                        let page = "<html><body><a href=\"/held.bin\">held</a></body></html>";
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n",
                            page.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(page.as_bytes()).await;
                        return;
                    }
                    if buf[..n].starts_with(b"GET /flowing.bin ") {
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                                    Connection: close\r\n\r\n";
                        let _ = stream.write_all(head.as_bytes()).await;
                        while stream.write_all(&[5u8; 16 * 1024]).await.is_ok() {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                        return;
                    }
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                                Content-Disposition: attachment; filename=\"held.bin\"\r\n\
                                Content-Length: 1048576\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&vec![5u8; 300 * 1024]).await;
                    // Hold the connection open until the client lets go.
                    let _ = stream.read(&mut buf).await;
                });
            }
        });
        port
    }

    /// Wait for download `id` to report progress, then cancel it and wait for it to end.
    /// Returns whether it ended cancelled (`false` for finished or failed).
    async fn cancel_after_progress(
        tab: &crate::tab::TabHandle,
        events: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
        id: crate::events::DownloadId,
    ) -> bool {
        use crate::events::TabCommand;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadProgress { id: got, .. }) if got == id => return,
                    Ok(EngineEvent::DownloadFailed { error, .. }) => panic!("download failed: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("no progress before the cancel");
        tab.send(TabCommand::CancelDownload { id }).await.expect("cancel");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadCancelled { id: got, .. }) if got == id => return true,
                    Ok(EngineEvent::DownloadFinished { id: got, .. }) if got == id => return false,
                    Ok(EngineEvent::DownloadFailed { id: got, .. }) if got == id => return false,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("the download did not end after the cancel")
    }

    /// An accepted offer can be cancelled while its body arrives: it ends cancelled and
    /// leaves no file behind.
    #[tokio::test]
    async fn an_accepted_offer_can_be_cancelled_while_it_arrives() {
        use crate::events::{DownloadId, TabCommand};

        let port = held_download_server().await;
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{port}/held.bin"))
            .await
            .expect("navigate");
        let (url, offer) = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadRequested { url, offer, .. }) => return (url, offer),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("no offer");

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("held.bin");
        tab.send(TabCommand::StartDownload {
            id: DownloadId(21),
            url: url.to_string(),
            target_path: target.clone(),
            offer: Some(offer),
        })
        .await
        .expect("start download");
        assert!(
            cancel_after_progress(&tab, &mut events, DownloadId(21)).await,
            "not cancelled"
        );
        assert!(!target.exists(), "a cancelled offer must not be placed");

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// The temp file of a cancelled offer is gone when it ends, not some time after. Seen by
    /// the disk the spools hold, which is given back after the file goes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_cancelled_offer_has_no_temp_file_left() {
        use crate::events::{DownloadId, TabCommand};

        let port = held_download_server().await;
        let mut engine = engine_with_max_zones(1);
        let spools = engine.context.download_spool.clone();
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        let dir = tempfile::tempdir().unwrap();
        for n in 0..8 {
            tab.navigate(format!("http://127.0.0.1:{port}/held.bin"))
                .await
                .expect("navigate");
            let (url, offer) = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match events.recv().await {
                        Ok(EngineEvent::DownloadRequested { url, offer, .. }) => return (url, offer),
                        Ok(_) => continue,
                        Err(e) => panic!("event stream closed: {e}"),
                    }
                }
            })
            .await
            .expect("no offer");
            tab.send(TabCommand::StartDownload {
                id: DownloadId(n),
                url: url.to_string(),
                target_path: dir.path().join("held.bin"),
                offer: Some(offer),
            })
            .await
            .expect("start download");
            assert!(
                cancel_after_progress(&tab, &mut events, DownloadId(n)).await,
                "offer {n} was not cancelled"
            );
            assert_eq!(spools.used(), 0, "offer {n} still holds its temp file");
        }

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A save-link download can be cancelled while it arrives: it ends cancelled and the
    /// partly written file is removed.
    #[tokio::test]
    async fn a_saved_link_can_be_cancelled_while_it_arrives() {
        use crate::events::{DownloadId, TabCommand};

        let port = held_download_server().await;
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        // From a page, as the context menu offers it.
        tab.navigate(format!("http://127.0.0.1:{port}/page"))
            .await
            .expect("navigate to the page");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: crate::events::NavigationEvent::Finished { .. },
                        ..
                    }) => return,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("the page did not load");

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("held.bin");
        tab.send(TabCommand::StartDownload {
            id: DownloadId(22),
            url: format!("http://127.0.0.1:{port}/held.bin"),
            target_path: target.clone(),
            offer: None,
        })
        .await
        .expect("start download");
        assert!(
            cancel_after_progress(&tab, &mut events, DownloadId(22)).await,
            "not cancelled"
        );
        assert!(!target.exists(), "the partial file must be removed");

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// The cancel also ends the download's stream with an error, which must not win: it ends
    /// cancelled every time, whether the body is held or still coming. Several, as the error
    /// would win only some of the time.
    #[tokio::test]
    async fn a_cancelled_save_never_ends_as_failed() {
        use crate::events::{DownloadId, TabCommand};

        let port = held_download_server().await;
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        // From a page, as the context menu offers it.
        security_after(&tab, &mut events, format!("http://127.0.0.1:{port}/page")).await;

        let dir = tempfile::tempdir().unwrap();
        for n in 0..16 {
            let file = if n % 2 == 0 { "held.bin" } else { "flowing.bin" };
            tab.send(TabCommand::StartDownload {
                id: DownloadId(n),
                url: format!("http://127.0.0.1:{port}/{file}"),
                target_path: dir.path().join(format!("{n}-{file}")),
                offer: None,
            })
            .await
            .expect("start download");
            assert!(
                cancel_after_progress(&tab, &mut events, DownloadId(n)).await,
                "download {n} of {file} was not cancelled"
            );
        }

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// Saves cancelled as soon as they report progress, many at once and on several threads: the
    /// cancel can come while the file is being made, or while the body is being read. Each still
    /// ends cancelled, with no file left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn saves_cancelled_at_any_point_leave_no_file() {
        use crate::events::{DownloadId, TabCommand};

        const ROUNDS: u64 = 8;
        const AT_ONCE: u64 = 32;

        let port = held_download_server().await;
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        // From a page, as the context menu offers it.
        security_after(&tab, &mut events, format!("http://127.0.0.1:{port}/page")).await;

        let dir = tempfile::tempdir().unwrap();
        let mut not_cancelled = Vec::new();
        for round in 0..ROUNDS {
            let ids = round * AT_ONCE..(round + 1) * AT_ONCE;
            for n in ids.clone() {
                let file = if n % 2 == 0 { "held.bin" } else { "flowing.bin" };
                tab.send(TabCommand::StartDownload {
                    id: DownloadId(n),
                    url: format!("http://127.0.0.1:{port}/{file}"),
                    target_path: dir.path().join(format!("{n}-{file}")),
                    offer: None,
                })
                .await
                .expect("start download");
            }
            let mut running: std::collections::HashSet<u64> = ids.clone().collect();
            let mut to_cancel = running.clone();
            tokio::time::timeout(Duration::from_secs(30), async {
                while !running.is_empty() {
                    match events.recv().await {
                        Ok(EngineEvent::DownloadProgress { id, .. }) => {
                            if to_cancel.remove(&id.0) {
                                tab.send(TabCommand::CancelDownload { id }).await.expect("cancel");
                            }
                        }
                        Ok(EngineEvent::DownloadCancelled { id, .. }) => {
                            running.remove(&id.0);
                        }
                        Ok(
                            event @ (EngineEvent::DownloadFailed { id, .. } | EngineEvent::DownloadFinished { id, .. }),
                        ) => {
                            running.remove(&id.0);
                            not_cancelled.push(event);
                        }
                        Ok(_) => continue,
                        Err(e) => panic!("event stream closed: {e}"),
                    }
                }
            })
            .await
            .expect("a download did not end after the cancel");
        }

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");

        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            not_cancelled.is_empty() && left.is_empty(),
            "not cancelled: {not_cancelled:?}, files left: {left:?}"
        );
    }

    /// A link on a `file:` page, whose body comes in one piece: it reports progress and is
    /// saved whole, and a target that cannot be made fails with the reason.
    #[tokio::test]
    async fn a_file_link_is_saved_and_a_bad_target_fails() {
        use crate::events::{DownloadId, TabCommand};

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        let dir = tempfile::tempdir().unwrap();
        let payload = vec![9u8; 300 * 1024];
        std::fs::write(dir.path().join("source.bin"), &payload).unwrap();
        std::fs::write(dir.path().join("page.html"), "<html><body>page</body></html>").unwrap();
        let file_url = |name: &str| url::Url::from_file_path(dir.path().join(name)).unwrap().to_string();
        security_after(&tab, &mut events, file_url("page.html")).await;

        let saved = dir.path().join("saved.bin");
        let bad = dir.path().join("missing").join("saved.bin");
        for (n, target) in [(1, &saved), (2, &bad)] {
            tab.send(TabCommand::StartDownload {
                id: DownloadId(n),
                url: file_url("source.bin"),
                target_path: target.clone(),
                offer: None,
            })
            .await
            .expect("start download");
        }
        let (mut progress, mut finished, mut failed) = (None, None, None);
        tokio::time::timeout(Duration::from_secs(10), async {
            while finished.is_none() || failed.is_none() {
                match events.recv().await {
                    Ok(EngineEvent::DownloadProgress {
                        id: DownloadId(1),
                        received_bytes,
                        ..
                    }) => progress = Some(received_bytes),
                    Ok(EngineEvent::DownloadFinished {
                        id: DownloadId(1),
                        received_bytes,
                        ..
                    }) => finished = Some(received_bytes),
                    Ok(EngineEvent::DownloadFailed {
                        id: DownloadId(2),
                        error,
                        ..
                    }) => failed = Some(error),
                    Ok(
                        event @ (EngineEvent::DownloadFinished { .. }
                        | EngineEvent::DownloadFailed { .. }
                        | EngineEvent::DownloadCancelled { .. }),
                    ) => panic!("unexpected end: {event:?}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("the downloads did not end");

        assert_eq!(progress, Some(payload.len() as u64));
        assert_eq!(finished, Some(payload.len() as u64));
        assert_eq!(std::fs::read(&saved).unwrap(), payload);
        let reason = std::fs::File::create(&bad).unwrap_err().to_string();
        let error = failed.unwrap();
        assert!(error.contains(&reason), "{error:?} does not say {reason:?}");

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// An accepted offer is the download's from then on: navigating the tab elsewhere while
    /// its body still arrives does not stop it.
    #[tokio::test]
    async fn navigating_away_does_not_stop_an_accepted_offer() {
        use crate::events::{DownloadId, TabCommand};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        const HALF: usize = 512 * 1024;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if buf[..n].starts_with(b"GET /page ") {
                        let page = "<html><body>elsewhere</body></html>";
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n",
                            page.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(page.as_bytes()).await;
                        return;
                    }
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                         Content-Disposition: attachment; filename=\"slow.bin\"\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        2 * HALF
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&vec![7u8; HALF]).await;
                    // Long enough for the tab to have navigated away meanwhile.
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    let _ = stream.write_all(&vec![7u8; HALF]).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{port}/slow.bin"))
            .await
            .expect("navigate");
        let (url, offer) = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadRequested { url, offer, .. }) => return (url, offer),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("no offer");

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("slow.bin");
        tab.send(TabCommand::StartDownload {
            id: DownloadId(23),
            url: url.to_string(),
            target_path: target.clone(),
            offer: Some(offer),
        })
        .await
        .expect("start download");
        tab.navigate(format!("http://127.0.0.1:{port}/page"))
            .await
            .expect("navigate away");
        tab.send(TabCommand::CancelNavigation).await.expect("cancel navigation");

        let received = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadFinished {
                        id: DownloadId(23),
                        received_bytes,
                        ..
                    }) => {
                        return received_bytes;
                    }
                    Ok(EngineEvent::DownloadFailed {
                        id: DownloadId(23),
                        error,
                        ..
                    }) => {
                        panic!("the download stopped with the navigation: {error}")
                    }
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("the download did not finish");
        assert_eq!(received, 2 * HALF as u64);
        assert_eq!(std::fs::metadata(&target).unwrap().len(), 2 * HALF as u64);

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A save-link download cancelled before its file exists leaves alone whatever is at the
    /// target already: the shell may have agreed to overwrite it, but nothing was written.
    #[tokio::test]
    async fn a_download_cancelled_before_its_file_exists_leaves_the_target() {
        use crate::events::{DownloadId, TabCommand};
        use tokio::io::AsyncReadExt;

        // Takes the request and never answers it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream.read(&mut buf).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("kept.bin");
        std::fs::write(&target, b"already here").unwrap();
        tab.send(TabCommand::StartDownload {
            id: DownloadId(24),
            url: format!("http://127.0.0.1:{port}/never.bin"),
            target_path: target.clone(),
            offer: None,
        })
        .await
        .expect("start download");
        tab.send(TabCommand::CancelDownload { id: DownloadId(24) })
            .await
            .expect("cancel");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadCancelled { id: DownloadId(24), .. }) => return,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("the download did not end cancelled");
        assert_eq!(std::fs::read(&target).unwrap(), b"already here");

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// Rendering an offer whose body still arrives, then cancelling that navigation, stops
    /// the transfer: a rendered offer has no download id, so nothing else could.
    #[tokio::test]
    async fn cancelling_a_rendered_offer_stops_its_transfer() {
        use crate::events::TabCommand;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Sends the first part of a large page served as an attachment, then holds the rest
        // back, and says when the client lets go of the connection.
        let (closed_tx, mut closed_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let closed_tx = closed_tx.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                                Content-Disposition: attachment; filename=\"page.html\"\r\n\
                                Content-Length: 1048576\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&vec![b'a'; 300 * 1024]).await;
                    let _ = stream.read(&mut buf).await;
                    let _ = closed_tx.send(());
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{port}/page.html"))
            .await
            .expect("navigate");
        let offer = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadRequested { offer, .. }) => return offer,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("no offer");

        tab.send(TabCommand::RenderDownload { offer }).await.expect("render");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: crate::events::NavigationEvent::Started { .. },
                        ..
                    }) => return,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("the render did not start");
        tab.send(TabCommand::CancelNavigation).await.expect("cancel navigation");
        tokio::time::timeout(Duration::from_secs(10), closed_rx.recv())
            .await
            .expect("the transfer went on after its navigation was cancelled");

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// Serves `head` and the first 300 KiB of a 1 MiB body, holds the rest back, and sends
    /// the request path when the client lets go of that connection. A tab that shows a page
    /// also asks for `/favicon.ico`, so a close is only known by its path.
    async fn serve_held_back(head: &'static str) -> (u16, tokio::sync::mpsc::UnboundedReceiver<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (closed_tx, closed_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let closed_tx = closed_tx.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                    let head = format!("HTTP/1.1 200 OK\r\n{head}Content-Length: 1048576\r\nConnection: close\r\n\r\n");
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&b"<r/>".repeat(75 * 1024)).await;
                    let _ = stream.read(&mut buf).await;
                    let _ = closed_tx.send(path);
                });
            }
        });
        (port, closed_rx)
    }

    #[derive(Debug, PartialEq)]
    enum Ending {
        Page,
        Download,
        Failed,
    }

    /// How a navigation to `url` ends. With `closed`, also waits (with the zone still open,
    /// so closing it does not end the transfer) until the server sees the connection for
    /// `url`'s path let go.
    async fn navigation_ending(
        engine: &mut GosubEngine,
        max_document_bytes: usize,
        url: String,
        closed: Option<&mut tokio::sync::mpsc::UnboundedReceiver<String>>,
    ) -> Ending {
        use crate::events::NavigationEvent;
        use crate::Setting;
        let mut events = engine.subscribe_events();
        engine
            .settings()
            .set("net.document.max_bytes", Setting::UInt(max_document_bytes))
            .expect("set limit");
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        let path = url::Url::parse(&url).expect("url").path().to_string();
        tab.navigate(url).await.expect("navigate");
        let ending = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        tab_id,
                        event: NavigationEvent::Finished { .. },
                    }) if tab_id == tab.tab_id => return Ending::Page,
                    Ok(EngineEvent::DownloadRequested { tab_id, .. }) if tab_id == tab.tab_id => {
                        return Ending::Download
                    }
                    Ok(EngineEvent::Navigation {
                        tab_id,
                        event: NavigationEvent::Failed { .. },
                    }) if tab_id == tab.tab_id => return Ending::Failed,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("the navigation did not end");
        if let Some(closed) = closed {
            tokio::time::timeout(Duration::from_secs(10), async {
                while closed.recv().await.is_some_and(|seen| seen != path) {}
            })
            .await
            .expect("the transfer went on past the limit");
        }
        engine.close_zone(zone).await;
        ending
    }

    /// An XML, JSON or text response larger than `net.document.max_bytes` shows as text, and
    /// the part past the limit is not fetched: the connection is let go.
    #[tokio::test]
    async fn a_text_view_over_the_document_limit_finishes_and_stops_its_transfer() {
        let mut engine = engine_with_max_zones(1);
        let _join = tokio::spawn(engine.start().expect("start"));
        for head in [
            "Content-Type: application/xml\r\n",
            "Content-Type: application/rss+xml\r\n",
            "Content-Type: text/plain\r\n",
            "Content-Type: application/json\r\n",
        ] {
            let (port, mut closed_rx) = serve_held_back(head).await;
            let url = format!("http://127.0.0.1:{port}/feed");
            let ending = navigation_ending(&mut engine, 4096, url, Some(&mut closed_rx)).await;
            assert_eq!(ending, Ending::Page, "{head}");
        }
        engine.shutdown().await.expect("shutdown");
    }

    /// An XHTML or XML attachment is offered as a download, not shown.
    #[tokio::test]
    async fn an_xhtml_or_xml_attachment_is_offered_as_a_download() {
        let mut engine = engine_with_max_zones(1);
        let _join = tokio::spawn(engine.start().expect("start"));
        for head in [
            "Content-Type: application/xhtml+xml\r\nContent-Disposition: attachment\r\n",
            "Content-Type: application/xml\r\nContent-Disposition: attachment; filename=\"a.xml\"\r\n",
        ] {
            let (port, _closed_rx) = serve_held_back(head).await;
            let url = format!("http://127.0.0.1:{port}/a");
            assert_eq!(
                navigation_ending(&mut engine, 4096, url, None).await,
                Ending::Download,
                "{head}"
            );
        }
        engine.shutdown().await.expect("shutdown");
    }

    /// A navigation has no deadline for its whole body: a download that takes longer than
    /// `net.timeout.body_secs` is still offered, as long as it keeps arriving.
    #[tokio::test]
    async fn a_download_slower_than_the_body_deadline_is_offered() {
        use crate::Setting;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let chunk = vec![3u8; 1024];
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                         Content-Disposition: attachment; filename=\"slow.bin\"\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        chunk.len() * 6
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    for _ in 0..6 {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        if stream.write_all(&chunk).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        engine
            .settings()
            .set("net.timeout.body_secs", Setting::UInt(1))
            .expect("set body deadline");
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{port}/slow.bin"))
            .await
            .expect("navigate");

        let total = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::DownloadRequested { total_bytes, .. }) => return total_bytes,
                    Ok(EngineEvent::Navigation {
                        event: crate::events::NavigationEvent::Failed { error, .. },
                        ..
                    }) => panic!("navigation failed instead of offering: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for DownloadRequested");
        assert_eq!(total, Some(6 * 1024));

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A streamed document reaches the parser whole, also past the 4 MiB a shared body keeps
    /// for a late subscriber: the `<title>` at its very end is the one the tab reports.
    #[tokio::test]
    async fn a_large_streamed_document_is_parsed_to_its_end() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut page = String::from("<!doctype html><html><head></head><body>");
        while page.len() < 6 * 1024 * 1024 {
            page.push_str("<p>filler filler filler filler filler filler filler</p>\n");
        }
        page.push_str("<title>the end</title></body></html>");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let page = page.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        page.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(page.as_bytes()).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{port}/long.html"))
            .await
            .expect("navigate");

        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: crate::events::NavigationEvent::Finished { .. },
                        ..
                    }) => return,
                    Ok(EngineEvent::Navigation {
                        event: crate::events::NavigationEvent::Failed { error, .. },
                        ..
                    }) => panic!("navigation failed: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for the navigation to finish");
        // The handle learns the title from the worker's next state update.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tab.title().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(tab.title(), "the end", "the document was cut short");

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// Without `child_process::dispatch()` the process settings must not survive
    /// `start()`: a child would re-exec into this test binary's own startup.
    #[cfg(feature = "process-isolation")]
    #[tokio::test]
    async fn process_settings_are_dropped_without_dispatch() {
        use gosub_config::settings::Setting;
        let mut engine = engine_with_max_zones(1);
        for key in [
            "security.network_process",
            "security.image_decoder_process",
            "security.renderer_process",
        ] {
            engine.settings().set(key, Setting::Bool(true)).expect("set");
            assert!(engine.settings().get_bool(key));
        }
        assert!(!crate::child_process::was_dispatched());
        let _join = tokio::spawn(engine.start().expect("start"));
        for key in [
            "security.network_process",
            "security.image_decoder_process",
            "security.renderer_process",
        ] {
            assert!(!engine.settings().get_bool(key), "{key} should have been turned off");
        }
    }

    /// Embedders share the engine across threads; the run-only switch must
    /// not take that away.
    #[test]
    fn the_engine_stays_sync() {
        fn assert_sync<T: Sync>() {}
        assert_sync::<GosubEngine>();
    }

    /// The one switch decides all five for the run: off is the single-process
    /// engine whatever the per-component settings say, on requests every one,
    /// and unset leaves them alone.
    #[test]
    fn the_process_isolation_switch_decides_all_five() {
        use gosub_config::settings::Setting;
        let engine = engine_with_max_zones(1);
        let store = engine.settings();
        store.set("security.cookie_vault", Setting::Bool(true)).expect("set");
        store
            .set("security.renderer_process", Setting::Bool(true))
            .expect("set");

        engine.apply_process_isolation_switch();
        assert!(
            store.get_bool("security.cookie_vault"),
            "unset: the component setting stands"
        );

        engine.set_process_isolation(false).expect("switch off");
        engine.apply_process_isolation_switch();
        for key in PROCESS_SETTINGS {
            assert!(!store.get_bool(key), "{key} is on with the switch off");
        }
        assert!(
            !engine.setting_at_default("security.network_process"),
            "the switch is the embedder's choice for every component"
        );

        engine.set_process_isolation(true).expect("switch on");
        engine.apply_process_isolation_switch();
        for key in PROCESS_SETTINGS {
            assert!(store.get_bool(key), "{key} is off with the switch on");
        }

        // A flag's choice for this run outranks the stored one and is not
        // written back: the stored value stays `true`.
        engine
            .set_process_isolation_for_this_run(false)
            .expect("switch off for this run");
        engine.apply_process_isolation_switch();
        for key in PROCESS_SETTINGS {
            assert!(!store.get_bool(key), "{key} is on with the run's switch off");
        }
        assert!(
            store.is_overridden(PROCESS_ISOLATION_SWITCH),
            "the stored choice is still there"
        );
    }

    /// Where no backend confines a child, an explicit request is refused too:
    /// the setting goes off for the run, and the stored choice stays.
    #[cfg(feature = "process-isolation")]
    #[test]
    fn no_sandbox_backend_means_no_component_process() {
        use gosub_config::settings::Setting;
        let engine = engine_with_max_zones(1);
        let store = engine.settings();
        store.set("security.network_process", Setting::Bool(true)).expect("set");
        engine.set_process_isolation(true).expect("switch on");
        engine.apply_process_isolation_switch();

        engine.refuse_unconfined_children();
        for key in PROCESS_SETTINGS {
            assert!(!store.get_bool(key), "{key} is on with no sandbox to run it in");
        }
        assert!(
            store.is_overridden(PROCESS_ISOLATION_SWITCH),
            "the stored choice is still there"
        );
    }

    /// The defaults are on, but they too need `dispatch()`: an engine in a
    /// process that never dispatched ends up with all three off, quietly.
    #[cfg(feature = "process-isolation")]
    #[tokio::test]
    async fn process_settings_default_on_but_need_dispatch() {
        let mut engine = engine_with_max_zones(1);
        assert!(engine.settings().get_bool("security.network_process"));
        assert!(engine.settings().get_bool("security.image_decoder_process"));
        assert!(engine.settings().get_bool("security.renderer_process"));
        let _join = tokio::spawn(engine.start().expect("start"));
        assert!(!engine.settings().get_bool("security.network_process"));
        assert!(!engine.settings().get_bool("security.image_decoder_process"));
        assert!(!engine.settings().get_bool("security.renderer_process"));
    }

    fn engine_with_max_zones(max_zones: usize) -> GosubEngine {
        let settings = EngineConfig::builder().max_zones(max_zones).build().unwrap();
        GosubEngine::new(
            Some(settings),
            Arc::new(NullBackend::new()),
            Arc::new(DefaultCompositor::default()),
        )
    }

    /// The inversion, end to end: the I/O side stores a `Set-Cookie` from one
    /// navigation and attaches it to the next, with no cookie code on the tab
    /// path at all. Both halves are covered - a failure to store and a failure to
    /// attach look identical here, which is why the second request is inspected
    /// rather than the jar.
    #[tokio::test]
    async fn cookies_are_stored_and_replayed_by_the_io_side() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Only the second request matters; the first exists to hand out the cookie.
        let second_request = Arc::new(Mutex::new(String::new()));
        let captured = second_request.clone();

        // Serves every connection: besides the two navigations the tab may fetch its
        // icon, and which connection comes second is not fixed. The request for
        // `/second` is the one the test is about, wherever it lands.
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let first = request.starts_with("GET /first ");
                if request.starts_with("GET /second ") {
                    *captured.lock() = request;
                }

                let body = b"<html><title>hi</title></html>";
                let set_cookie = if first {
                    "Set-Cookie: sid=abc123; Path=/\r\n"
                } else {
                    ""
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n{set_cookie}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body).await;
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));

        let mut zone = engine.create_zone(None, services(), None).expect("zone");
        // One tab for both navigations: with no zone store or jar configured every
        // tab gets its own jar, so a second tab would start empty.
        let tab = zone.create_tab(Default::default(), None).await.expect("tab");

        tab.navigate(format!("http://127.0.0.1:{port}/first"))
            .await
            .expect("first navigation");
        // The store happens on the I/O side after the response arrives, so the
        // second navigation must not start until the first has been answered. The
        // cookie is stored before the reply is forwarded, so a finished navigation
        // is one whose cookie is already in the jar.
        assert!(
            wait_for(&mut events, |e| matches!(
                e,
                EngineEvent::Navigation {
                    event: crate::events::NavigationEvent::Finished { .. },
                    ..
                }
            ))
            .await,
            "the first navigation never finished"
        );

        tab.navigate(format!("http://127.0.0.1:{port}/second"))
            .await
            .expect("second navigation");

        let mut request = String::new();
        for _ in 0..100 {
            request = second_request.lock().clone();
            if !request.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        use cow_utils::CowUtils;
        assert!(
            request.cow_to_ascii_lowercase().contains("cookie: sid=abc123"),
            "the I/O side should have stored and replayed the cookie, got:\n{request}"
        );

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// Serve `head` (a full response head, no body) to every connection on a local port.
    /// Speaks plain HTTP whatever the client sends, so an `https` client fails its handshake.
    async fn serve_head(head: String) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(head.as_bytes()).await;
            }
        });
        port
    }

    /// Navigate `tab` to `url` and return the security state it shows once the navigation
    /// ends, after checking `SecurityChanged` came before the navigation's end.
    async fn security_after(
        tab: &crate::tab::TabHandle,
        events: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
        url: String,
    ) -> Arc<crate::events::SecurityInfo> {
        use crate::events::NavigationEvent;
        tab.navigate(url).await.expect("navigate");
        let mut changed = false;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::SecurityChanged { tab_id }) if tab_id == tab.tab_id => changed = true,
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. } | NavigationEvent::Failed { .. },
                        ..
                    }) => return,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for the navigation");
        assert!(changed, "no SecurityChanged before the navigation ended");
        tab.security().expect("security state after a navigation")
    }

    /// A page over http is cleartext and loaded; one whose TLS handshake fails, directly or
    /// on the hop a redirect sends it to, is a TLS failure that names that hop.
    #[tokio::test]
    async fn a_tab_reports_the_security_of_what_it_shows() {
        use crate::events::SecurityOutcome;
        use crate::net::protocols::Transport;

        let page = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 0\r\n\
                    Connection: close\r\n\r\n";
        let http = serve_head(page.into()).await;
        // Answers a ClientHello with plain HTTP: the handshake fails.
        let not_tls = serve_head(page.into()).await;
        let redirect = serve_head(format!(
            "HTTP/1.1 302 Found\r\nLocation: https://127.0.0.1:{not_tls}/landing\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        ))
        .await;

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.create_zone(None, services(), None).expect("zone");
        let tab = zone.create_tab(Default::default(), None).await.expect("tab");
        assert_eq!(tab.security(), None, "nothing before the first navigation");

        let info = security_after(&tab, &mut events, format!("http://127.0.0.1:{http}/")).await;
        assert_eq!(info.transport, Some(Transport::Cleartext));
        assert_eq!(info.outcome, SecurityOutcome::Loaded);
        assert_eq!(info.url.as_str(), format!("http://127.0.0.1:{http}/"));

        let info = security_after(&tab, &mut events, format!("https://127.0.0.1:{not_tls}/")).await;
        assert_eq!(info.transport, Some(Transport::Encrypted));
        assert!(
            matches!(&info.outcome, SecurityOutcome::TlsFailed { host, .. } if host == "127.0.0.1"),
            "{:?}",
            info.outcome
        );

        let info = security_after(&tab, &mut events, format!("http://127.0.0.1:{redirect}/")).await;
        assert_eq!(info.url.as_str(), format!("https://127.0.0.1:{not_tls}/landing"));
        assert_eq!(info.transport, Some(Transport::Encrypted));
        assert!(
            matches!(info.outcome, SecurityOutcome::TlsFailed { .. }),
            "{:?}",
            info.outcome
        );

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A local port nothing listens on: a connection to it is refused.
    fn unused_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    /// Load a page of HTML into `tab` at `base_url` and return the security state it shows
    /// once the load finished, with whether `SecurityChanged` came before that.
    async fn security_after_html(
        tab: &crate::tab::TabHandle,
        events: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
        base_url: String,
    ) -> (bool, Option<Arc<crate::events::SecurityInfo>>) {
        use crate::events::{NavigationEvent, TabCommand};
        tab.send(TabCommand::LoadHtml {
            html: "<html><head><title>Problem loading page</title></head><body>offline</body></html>".into(),
            base_url,
        })
        .await
        .expect("load html");
        let mut changed = false;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::SecurityChanged { tab_id }) if tab_id == tab.tab_id => changed = true,
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    }) => return,
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Failed { error, .. },
                        ..
                    }) => panic!("the html failed to load: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for the html");
        (changed, tab.security())
    }

    /// The shell's page for a failed load, loaded at the failed address, keeps the failure's
    /// state: a handshake failure that is no certificate error, a blocked port, a refused
    /// connection, and a redirect whose hop failed. Loaded a second time it still does; the
    /// next page that loads has its own state again.
    #[tokio::test]
    async fn the_error_page_of_a_failed_load_keeps_its_security_state() {
        use crate::events::SecurityOutcome;
        use crate::net::protocols::Transport;
        use crate::net::{BlockReason, TlsFailureKind};

        let page = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 0\r\n\
                    Connection: close\r\n\r\n";
        let http = serve_head(page.into()).await;
        // Answers a ClientHello with plain HTTP: the handshake fails.
        let not_tls = serve_head(page.into()).await;
        let redirect = serve_head(format!(
            "HTTP/1.1 302 Found\r\nLocation: https://127.0.0.1:{not_tls}/landing\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        ))
        .await;
        let refused = format!("http://127.0.0.1:{}/", unused_port());
        // A port Fetch blocks.
        let blocked = "http://127.0.0.1:25/".to_string();

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.create_zone(None, services(), None).expect("zone");
        let tab = zone.create_tab(Default::default(), None).await.expect("tab");

        let handshake = format!("https://127.0.0.1:{not_tls}/");
        let failed = security_after(&tab, &mut events, handshake.clone()).await;
        assert!(
            matches!(
                &failed.outcome,
                SecurityOutcome::TlsFailed { kind, .. } if !kind.is_certificate_error()
            ),
            "{:?}",
            failed.outcome
        );
        let (changed, shown) = security_after_html(&tab, &mut events, handshake.clone()).await;
        assert_eq!(shown, Some(Arc::clone(&failed)), "the handshake failure's error page");
        assert!(!changed, "the error page announced a security change");
        let (changed, shown) = security_after_html(&tab, &mut events, handshake).await;
        assert_eq!(shown, Some(failed), "the error page loaded again");
        assert!(!changed, "the error page loaded again announced a security change");

        let failed = security_after(&tab, &mut events, blocked.clone()).await;
        assert_eq!(
            failed.outcome,
            SecurityOutcome::Blocked {
                reason: BlockReason::BadPort
            }
        );
        let (changed, shown) = security_after_html(&tab, &mut events, blocked).await;
        assert_eq!(shown, Some(failed), "the blocked load's error page");
        assert!(!changed);

        let failed = security_after(&tab, &mut events, refused.clone()).await;
        assert_eq!(failed.outcome, SecurityOutcome::Failed);
        let (changed, shown) = security_after_html(&tab, &mut events, refused).await;
        assert_eq!(shown, Some(failed), "the refused load's error page");
        assert!(!changed);

        // The shell's page goes at the address it asked for, not at the hop that failed.
        let asked = format!("http://127.0.0.1:{redirect}/");
        let failed = security_after(&tab, &mut events, asked.clone()).await;
        assert_eq!(failed.url.as_str(), format!("https://127.0.0.1:{not_tls}/landing"));
        assert!(matches!(
            failed.outcome,
            SecurityOutcome::TlsFailed {
                kind: TlsFailureKind::Handshake | TlsFailureKind::Other,
                ..
            }
        ));
        let (changed, shown) = security_after_html(&tab, &mut events, asked).await;
        assert_eq!(shown, Some(failed), "the failed redirect's error page");
        assert!(!changed);

        let info = security_after(&tab, &mut events, format!("http://127.0.0.1:{http}/")).await;
        assert_eq!(info.outcome, SecurityOutcome::Loaded);
        assert_eq!(info.transport, Some(Transport::Cleartext));
        assert_eq!(info.url.as_str(), format!("http://127.0.0.1:{http}/"));

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A certificate error's page keeps the error, and a page that loads after it has its own
    /// state.
    #[cfg(feature = "gemini")]
    #[tokio::test]
    async fn the_error_page_of_a_certificate_error_keeps_it() {
        use crate::events::SecurityOutcome;
        use crate::net::gemini::testing::{serve, A};
        use crate::net::protocols::Transport;

        // A self-signed certificate, which the client does not trust.
        let (untrusted, _server) = serve(&[A, A, A], b"", false).await;
        let page = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 0\r\n\
                    Connection: close\r\n\r\n";
        let http = serve_head(page.into()).await;

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.create_zone(None, services(), None).expect("zone");
        let tab = zone.create_tab(Default::default(), None).await.expect("tab");

        let address = format!("https://127.0.0.1:{untrusted}/");
        let failed = security_after(&tab, &mut events, address.clone()).await;
        assert!(
            matches!(
                &failed.outcome,
                // No fingerprint: that is for a certificate to pin, which https does not do.
                SecurityOutcome::TlsFailed { kind, fingerprint: None, .. } if kind.is_certificate_error()
            ),
            "{:?}",
            failed.outcome
        );
        let (changed, shown) = security_after_html(&tab, &mut events, address).await;
        assert_eq!(shown, Some(failed), "the certificate error's page");
        assert!(!changed, "the error page announced a security change");

        let info = security_after(&tab, &mut events, format!("http://127.0.0.1:{http}/")).await;
        assert_eq!(info.outcome, SecurityOutcome::Loaded);
        assert_eq!(info.transport, Some(Transport::Cleartext));

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// HTML loaded with no failed load behind it, at another address than the one that failed,
    /// or at an address whose failure a later page replaced, is a page of its own: loaded, with
    /// its address's transport.
    #[tokio::test]
    async fn html_loaded_at_another_address_is_its_own_page() {
        use crate::events::SecurityOutcome;
        use crate::net::protocols::Transport;

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.create_zone(None, services(), None).expect("zone");
        let tab = zone.create_tab(Default::default(), None).await.expect("tab");

        let (changed, shown) = security_after_html(&tab, &mut events, "https://site.test/".into()).await;
        let shown = shown.expect("a state for the html");
        assert!(changed);
        assert_eq!(shown.outcome, SecurityOutcome::Loaded);
        assert_eq!(shown.transport, Some(Transport::Encrypted));

        let failed = security_after(&tab, &mut events, format!("http://127.0.0.1:{}/", unused_port())).await;
        assert_eq!(failed.outcome, SecurityOutcome::Failed);
        let (changed, shown) = security_after_html(&tab, &mut events, "https://other.test/".into()).await;
        let shown = shown.expect("a state for the html");
        assert!(changed);
        assert_eq!(shown.outcome, SecurityOutcome::Loaded);
        assert_eq!(shown.url.as_str(), "https://other.test/");

        // The failure is no longer what the tab shows once another page loaded.
        let address = format!("http://127.0.0.1:{}/", unused_port());
        let failed = security_after(&tab, &mut events, address.clone()).await;
        assert_eq!(failed.outcome, SecurityOutcome::Failed);
        let (changed, _) = security_after_html(&tab, &mut events, "https://other.test/".into()).await;
        assert!(changed);
        let (changed, shown) = security_after_html(&tab, &mut events, address.clone()).await;
        let shown = shown.expect("a state for the html");
        assert!(changed, "html at an address whose failure is gone announced no change");
        assert_eq!(shown.outcome, SecurityOutcome::Loaded);
        assert_eq!(shown.url.as_str(), address);

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A page on a potentially trustworthy origin (loopback) that asks for a stylesheet and an
    /// image over http on another host: the stylesheet is blocked and the image upgraded, and
    /// the tab's security state lists both.
    #[tokio::test]
    async fn a_tab_lists_the_mixed_content_of_its_page() {
        use crate::events::{MixedContentFinding, MixedContentOutcome};

        let body = r#"<!DOCTYPE html><link rel="stylesheet" href="http://mixed.test/a.css"><img src="http://mixed.test/b.png">"#;
        let page = serve_head(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ))
        .await;

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let mut resources = engine.subscribe_resource_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.create_zone(None, services(), None).expect("zone");
        let tab = zone.create_tab(Default::default(), None).await.expect("tab");

        security_after(&tab, &mut events, format!("http://127.0.0.1:{page}/")).await;
        // Wait for both loads to end: an upgraded image whose host has no https is retried,
        // and each attempt reports its upgrade again.
        let mut ended = [false; 2];
        tokio::time::timeout(Duration::from_secs(20), async {
            while ended != [true, true] {
                match resources.recv().await {
                    Ok(crate::events::ResourceUpdate {
                        event: crate::events::ResourceEvent::Failed { url, .. },
                        ..
                    }) => {
                        ended[0] |= url.contains("mixed.test/a.css");
                        ended[1] |= url.contains("mixed.test/b.png");
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(e) => panic!("resource stream closed: {e}"),
                }
            }
        })
        .await
        .expect("the stylesheet and the image never ended");
        let findings: Vec<MixedContentFinding> = tab.security().expect("security state").mixed_content.to_vec();
        let outcome = |at: &str| {
            findings
                .iter()
                .find(|f| f.url.as_str() == at)
                .map(|f| (f.kind, f.outcome.clone()))
        };
        assert_eq!(
            outcome("http://mixed.test/a.css"),
            Some((
                crate::net::types::ResourceKind::Stylesheet,
                MixedContentOutcome::Blocked
            )),
            "{findings:?}"
        );
        assert!(
            matches!(
                outcome("http://mixed.test/b.png"),
                Some((crate::net::types::ResourceKind::Image { .. }, MixedContentOutcome::Upgraded { to }))
                    if to.as_str() == "https://mixed.test/b.png"
            ),
            "{findings:?}"
        );
        assert_eq!(findings.len(), 2, "one finding per load: {findings:?}");

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A cookie a redirect sets reaches the jar before the redirect is
    /// followed, and rides on the next hop: the login shape, where a `302`
    /// hands out the session and sends the browser to the page that needs it.
    #[tokio::test]
    async fn a_cookie_set_on_a_redirect_rides_on_the_next_hop() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let home_request = Arc::new(Mutex::new(String::new()));
        let captured = home_request.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let head = if request.starts_with("GET /login ") {
                    "HTTP/1.1 302 Found\r\nLocation: /home\r\nSet-Cookie: sid=hop1; Path=/\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else {
                    if request.starts_with("GET /home ") {
                        *captured.lock() = request;
                    }
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                };
                let _ = stream.write_all(head.as_bytes()).await;
            }
        });

        let mut engine = engine_with_max_zones(1);
        let _events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.create_zone(None, services(), None).expect("zone");
        let tab = zone.create_tab(Default::default(), None).await.expect("tab");

        tab.navigate(format!("http://127.0.0.1:{port}/login"))
            .await
            .expect("navigation");

        let mut request = String::new();
        for _ in 0..100 {
            request = home_request.lock().clone();
            if !request.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        use cow_utils::CowUtils;
        assert!(
            request.cow_to_ascii_lowercase().contains("cookie: sid=hop1"),
            "the redirect's cookie should ride on the next hop, got:\n{request}"
        );

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A page's `Referrer-Policy` header decides the `Referer` its subresources send, until a
    /// `<meta name="referrer">` changes it for the elements after it; an element's own
    /// `referrerpolicy` beats both.
    #[tokio::test]
    async fn subresources_send_the_referer_the_documents_policy_allows() {
        use std::collections::HashMap;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(HashMap::<String, String>::new()));
        let captured = seen.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = request.split(' ').nth(1).unwrap_or("").to_string();
                let response = if path == "/page" {
                    let body = r#"<html><head><img src="/a.png">
                        <meta name="referrer" content="no-referrer"><img src="/b.png">
                        <img referrerpolicy="unsafe-url" src="/c.png"></head></html>"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nReferrer-Policy: origin\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    captured.lock().entry(path).or_insert(request);
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                };
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });

        let mut engine = engine_with_max_zones(1);
        let _events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.create_zone(None, services(), None).expect("zone");
        let tab = zone.create_tab(Default::default(), None).await.expect("tab");

        tab.navigate(format!("http://127.0.0.1:{port}/page"))
            .await
            .expect("navigation");

        for _ in 0..100 {
            if seen.lock().len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let seen = seen.lock().clone();

        use cow_utils::CowUtils;
        let referer = |path: &str| {
            let request = seen
                .get(path)
                .unwrap_or_else(|| panic!("{path} was never requested: {seen:?}"));
            request
                .cow_to_ascii_lowercase()
                .lines()
                .find_map(|line| line.strip_prefix("referer: ").map(str::to_string))
        };
        assert_eq!(
            referer("/a.png"),
            Some(format!("http://127.0.0.1:{port}/")),
            "the header's origin policy sends the origin alone"
        );
        assert_eq!(referer("/b.png"), None, "the meta's no-referrer sends nothing");
        assert_eq!(
            referer("/c.png"),
            Some(format!("http://127.0.0.1:{port}/page")),
            "the element's unsafe-url sends the whole URL"
        );

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn cookie_store_persists_on_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.json");
        let store: CookieStoreHandle = crate::cookies::JsonCookieStore::new(path.clone()).unwrap().into();

        let mut engine = engine_with_max_zones(1);
        let _event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));

        let mut zone_services = services();
        zone_services.cookie_store = Some(store.clone());
        let mut zone = engine.zone_builder().services(zone_services).create().expect("zone");

        // Tab creation resolves the persistent per-zone jar from the store.
        let _tab = zone.tab_builder().create().await.expect("tab");

        // Store a cookie through the zone's (memoized) persistent jar.
        let jar = store.jar_for(zone.id).expect("persistent jar");
        let url = url::Url::parse("https://example.com/").unwrap();
        let mut headers = http::HeaderMap::new();
        headers.append(http::header::SET_COOKIE, "sid=abc123; Path=/".parse().unwrap());
        jar.write().store_response_cookies(&url, &headers, None);

        engine.shutdown().await.expect("shutdown");

        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(
            contents.contains("sid") && contents.contains("abc123"),
            "cookie should be persisted on shutdown, got: {contents}"
        );
    }

    /// A store given to the bare builder is the jar the zone uses: before, the
    /// builder's default in-memory jar won and the store was never written.
    #[tokio::test]
    async fn builder_zone_uses_its_cookie_store_jar() {
        let dir = tempfile::tempdir().unwrap();
        let store: CookieStoreHandle = crate::cookies::JsonCookieStore::new(dir.path().join("cookies.json"))
            .unwrap()
            .into();

        let mut engine = engine_with_max_zones(1);
        let _event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));

        let zone = engine
            .zone_builder()
            .cookie_store(Some(store.clone()))
            .create()
            .expect("zone");
        let zone_jar = zone.context.services.cookie_jar.clone().expect("a zone jar");
        let store_jar = store.jar_for(zone.id).expect("persistent jar");
        assert!(crate::cookies::CookieJarHandle::ptr_eq(&zone_jar, &store_jar));

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// Without the vault a zone given no jar still gets one, shared by its
    /// tabs, rather than a fresh jar per tab.
    #[tokio::test]
    async fn zone_without_a_jar_gets_one_for_all_its_tabs() {
        let mut engine = engine_with_max_zones(1);
        let _event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));

        let zone = engine.zone_builder().services(services()).create().expect("zone");
        assert!(zone.context.services.cookie_jar.is_some());

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// The request a navigation in a zone with `zone_cfg` sends, as the server read it,
    /// lowercased.
    async fn navigation_request(zone_cfg: ZoneConfig) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Tiny one-shot HTTP server that captures the request it receives.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_srv = captured.clone();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                *captured_srv.lock() = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = b"<html><title>hi</title></html>";
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body).await;
            }
        });

        let mut engine = engine_with_max_zones(1);
        let _event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));

        let mut zone = engine
            .zone_builder()
            .config(zone_cfg)
            .services(services())
            .create()
            .expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{port}/"))
            .await
            .expect("navigate");

        // Wait for the server to capture the request.
        let mut request = String::new();
        for _ in 0..100 {
            request = captured.lock().clone();
            if !request.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
        use cow_utils::CowUtils;
        request.cow_to_ascii_lowercase().into_owned()
    }

    #[tokio::test]
    async fn accept_language_is_sent_with_navigation_requests() {
        let zone_cfg = ZoneConfig::builder()
            .accept_languages("fr-CH, fr;q=0.9")
            .build()
            .unwrap();
        let request = navigation_request(zone_cfg).await;
        assert!(
            request.contains("accept-language: fr-ch, fr;q=0.9"),
            "expected Accept-Language header in request, got:\n{request}"
        );
    }

    /// A zone that names no languages sends the user's, from the system, and none when the
    /// system names none either.
    #[tokio::test]
    async fn accept_language_defaults_to_the_system_languages() {
        let request = navigation_request(ZoneConfig::builder().build().unwrap()).await;
        match crate::engine::locale::os_accept_language() {
            Some(languages) => {
                use cow_utils::CowUtils;
                let expected = format!("accept-language: {}", languages.cow_to_ascii_lowercase());
                assert!(request.contains(&expected), "expected {expected}, got:\n{request}");
            }
            None => assert!(!request.contains("accept-language:"), "{request}"),
        }
    }

    /// A page served from the private network may load its neighbours, also when its host is
    /// a name: `localhost` is placed by the address its response came from, which the I/O
    /// side records before the page is parsed and asks for its stylesheet. (A literal host
    /// would be placed without the record; a name proves the record is there in time.)
    #[tokio::test]
    async fn a_private_page_by_name_loads_its_own_subresources() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let styles = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let styles_srv = styles.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let styles_srv = styles_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let (ctype, body) = if buf[..n].starts_with(b"GET /style.css ") {
                        styles_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        ("text/css", "body { color: red; }")
                    } else {
                        (
                            "text/html",
                            "<html><head><link rel=\"stylesheet\" href=\"/style.css\"></head><body>hi</body></html>",
                        )
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate(format!("http://localhost:{port}/page"))
            .await
            .expect("navigate");

        tokio::time::timeout(Duration::from_secs(10), async {
            while styles.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the page's own stylesheet was refused");
    }

    /// A navigation answered 204 or 205 ends without a download offer, an error or a new
    /// document: the tab gets Cancelled and keeps its page. A traversal answered 204 leaves
    /// the history cursor on the page that stays.
    #[tokio::test]
    async fn navigation_to_no_content_keeps_the_page() {
        use crate::events::NavigationEvent;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // `/flip` is a page the first time and 204 after that.
        let flips = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let flips = flips.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let flip = buf[..n].starts_with(b"GET /flip ");
                    let gone = flip && flips.fetch_add(1, Ordering::SeqCst) > 0;
                    let head = if buf[..n].starts_with(b"GET /204 ") || gone {
                        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string()
                    } else if buf[..n].starts_with(b"GET /205 ") {
                        "HTTP/1.1 205 Reset Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    } else {
                        let page = "<html><head><title>kept</title></head><body>page</body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{page}",
                            page.len()
                        )
                    };
                    let _ = stream.write_all(head.as_bytes()).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        // Every event up to the end of the next navigation; panics on an offer or a failure.
        async fn next_end(events: &mut broadcast::Receiver<EngineEvent>) -> NavigationEvent {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match events.recv().await {
                        Ok(EngineEvent::DownloadRequested { url, .. }) => panic!("download offered for {url}"),
                        Ok(EngineEvent::Navigation {
                            event: event @ (NavigationEvent::Finished { .. } | NavigationEvent::Cancelled { .. }),
                            ..
                        }) => return event,
                        Ok(EngineEvent::Navigation {
                            event: NavigationEvent::Failed { error, .. },
                            ..
                        }) => panic!("navigation failed: {error}"),
                        Ok(_) => continue,
                        Err(e) => panic!("event stream closed: {e}"),
                    }
                }
            })
            .await
            .expect("timed out waiting for the navigation to end")
        }

        tab.navigate(format!("http://127.0.0.1:{port}/page"))
            .await
            .expect("navigate");
        assert!(matches!(next_end(&mut events).await, NavigationEvent::Finished { .. }));

        for status in ["204", "205"] {
            tab.navigate(format!("http://127.0.0.1:{port}/{status}"))
                .await
                .expect("navigate");
            match next_end(&mut events).await {
                NavigationEvent::Cancelled { url, .. } => assert_eq!(url.path(), format!("/{status}")),
                other => panic!("{status}: expected Cancelled, got {other:?}"),
            }
            assert_eq!(tab.url().map(|u| u.path().to_string()).as_deref(), Some("/page"));
            assert_eq!(tab.title(), "kept");
            // The I/O side judges requests without a document against the page again. The
            // announcement is queued, so wait for it.
            let top_level_back = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let top_level = engine.context.tab_identities.get(tab.tab_id).and_then(|i| i.top_level);
                    if top_level.is_some_and(|u| u.path() == "/page") {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(
                top_level_back.is_ok(),
                "{status}: the tab's top-level is still the {status}"
            );
        }

        // Nothing was left pending behind the cancel: the next navigation is a plain one.
        tab.navigate(format!("http://127.0.0.1:{port}/page"))
            .await
            .expect("navigate");
        assert!(matches!(next_end(&mut events).await, NavigationEvent::Finished { .. }));
        assert!(tab.pending_downloads().is_empty());

        // Forward to an entry that now answers 204: the cursor stays on the page shown.
        tab.navigate(format!("http://127.0.0.1:{port}/flip"))
            .await
            .expect("navigate");
        assert!(matches!(next_end(&mut events).await, NavigationEvent::Finished { .. }));
        tab.go_back().await.expect("go back");
        assert!(matches!(next_end(&mut events).await, NavigationEvent::Finished { .. }));
        tab.go_forward().await.expect("go forward");
        assert!(matches!(next_end(&mut events).await, NavigationEvent::Cancelled { .. }));
        assert_eq!(tab.url().map(|u| u.path().to_string()).as_deref(), Some("/page"));
        assert!(tab.can_go_forward(), "the cursor stayed on /flip");

        // After a fragment navigation the page shown is on the fragment's entry.
        tab.navigate(format!("http://127.0.0.1:{port}/page#s"))
            .await
            .expect("navigate");
        assert!(matches!(next_end(&mut events).await, NavigationEvent::Finished { .. }));
        tab.navigate(format!("http://127.0.0.1:{port}/204"))
            .await
            .expect("navigate");
        assert!(matches!(next_end(&mut events).await, NavigationEvent::Cancelled { .. }));
        assert_eq!(
            tab.url().and_then(|u| u.fragment().map(str::to_string)).as_deref(),
            Some("s")
        );
        assert!(tab.can_go_back(), "the cursor went back to /page's entry");
    }

    /// A reload ignoring the cache asks for a fresh copy all the way to the server
    /// (`Cache-Control` and `Pragma: no-cache`, no validators); a plain reload revalidates
    /// the cached page, fresh or not.
    #[tokio::test]
    async fn reloads_ask_the_server() {
        use crate::events::{NavigationEvent, TabCommand};
        use cow_utils::CowUtils;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (heads_tx, mut heads) = mpsc::unbounded_channel::<String>();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let heads_tx = heads_tx.clone();
                tokio::spawn(async move {
                    // The whole head: the test reads its headers, not only the request line.
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&buf).cow_to_ascii_lowercase().into_owned();
                    if head.starts_with("get /page ") {
                        let _ = heads_tx.send(head);
                    }
                    let page = "<html><body>page</body></html>";
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: max-age=3600\r\nETag: \"v1\"\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{page}",
                        page.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        async fn finished(events: &mut broadcast::Receiver<EngineEvent>) {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match events.recv().await {
                        Ok(EngineEvent::Navigation {
                            event: NavigationEvent::Finished { .. },
                            ..
                        }) => return,
                        Ok(_) => continue,
                        Err(e) => panic!("event stream closed: {e}"),
                    }
                }
            })
            .await
            .expect("timed out waiting for the load to finish");
        }
        let no_cache = |head: &str| head.contains("cache-control: no-cache") && head.contains("pragma: no-cache");
        // Either directive alone already bypasses a cache on the way.
        let any_no_cache = |head: &str| head.contains("cache-control: no-cache") || head.contains("pragma: no-cache");

        tab.navigate(format!("http://127.0.0.1:{port}/page"))
            .await
            .expect("navigate");
        // The server records a request before it answers, so by `Finished` it is queued.
        finished(&mut events).await;
        assert!(!any_no_cache(&heads.try_recv().unwrap()), "a first load is a plain one");

        tab.send(TabCommand::Reload { ignore_cache: true })
            .await
            .expect("reload");
        finished(&mut events).await;
        let head = heads.try_recv().expect("the hard reload was answered from the cache");
        assert!(no_cache(&head), "hard reload without no-cache:\n{head}");
        assert!(!head.contains("if-none-match"), "hard reload sent a validator:\n{head}");

        tab.send(TabCommand::Reload { ignore_cache: false })
            .await
            .expect("reload");
        finished(&mut events).await;
        let head = heads.try_recv().expect("the plain reload was answered from the cache");
        assert!(!any_no_cache(&head), "a plain reload asked for no-cache:\n{head}");
        assert!(
            head.contains("if-none-match: \"v1\""),
            "plain reload without a validator:\n{head}"
        );
    }

    /// Two tabs show the same page each under its own media: one as printed in the dark
    /// scheme, one on the screen in the light one. A tab whose overrides change on a page it
    /// shows styles that page again.
    #[tokio::test]
    async fn two_tabs_style_the_same_page_each_under_its_own_media() {
        use crate::events::{HitTestToken, TabCommand};
        use crate::tab::{ColorScheme, MediaOverrides, MediaType};
        use gosub_config::settings::Setting;

        // Two rows, each showing one of two links: the hit test says which one is shown.
        let page = r#"<html><head><style>
                body { margin: 0 } a { display: block; height: 40px }
                #print, #dark { display: none }
                @media print { #screen { display: none } #print { display: block } }
                @media (prefers-color-scheme: dark) { #light { display: none } #dark { display: block } }
            </style></head><body>
                <div><a id="screen" href="/screen">s</a><a id="print" href="/print">p</a></div>
                <div><a id="light" href="/light">l</a><a id="dark" href="/dark">d</a></div>
            </body></html>"#;
        let base = "http://media.test/";
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let plain = drawing_tab(&mut zone).await;
        let emulated = drawing_tab(&mut zone).await;
        emulated
            .send(TabCommand::SetMediaOverrides {
                overrides: MediaOverrides {
                    media_type: Some(MediaType::Print),
                    color_scheme: Some(ColorScheme::Dark),
                    ..MediaOverrides::default()
                },
            })
            .await
            .expect("overrides");
        for tab in [&plain, &emulated] {
            tab.send(TabCommand::LoadHtml {
                html: page.into(),
                base_url: base.into(),
            })
            .await
            .expect("load");
            assert_eq!(finished_url(&mut events).await, base);
        }

        // The links shown in both rows, asked until they are `want`: the tab styles on its
        // next frame.
        let mut token = 0;
        let mut rows = async |tab: &crate::tab::TabHandle, want: [&str; 2]| {
            let mut seen = Vec::new();
            for _ in 0..50 {
                seen.clear();
                for y in [20.0, 60.0] {
                    token += 1;
                    tab.send(TabCommand::QueryHitTest {
                        x: 5.0,
                        y,
                        token: HitTestToken(token),
                    })
                    .await
                    .expect("hit test");
                    let link = tokio::time::timeout(Duration::from_secs(5), async {
                        loop {
                            if let Ok(EngineEvent::HitTestResult { tab_id, token: t, hit }) = events.recv().await {
                                if tab_id == tab.tab_id && t == HitTestToken(token) {
                                    return hit.link_url;
                                }
                            }
                        }
                    })
                    .await
                    .expect("no HitTestResult");
                    seen.push(link.unwrap_or_default());
                }
                if seen == want.map(|path| format!("{base}{path}")) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("expected {want:?}, the rows show {seen:?}");
        };
        rows(&plain, ["screen", "light"]).await;
        rows(&emulated, ["print", "dark"]).await;

        plain
            .send(TabCommand::SetMediaOverrides {
                overrides: MediaOverrides {
                    color_scheme: Some(ColorScheme::Dark),
                    ..MediaOverrides::default()
                },
            })
            .await
            .expect("overrides");
        emulated
            .send(TabCommand::SetMediaOverrides {
                overrides: MediaOverrides::default(),
            })
            .await
            .expect("cleared");
        rows(&plain, ["screen", "dark"]).await;
        rows(&emulated, ["screen", "light"]).await;

        // The user's own setting is followed by the page that is shown, where no override is.
        for scheme in ["dark", "light"] {
            engine
                .settings()
                .set("renderer.prefers_color_scheme", Setting::String(scheme.into()))
                .expect("the setting is known");
            rows(&emulated, ["screen", scheme]).await;
            rows(&plain, ["screen", "dark"]).await;
        }
        engine.shutdown().await.expect("shutdown");
    }

    /// Two tabs show the same page each at the device pixel ratio it sees: one the host's, one
    /// emulated. A new ratio, or none, styles a page a tab shows again.
    #[tokio::test]
    async fn two_tabs_see_the_same_page_each_at_its_own_ratio() {
        use crate::events::{HitTestToken, TabCommand};

        // Tests elsewhere in this binary set the host ratio to 1 or 2 for a moment; 3 is no
        // host's here. The hit test says which link is shown.
        let page = r#"<html><head><style>
                body { margin: 0 } a { display: block; height: 40px } #hi { display: none }
                @media (min-resolution: 3dppx) { #lo { display: none } #hi { display: block } }
            </style></head><body><a id="lo" href="/lo">l</a><a id="hi" href="/hi">h</a></body></html>"#;
        let base = "http://dpr.test/";
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let plain = drawing_tab(&mut zone).await;
        let emulated = drawing_tab(&mut zone).await;
        emulated
            .send(TabCommand::SetDevicePixelRatio { dpr: Some(3.0) })
            .await
            .expect("ratio");
        for tab in [&plain, &emulated] {
            tab.send(TabCommand::LoadHtml {
                html: page.into(),
                base_url: base.into(),
            })
            .await
            .expect("load");
            assert_eq!(finished_url(&mut events).await, base);
        }

        // The link shown, asked until it is `want`: the tab styles on its next frame.
        let mut token = 0;
        let mut shown = async |tab: &crate::tab::TabHandle, want: &str| {
            let mut seen = None;
            for _ in 0..50 {
                token += 1;
                tab.send(TabCommand::QueryHitTest {
                    x: 5.0,
                    y: 20.0,
                    token: HitTestToken(token),
                })
                .await
                .expect("hit test");
                seen = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if let Ok(EngineEvent::HitTestResult { tab_id, token: t, hit }) = events.recv().await {
                            if tab_id == tab.tab_id && t == HitTestToken(token) {
                                return hit.link_url;
                            }
                        }
                    }
                })
                .await
                .expect("no HitTestResult");
                if seen.as_deref() == Some(format!("{base}{want}").as_str()) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("expected {want}, the tab shows {seen:?}");
        };
        shown(&plain, "lo").await;
        shown(&emulated, "hi").await;

        plain
            .send(TabCommand::SetDevicePixelRatio { dpr: Some(3.0) })
            .await
            .expect("ratio");
        emulated
            .send(TabCommand::SetDevicePixelRatio { dpr: None })
            .await
            .expect("cleared");
        shown(&plain, "hi").await;
        shown(&emulated, "lo").await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A page scrolled far down that a relayout makes shorter than the offset: the tab moves
    /// the offset onto the page, and reports it as for a scroll. Printing, a device pixel ratio
    /// and a narrower window each make the page 100px tall.
    #[tokio::test]
    async fn a_page_made_shorter_than_its_scroll_offset_scrolls_onto_it() {
        use crate::events::TabCommand;
        use crate::tab::{MediaOverrides, MediaType};

        let page = |when: &str| {
            format!(
                r#"<html><head><style>
                    body {{ margin: 0 }} #block {{ height: 5000px }}
                    @media {when} {{ #block {{ height: 100px }} }}
                </style></head><body><div id="block">block</div></body></html>"#
            )
        };
        let base = "http://scroll.test/";
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");

        // 3 is no host's ratio in this test binary.
        let cases: [(&str, TabCommand); 3] = [
            (
                "print",
                TabCommand::SetMediaOverrides {
                    overrides: MediaOverrides {
                        media_type: Some(MediaType::Print),
                        ..MediaOverrides::default()
                    },
                },
            ),
            (
                "(min-resolution: 3dppx)",
                TabCommand::SetDevicePixelRatio { dpr: Some(3.0) },
            ),
            (
                "(max-width: 500px)",
                TabCommand::SetViewport {
                    x: 0,
                    y: 0,
                    width: 400,
                    height: 600,
                },
            ),
        ];
        for (when, relayout) in cases {
            let tab = drawing_tab(&mut zone).await;
            tab.send(TabCommand::LoadHtml {
                html: page(when),
                base_url: base.into(),
            })
            .await
            .expect("load");
            assert_eq!(finished_url(&mut events).await, base);
            tab.set_scroll(0, 3000).await.expect("scroll");
            assert_eq!(current_scroll_becomes(&tab, (0, 3000)).await, (0, 3000), "{when}");
            tab.send(relayout).await.expect("relayout");
            assert_eq!(current_scroll_becomes(&tab, (0, 0)).await, (0, 0), "{when}");
        }
        engine.shutdown().await.expect("shutdown");
    }

    /// With its cache disabled a tab asks the server for the page and its stylesheet each
    /// time, fresh copies or not, without validators, and a plain reload does too. What it
    /// fetched is stored: a page first loaded with the cache disabled is answered from the
    /// cache for another tab of the zone, and for the same tab once the cache is enabled again.
    #[tokio::test]
    async fn a_tab_with_its_cache_disabled_asks_the_server_for_everything() {
        use crate::events::TabCommand;
        use cow_utils::CowUtils;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let heads: Arc<parking_lot::Mutex<Vec<(String, String)>>> = Arc::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::clone(&heads);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&buf).cow_to_ascii_lowercase().into_owned();
                    let path = head.split_whitespace().nth(1).unwrap_or_default().to_string();
                    let (content_type, body) = match path.as_str() {
                        "/page" => (
                            "text/html",
                            "<html><head><link rel=\"stylesheet\" href=\"/s.css\"></head><body>page</body></html>",
                        ),
                        "/s.css" => ("text/css", "body { color: green }"),
                        "/cold" => ("text/html", "<html><body>cold</body></html>"),
                        _ => ("text/plain", ""),
                    };
                    log.lock().push((path, head));
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nCache-Control: max-age=3600\r\n\
                         ETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        let asked = |path: &str| heads.lock().iter().filter(|(p, _)| p == path).count();
        let last_head = |path: &str| {
            heads
                .lock()
                .iter()
                .rev()
                .find(|(p, _)| p == path)
                .map(|(_, head)| head.clone())
                .unwrap_or_default()
        };
        // Until the server has seen both `want` times, or a while has passed: a stylesheet may
        // arrive after its page has finished.
        let settle = async |want: usize| {
            for _ in 0..40 {
                if asked("/page") >= want && asked("/s.css") >= want {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            (asked("/page"), asked("/s.css"))
        };

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        let page = format!("http://127.0.0.1:{port}/page");

        tab.navigate(page.clone()).await.expect("navigate");
        finished_url(&mut events).await;
        assert_eq!(settle(1).await, (1, 1), "the first load");
        tab.navigate(page.clone()).await.expect("navigate");
        finished_url(&mut events).await;
        assert_eq!(
            settle(2).await,
            (1, 1),
            "a fresh page and stylesheet come from the cache"
        );

        tab.send(TabCommand::SetCacheDisabled { disabled: true })
            .await
            .expect("disable cache");
        tab.navigate(page.clone()).await.expect("navigate");
        finished_url(&mut events).await;
        assert_eq!(
            settle(2).await,
            (2, 2),
            "the cache answered a tab with its cache disabled"
        );
        for path in ["/page", "/s.css"] {
            let head = last_head(path);
            assert!(
                head.contains("cache-control: no-cache") && head.contains("pragma: no-cache"),
                "{path} without no-cache:\n{head}"
            );
            assert!(!head.contains("if-none-match"), "{path} sent a validator:\n{head}");
        }

        tab.send(TabCommand::Reload { ignore_cache: false })
            .await
            .expect("reload");
        finished_url(&mut events).await;
        assert_eq!(settle(3).await, (3, 3), "a reload with the cache disabled");
        let head = last_head("/page");
        assert!(!head.contains("if-none-match"), "a reload revalidated:\n{head}");

        // Not in the cache before: only a store made with the cache disabled can answer it later.
        let cold = format!("http://127.0.0.1:{port}/cold");
        tab.navigate(cold.clone()).await.expect("navigate");
        finished_url(&mut events).await;
        assert_eq!(asked("/cold"), 1, "the first load of /cold");

        // The cache is the zone's; the toggle is the tab's.
        let other = zone.tab_builder().create().await.expect("tab");
        other.navigate(page.clone()).await.expect("navigate");
        finished_url(&mut events).await;
        assert_eq!(settle(4).await, (3, 3), "another tab of the zone skipped the cache");
        other.navigate(cold.clone()).await.expect("navigate");
        finished_url(&mut events).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            asked("/cold"),
            1,
            "a page loaded with the cache disabled was not stored"
        );

        tab.send(TabCommand::SetCacheDisabled { disabled: false })
            .await
            .expect("enable cache");
        tab.navigate(page.clone()).await.expect("navigate");
        finished_url(&mut events).await;
        assert_eq!(settle(4).await, (3, 3), "the cache was not used again once enabled");
        tab.navigate(cold.clone()).await.expect("navigate");
        finished_url(&mut events).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(asked("/cold"), 1, "the cache was not used again once enabled");
        engine.shutdown().await.expect("shutdown");
    }

    /// Session history end to end: two navigations push two entries, GoBack moves the cursor
    /// (announced immediately via HistoryChanged) and refetches the first page, GoForward
    /// returns to the second. Verifies the tree from the embedder's point of view only.
    /// Downloads end to end: navigating to binary content emits a DownloadRequested offer
    /// (with the Content-Disposition filename) and cancels the navigation; StartDownload
    /// streams the bytes to the chosen path and reports progress and completion.
    #[tokio::test]
    async fn navigation_download_offer_and_save() {
        use crate::events::{DownloadId, TabCommand};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 700 KiB of deterministic bytes: enough for several progress reports.
        let payload: Vec<u8> = (0..700 * 1024).map(|i| (i % 251) as u8).collect();
        let payload_srv = payload.clone();

        // Lets the test prove that accepting an offer does not re-request the URL.
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = hits.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let payload = payload_srv.clone();
                let hits_srv = hits_srv.clone();
                tokio::spawn(async move {
                    hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    // The page save-link-as is used from; everything else is the binary.
                    if buf[..n].starts_with(b"GET /page ") {
                        let page = "<html><body><a href=\"/data/other.bin\">other</a></body></html>";
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n",
                            page.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(page.as_bytes()).await;
                        return;
                    }
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                         Content-Disposition: attachment; filename=\"pretty.bin\"\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&payload).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        // Navigating to the binary produces an offer, not an error page.
        tab.navigate(format!("http://127.0.0.1:{port}/data/raw.bin"))
            .await
            .expect("navigate");
        let offer = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match event_rx.recv().await {
                    Ok(EngineEvent::DownloadRequested {
                        url,
                        suggested_filename,
                        total_bytes,
                        offer,
                        ..
                    }) => return (url, suggested_filename, total_bytes, offer),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for DownloadRequested");
        assert_eq!(offer.1, "pretty.bin", "Content-Disposition filename wins");
        assert_eq!(offer.2, Some(payload.len() as u64));

        // Accept the offer into a temp dir.
        let served_before_accept = hits.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(tab.pending_downloads().len(), 1, "the offer is listed while pending");
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("saved.bin");
        tab.send(TabCommand::StartDownload {
            id: DownloadId(7),
            url: offer.0.to_string(),
            target_path: target.clone(),
            offer: Some(offer.3),
        })
        .await
        .expect("start download");

        let (progress_seen, received) = tokio::time::timeout(Duration::from_secs(10), async {
            let mut progress_seen = false;
            loop {
                match event_rx.recv().await {
                    Ok(EngineEvent::DownloadProgress { id: DownloadId(7), .. }) => progress_seen = true,
                    Ok(EngineEvent::DownloadFinished {
                        id: DownloadId(7),
                        received_bytes,
                        path,
                        ..
                    }) => {
                        assert_eq!(path, target);
                        return (progress_seen, received_bytes);
                    }
                    Ok(EngineEvent::DownloadFailed { error, .. }) => panic!("download failed: {error}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for DownloadFinished");
        // The offer came at the headers; the accepted download reports its body as it lands.
        assert!(progress_seen, "expected DownloadProgress for the accepted offer");
        assert_eq!(received, payload.len() as u64);
        assert_eq!(std::fs::read(&target).unwrap(), payload, "file content must match");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            served_before_accept,
            "accepting a download offer must not re-fetch the URL"
        );

        // Save-link-as has no spooled body, so that path still fetches - and still reports
        // progress while it streams. From a page, as the context menu offers it: a tab
        // showing nothing has no document to judge a private-network load by, and is
        // refused one.
        assert!(tab.pending_downloads().is_empty(), "accepting consumes the offer");
        tab.navigate(format!("http://127.0.0.1:{port}/page"))
            .await
            .expect("navigate to the page");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match event_rx.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: crate::events::NavigationEvent::Finished { .. },
                        ..
                    }) => return,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for the page");
        let direct = dir.path().join("direct.bin");
        tab.send(TabCommand::StartDownload {
            id: DownloadId(9),
            url: format!("http://127.0.0.1:{port}/data/other.bin"),
            target_path: direct.clone(),
            offer: None,
        })
        .await
        .expect("start save-link-as");
        let direct_progress = tokio::time::timeout(Duration::from_secs(10), async {
            let mut progress_seen = false;
            loop {
                match event_rx.recv().await {
                    Ok(EngineEvent::DownloadProgress { id: DownloadId(9), .. }) => progress_seen = true,
                    Ok(EngineEvent::DownloadFinished { id: DownloadId(9), .. }) => return progress_seen,
                    Ok(EngineEvent::DownloadFailed {
                        id: DownloadId(9),
                        error,
                        ..
                    }) => {
                        panic!("save-link-as failed: {error}")
                    }
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for save-link-as to finish");
        assert!(direct_progress, "a fetched download still reports progress");
        assert_eq!(std::fs::read(&direct).unwrap(), payload);
        assert!(
            hits.load(std::sync::atomic::Ordering::SeqCst) > served_before_accept,
            "save-link-as must actually fetch"
        );

        // The failed-fetch path reports too (connection refused port).
        tab.send(TabCommand::StartDownload {
            id: DownloadId(8),
            url: "http://127.0.0.1:9/off".into(),
            target_path: dir.path().join("nope.bin"),
            offer: None,
        })
        .await
        .expect("start failing download");
        let failed = wait_for(&mut event_rx, |ev| {
            matches!(ev, EngineEvent::DownloadFailed { id: DownloadId(8), .. })
        })
        .await;
        assert!(failed, "expected DownloadFailed for unreachable server");

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// Committed http navigations are recorded into the zone's places store (visited
    /// history), with the page title; internal pages are not.
    #[tokio::test]
    async fn visits_are_recorded_in_places() {
        use crate::places::{MemoryPlaces, Places};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let body = "<html><title>A Page</title><body>hi</body></html>";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });

        let places = Arc::new(MemoryPlaces::new());
        let mut engine = engine_with_max_zones(1);
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone_services = services();
        zone_services.places = Some(places.clone());
        let mut zone = engine.zone_builder().services(zone_services).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        let url = format!("http://127.0.0.1:{port}/page");
        tab.navigate(url.clone()).await.expect("navigate");
        let finished = wait_for(&mut event_rx, |ev| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: crate::events::NavigationEvent::Finished { .. },
                    ..
                }
            )
        })
        .await;
        assert!(finished);
        let visited = places.query_visited("", 10);
        assert_eq!(visited.len(), 1);
        assert_eq!(visited[0].url, url);
        assert_eq!(visited[0].title, "A Page");

        // Internal pages leave no trace.
        tab.navigate("gosub://version").await.expect("navigate internal");
        let finished = wait_for(&mut event_rx, |ev| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: crate::events::NavigationEvent::Finished { url, .. },
                    ..
                } if url.scheme() == "gosub"
            )
        })
        .await;
        assert!(finished);
        assert_eq!(places.query_visited("", 10).len(), 1);

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// The threads noted under `names` (`script::test_gate::note_thread`), once all are.
    async fn noted_threads(names: &[&str]) -> Vec<crate::engine::script::test_gate::Noted> {
        use crate::engine::script::test_gate;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let noted: Option<Vec<_>> = names.iter().map(|name| test_gate::thread_of(name)).collect();
                if let Some(noted) = noted {
                    return noted;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("not all of {names:?} were noted"))
    }

    /// A document parsed here is held after the parse by the thread that parsed it, and a
    /// script sent to the page later runs there too: one thread, the document's script thread,
    /// not the tab worker's. The next document gets a thread of its own.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_document_is_held_and_scripted_on_the_thread_that_parsed_it() {
        use crate::events::TabCommand;

        let (mut engine, mut events, tab) = script_tab(true).await;
        load_html(
            &tab,
            &mut events,
            "<script>console.log('thread:held-parse')</script><p>x</p>",
        )
        .await;
        tab.send(TabCommand::ExecuteScript {
            source: "console.log('thread:held-script')".into(),
        })
        .await
        .expect("script");
        tab.send(TabCommand::NoteThreadsForTest {
            document: "held-document",
            script: "held-tab-script",
        })
        .await
        .expect("note");
        let noted = noted_threads(&["held-parse", "held-script", "held-document", "held-tab-script"]).await;
        assert!(noted.iter().all(|thread| thread == &noted[0]), "{noted:?}");
        assert_eq!(noted[0].1.as_deref(), Some("gosub-script"));

        load_html(
            &tab,
            &mut events,
            "<script>console.log('thread:held-parse-next')</script>",
        )
        .await;
        tab.send(TabCommand::NoteThreadsForTest {
            document: "held-document-next",
            script: "held-tab-script-next",
        })
        .await
        .expect("note");
        let next = noted_threads(&["held-parse-next", "held-document-next", "held-tab-script-next"]).await;
        assert!(next.iter().all(|thread| thread == &next[0]), "{next:?}");
        assert_ne!(next[0].0, noted[0].0, "a thread of its own");

        engine.shutdown().await.expect("shutdown");
    }

    /// A page whose parse runs no script lives on a thread of its own all the same, the tab's
    /// script thread for it, and the next document on another. When the tab may run scripts
    /// (a `js` build, JavaScript on in the zone), the first one sent to the page runs on that
    /// thread too instead of starting one; otherwise it runs nowhere.
    async fn document_without_scripts_threads(javascript_enabled: bool, prefix: &str) {
        use crate::engine::script::test_gate;
        use crate::events::TabCommand;

        let name = |what: &str| -> &'static str { format!("{prefix}-{what}").leak() };
        let (mut engine, mut events, tab) = script_tab(javascript_enabled).await;
        load_html(&tab, &mut events, "<p>x</p>").await;
        let script = name("script");
        script_answer(&tab, &mut events, &format!("console.log('thread:{script}')")).await;
        tab.send(TabCommand::NoteThreadsForTest {
            document: name("document"),
            script: name("tab-script"),
        })
        .await
        .expect("note");
        let noted = noted_threads(&[name("document"), name("tab-script")]).await;
        assert_eq!(noted[0], noted[1]);
        assert_eq!(noted[0].1.as_deref(), Some("gosub-script"));
        if cfg!(feature = "js") && javascript_enabled {
            assert_eq!(test_gate::thread_of(script).as_ref(), Some(&noted[0]));
        } else {
            assert_eq!(test_gate::thread_of(script), None);
        }

        load_html(&tab, &mut events, "<p>y</p>").await;
        tab.send(TabCommand::NoteThreadsForTest {
            document: name("document-next"),
            script: name("tab-script-next"),
        })
        .await
        .expect("note");
        let next = noted_threads(&[name("document-next"), name("tab-script-next")]).await;
        assert_eq!(next[0], next[1]);
        assert_ne!(next[0].0, noted[0].0, "a thread of its own");

        engine.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn a_document_without_scripts_keeps_its_thread_for_a_later_script() {
        document_without_scripts_threads(true, "own").await;
    }

    #[tokio::test]
    async fn a_document_in_a_zone_without_javascript_lives_on_its_own_thread() {
        document_without_scripts_threads(false, "own-off").await;
    }

    /// The document of a page parsed here lives on its own thread once the page has loaded, and
    /// a call into it that panics there ends the tab as a panic of the worker does: TabCrashed
    /// with what it said, the tab's identity dropped, its handle closed.
    #[tokio::test]
    async fn a_document_thread_that_panics_crashes_the_tab() {
        use crate::events::TabCommand;

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        let tab_id = tab.tab_id;
        load_html(&tab, &mut events, "<p>x</p>").await;

        tab.send(TabCommand::CrashDocumentForTest)
            .await
            .expect("send crash command");

        let error = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::TabCrashed {
                        tab_id: crashed, error, ..
                    }) if crashed == tab_id => return error,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for TabCrashed");
        assert_eq!(error, "deliberate document crash on gosub-script");
        assert!(engine.context.tab_identities.get(tab_id).is_none());
        assert!(tab.send(TabCommand::Reload { ignore_cache: false }).await.is_err());

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A document thread that ends outside a call into the document (a script that panics
    /// there), with nothing asked of it, ends the tab too.
    #[tokio::test]
    async fn a_document_thread_that_ends_with_nothing_asked_crashes_the_tab() {
        use crate::events::TabCommand;

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        let tab_id = tab.tab_id;
        load_html(&tab, &mut events, "<p>x</p>").await;

        tab.send(TabCommand::EndDocumentThreadForTest).await.expect("send");

        let error = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::TabCrashed {
                        tab_id: crashed, error, ..
                    }) if crashed == tab_id => return error,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for TabCrashed");
        assert_eq!(error, "the document thread ended");
        assert!(tab.send(TabCommand::Reload { ignore_cache: false }).await.is_err());

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A scroll the frame drawn allows, past the end of the page a render already posted to the
    /// busy document thread makes: the tab worker ends where the document half put the page,
    /// so the offset it saves, and the next scroll it starts from, are the page's.
    #[tokio::test]
    async fn a_scroll_the_document_thread_clamps_moves_the_tab_worker_too() {
        use crate::engine::script::test_gate;
        use crate::events::TabCommand;
        const HELD: &str = "clamped-scroll";
        let _open = test_gate::OpenOnDrop(HELD);
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        let screen = |width| TabCommand::SetViewport {
            x: 0,
            y: 0,
            width,
            height: 600,
        };
        tab.send(screen(300)).await.expect("viewport");
        load_html(&tab, &mut events, &"word ".repeat(3000)).await;
        assert!(redrawn(&mut events, tab.tab_id).await);
        worker_caught_up(&tab, engine.subscribe_events()).await;

        // Wider, so shorter. The new screen goes to the thread behind a first hold and a second
        // hold goes behind it: once the screen is answered the render it asks for is posted
        // behind the second, and the scroll after the render, which the frame drawn at 300
        // still has room for.
        const RENDER: &str = "clamped-scroll-render";
        let _render = test_gate::OpenOnDrop(RENDER);
        hold_document_thread(&tab, HELD).await;
        tab.send(screen(1600)).await.expect("viewport");
        tokio::time::sleep(Duration::from_millis(200)).await;
        tab.send(TabCommand::HoldDocumentThreadForTest(RENDER))
            .await
            .expect("hold");
        worker_caught_up(&tab, engine.subscribe_events()).await;
        test_gate::open(HELD);
        tokio::time::timeout(Duration::from_secs(10), async {
            while test_gate::waiting(RENDER) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the document thread did not reach the second hold");
        tokio::time::sleep(Duration::from_millis(200)).await;
        tab.send(TabCommand::SetScroll { x: 0, y: 1800 }).await.expect("scroll");
        worker_caught_up(&tab, engine.subscribe_events()).await;
        test_gate::open(RENDER);

        // everything posted before this has run and been answered once the thread waits here
        const DRAINED: &str = "clamped-scroll-drained";
        let _drained = test_gate::OpenOnDrop(DRAINED);
        hold_document_thread(&tab, DRAINED).await;
        test_gate::open(DRAINED);
        worker_caught_up(&tab, engine.subscribe_events()).await;

        // leaving the page saves where the tab worker has it
        load_html(&tab, &mut events, "<p>next</p>").await;
        let saved = tab
            .history()
            .entry(crate::tab::history::HistoryEntryId(0))
            .map(|e| e.scroll)
            .expect("the first entry");
        assert!(saved.1 > 0 && saved.1 < 1800, "{saved:?}");

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A fragment navigation on a page whose document is on its thread scrolls to the target in
    /// the frame the thread handed over.
    #[tokio::test]
    async fn a_fragment_navigation_scrolls_to_the_target_in_the_frame_of_the_document_thread() {
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        load_html(
            &tab,
            &mut events,
            r#"<div style="height:1000px"></div><h2 id="t" style="margin:0">x</h2><div style="height:3000px"></div>"#,
        )
        .await;
        // laid out: a target is found in the layout
        assert!(wait_for(&mut events, |ev| matches!(ev, EngineEvent::Redraw { .. })).await);

        tab.navigate("https://example.test/#t").await.expect("navigate");
        assert!(finished_url(&mut events).await.ends_with("#t"));
        assert_eq!(current_scroll_becomes(&tab, (0, 1008)).await, (0, 1008));

        // a page loaded with a fragment: scrolled once it is laid out
        let tab = drawing_tab(&mut zone).await;
        tab.send(crate::events::TabCommand::LoadHtml {
            html: r#"<div style="height:1000px"></div><h2 id="t" style="margin:0">x</h2><div style="height:3000px"></div>"#
                .to_owned(),
            base_url: "https://example.test/#t".into(),
        })
        .await
        .expect("load");
        assert!(finished_url(&mut events).await.ends_with("#t"));
        assert_eq!(current_scroll_becomes(&tab, (0, 1008)).await, (0, 1008));

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A fragment navigation waiting for the busy document thread is made before a command of
    /// the user's that comes after it reads the URL or history, as it was made before it with
    /// the document here.
    #[tokio::test]
    async fn a_waiting_fragment_navigation_is_made_before_the_next_command() {
        use crate::engine::script::test_gate;
        use crate::events::TabCommand;
        use crate::tab::history::HistoryEntryId;
        let (port, _) = history_site().await;
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let page = format!("http://127.0.0.1:{port}/page");
        let cases = [
            (
                "reload",
                TabCommand::Reload { ignore_cache: false },
                vec!["/page", "/page#t"],
                1,
            ),
            (
                "own-url",
                TabCommand::Navigate { url: page.clone() },
                vec!["/page", "/page#t", "/page"],
                2,
            ),
            ("back", TabCommand::GoBack, vec!["/page", "/page#t"], 0),
            (
                "jump",
                TabCommand::GoToHistoryEntry {
                    entry: HistoryEntryId(0),
                },
                vec!["/page", "/page#t"],
                0,
            ),
            (
                "load-html",
                TabCommand::LoadHtml {
                    html: "<p>x</p>".to_owned(),
                    base_url: format!("http://127.0.0.1:{port}/local"),
                },
                vec!["/page", "/page#t", "/local"],
                2,
            ),
            (
                "other-page",
                TabCommand::Navigate {
                    url: format!("http://127.0.0.1:{port}/next"),
                },
                vec!["/page", "/page#t", "/next"],
                2,
            ),
        ];
        for (name, command, want, current) in cases {
            let gate: &'static str = format!("waiting-fragment-{name}").leak();
            let _open = test_gate::OpenOnDrop(gate);
            let tab = drawing_tab(&mut zone).await;
            tab.send(TabCommand::LoadHtml {
                html: r#"<div style="height:1000px"></div><h2 id="t" style="margin:0">x</h2><div style="height:3000px"></div>"#
                    .to_owned(),
                base_url: page.clone(),
            })
            .await
            .expect("load");
            assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("/page"));
            assert!(redrawn(&mut events, tab.tab_id).await);
            hold_document_thread(&tab, gate).await;
            tab.navigate(format!("{page}#t")).await.expect("navigate");
            tab.send(command).await.expect("command");
            assert!(
                finished_url_of(&mut events, tab.tab_id).await.ends_with("/page#t"),
                "{name}"
            );
            finished_url_of(&mut events, tab.tab_id).await;
            test_gate::open(gate);
            worker_caught_up(&tab, engine.subscribe_events()).await;
            let history = tab.history().snapshot();
            let paths: Vec<String> = history
                .entries
                .iter()
                .map(|e| {
                    format!(
                        "{}{}",
                        e.url.path(),
                        e.url.fragment().map(|f| format!("#{f}")).unwrap_or_default()
                    )
                })
                .collect();
            assert_eq!(paths, want, "{name}");
            assert_eq!(history.current, Some(HistoryEntryId(current)), "{name}");
            // made with its scroll: a command is not a scroll of the user's
            assert_eq!(
                tab.history().entry(HistoryEntryId(1)).map(|e| e.scroll),
                Some((0, 1008)),
                "{name}"
            );
        }

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// Hold the tab's document thread at `gate` until the test opens it.
    async fn hold_document_thread(tab: &crate::tab::TabHandle, gate: &'static str) {
        use crate::engine::script::test_gate;
        tab.send(crate::events::TabCommand::HoldDocumentThreadForTest(gate))
            .await
            .expect("hold");
        tokio::time::timeout(Duration::from_secs(10), async {
            while test_gate::waiting(gate) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the document thread did not reach the gate");
    }

    /// The scroll ends at `want` once the document thread has answered all that was asked of
    /// it, and stays there.
    async fn scroll_settles_at(tab: &crate::tab::TabHandle, want: (i32, i32), drained: &'static str) {
        use crate::engine::script::test_gate;
        // everything posted before this has run on the thread once it waits here
        let _open = test_gate::OpenOnDrop(drained);
        hold_document_thread(tab, drained).await;
        test_gate::open(drained);
        assert_eq!(current_scroll_becomes(tab, want).await, want);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(tab.history().current_entry().map(|e| e.scroll), Some(want));
    }

    /// Wait until the tab worker has handled the commands sent before this. `events` is a
    /// receiver of its own, so no event the test waits for is taken here.
    async fn worker_caught_up(tab: &crate::tab::TabHandle, mut events: broadcast::Receiver<EngineEvent>) {
        let token = crate::events::HitTestToken(509);
        tab.send(crate::events::TabCommand::QueryHitTest { x: 0.0, y: 0.0, token })
            .await
            .expect("hit test");
        assert!(
            wait_for(
                &mut events,
                |ev| matches!(ev, EngineEvent::HitTestResult { token: t, .. } if *t == token)
            )
            .await
        );
    }

    async fn key(tab: &crate::tab::TabHandle, key: &str) {
        tab.send(crate::events::TabCommand::KeyDown {
            key: key.into(),
            code: key.into(),
            modifiers: crate::events::Modifiers::empty(),
        })
        .await
        .expect("key");
    }

    /// With the document thread busy, a fragment navigation is made among what the thread
    /// answers (a key's scroll, a wheel a textarea turns back, a link followed by the keyboard)
    /// in the order they were asked for, as with the document here: its URL, history entry and
    /// scroll alike; its target is found in the frame the thread handed over. A wheel's
    /// animation does not hold it up. A scroll the user makes at the tab before then (a wheel
    /// that moves the page, a set scroll) makes it at once without its scroll; back makes it at
    /// once and then goes back.
    #[tokio::test]
    async fn a_fragment_navigation_with_the_document_thread_busy_lands_in_order() {
        use crate::engine::script::test_gate;
        use crate::events::TabCommand;
        const PAGE: &str =
            r#"<div style="height:1000px"></div><h2 id="t" style="margin:0">x</h2><div style="height:3000px"></div>"#;
        // the target 106 px lower
        const WITH_TEXTAREA: &str = r#"<textarea style="display:block;width:300px;height:100px;margin:0">a</textarea><div style="height:1000px"></div><h2 id="t" style="margin:0">x</h2><div style="height:3000px"></div>"#;
        // the target 20 px lower, and a second one, `u`; Tab focuses the link
        const WITH_LINK: &str = r##"<a href="#t" style="display:block;height:20px;margin:0">go</a><div style="height:1000px"></div><h2 id="t" style="margin:0;height:33px">x</h2><div style="height:1000px"></div><h2 id="u" style="margin:0;height:33px">y</h2><div style="height:3000px"></div>"##;
        let wheel = TabCommand::MouseScroll {
            delta_x: 0.0,
            delta_y: 120.0,
            precise: false,
        };
        let precise_wheel = TabCommand::MouseScroll {
            delta_x: 0.0,
            delta_y: 120.0,
            precise: true,
        };
        let (port, _) = history_site().await;
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let mut tab_with = async |html: &str, events: &mut broadcast::Receiver<EngineEvent>| {
            let tab = drawing_tab(&mut zone).await;
            tab.send(TabCommand::LoadHtml {
                html: html.to_owned(),
                base_url: "https://example.test/".into(),
            })
            .await
            .expect("load");
            finished_url_of(events, tab.tab_id).await;
            assert!(redrawn(events, tab.tab_id).await);
            tab
        };

        // a wheel animating, then the fragment
        const ANIMATING: &str = "busy-fragment-animating";
        let _open = test_gate::OpenOnDrop(ANIMATING);
        let tab = tab_with(PAGE, &mut events).await;
        tab.send(wheel.clone()).await.expect("wheel");
        hold_document_thread(&tab, ANIMATING).await;
        tab.navigate("https://example.test/#t").await.expect("navigate");
        worker_caught_up(&tab, engine.subscribe_events()).await;
        test_gate::open(ANIMATING);
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("#t"));
        scroll_settles_at(&tab, (0, 1008), "busy-fragment-animating-drained").await;

        // a key, then the fragment: the key's scroll comes first, and the address bar waits
        const KEY: &str = "busy-fragment-key";
        let _open = test_gate::OpenOnDrop(KEY);
        let tab = tab_with(PAGE, &mut events).await;
        hold_document_thread(&tab, KEY).await;
        key(&tab, "PageDown").await;
        tab.navigate("https://example.test/#t").await.expect("navigate");
        worker_caught_up(&tab, engine.subscribe_events()).await;
        assert_eq!(
            tab.history().current_entry().map(|e| e.url.to_string()),
            Some("https://example.test/".to_owned())
        );
        test_gate::open(KEY);
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("#t"));
        scroll_settles_at(&tab, (0, 1008), "busy-fragment-key-drained").await;

        // a wheel over a textarea that turns it back, then the fragment
        const TURNED_BACK: &str = "busy-fragment-turned-back";
        let _open = test_gate::OpenOnDrop(TURNED_BACK);
        let tab = tab_with(WITH_TEXTAREA, &mut events).await;
        tab.send(TabCommand::MouseMove { x: 50.0, y: 50.0 })
            .await
            .expect("move");
        hold_document_thread(&tab, TURNED_BACK).await;
        tab.send(wheel.clone()).await.expect("wheel");
        tab.navigate("https://example.test/#t").await.expect("navigate");
        worker_caught_up(&tab, engine.subscribe_events()).await;
        test_gate::open(TURNED_BACK);
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("#t"));
        scroll_settles_at(&tab, (0, 1114), "busy-fragment-turned-back-drained").await;

        // the fragment, then a wheel the page scrolls by at the command: the navigation is made
        // then without its scroll (here the wheel would go on from the target, to 1128)
        const WHEEL_AFTER: &str = "busy-fragment-wheel-after";
        let _open = test_gate::OpenOnDrop(WHEEL_AFTER);
        let tab = tab_with(PAGE, &mut events).await;
        hold_document_thread(&tab, WHEEL_AFTER).await;
        tab.navigate("https://example.test/#t").await.expect("navigate");
        tab.send(wheel).await.expect("wheel");
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("#t"));
        test_gate::open(WHEEL_AFTER);
        scroll_settles_at(&tab, (0, 120), "busy-fragment-wheel-after-drained").await;

        // the same with a wheel that moves nothing (up at the top): not a scroll, the fragment
        // waits and lands (here the wheel would go on from the target, to 888)
        const STILL_WHEEL_AFTER: &str = "busy-fragment-still-wheel-after";
        let _open = test_gate::OpenOnDrop(STILL_WHEEL_AFTER);
        let tab = tab_with(PAGE, &mut events).await;
        hold_document_thread(&tab, STILL_WHEEL_AFTER).await;
        tab.navigate("https://example.test/#t").await.expect("navigate");
        tab.send(TabCommand::MouseScroll {
            delta_x: 0.0,
            delta_y: -120.0,
            precise: false,
        })
        .await
        .expect("wheel");
        worker_caught_up(&tab, engine.subscribe_events()).await;
        test_gate::open(STILL_WHEEL_AFTER);
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("#t"));
        scroll_settles_at(&tab, (0, 1008), "busy-fragment-still-wheel-after-drained").await;

        // the same, then the shell sets the scroll: where the shell put it
        const SET_AFTER: &str = "busy-fragment-set-after";
        let _open = test_gate::OpenOnDrop(SET_AFTER);
        let tab = tab_with(PAGE, &mut events).await;
        hold_document_thread(&tab, SET_AFTER).await;
        tab.navigate("https://example.test/#t").await.expect("navigate");
        tab.send(TabCommand::SetScroll { x: 0, y: 300 })
            .await
            .expect("set scroll");
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("#t"));
        test_gate::open(SET_AFTER);
        scroll_settles_at(&tab, (0, 300), "busy-fragment-set-after-drained").await;

        // a key, the fragment, then one with no target: the first one's scroll stays
        const MISS_AFTER: &str = "busy-fragment-miss-after";
        let _open = test_gate::OpenOnDrop(MISS_AFTER);
        let tab = tab_with(PAGE, &mut events).await;
        hold_document_thread(&tab, MISS_AFTER).await;
        key(&tab, "PageDown").await;
        tab.navigate("https://example.test/#t").await.expect("navigate");
        tab.navigate("https://example.test/#nope").await.expect("navigate");
        worker_caught_up(&tab, engine.subscribe_events()).await;
        test_gate::open(MISS_AFTER);
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("#t"));
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("#nope"));
        scroll_settles_at(&tab, (0, 1008), "busy-fragment-miss-after-drained").await;

        // a wheel the textarea turns back (precise, so it does not animate), the fragment, then
        // back before the fragment is made: it is made, back goes to the page's entry, the
        // wheel's scroll comes after (here the wheel scrolled first and back restores it: 120
        // all the same)
        const BACK_WAITING: &str = "busy-fragment-back-waiting";
        let _open = test_gate::OpenOnDrop(BACK_WAITING);
        let tab = tab_with(WITH_TEXTAREA, &mut events).await;
        tab.send(TabCommand::MouseMove { x: 50.0, y: 50.0 })
            .await
            .expect("move");
        hold_document_thread(&tab, BACK_WAITING).await;
        tab.send(precise_wheel.clone()).await.expect("wheel");
        tab.navigate("https://example.test/#t").await.expect("navigate");
        tab.go_back().await.expect("go back");
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("#t"));
        assert_eq!(finished_url_of(&mut events, tab.tab_id).await, "https://example.test/");
        test_gate::open(BACK_WAITING);
        scroll_settles_at(&tab, (0, 120), "busy-fragment-back-waiting-drained").await;

        // the same, back once the fragment was made: the page's entry kept the wheel's scroll
        const BACK_LANDED: &str = "busy-fragment-back-landed";
        let _open = test_gate::OpenOnDrop(BACK_LANDED);
        let tab = tab_with(WITH_TEXTAREA, &mut events).await;
        tab.send(TabCommand::MouseMove { x: 50.0, y: 50.0 })
            .await
            .expect("move");
        hold_document_thread(&tab, BACK_LANDED).await;
        tab.send(precise_wheel).await.expect("wheel");
        tab.navigate("https://example.test/#t").await.expect("navigate");
        worker_caught_up(&tab, engine.subscribe_events()).await;
        test_gate::open(BACK_LANDED);
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("#t"));
        scroll_settles_at(&tab, (0, 1114), "busy-fragment-back-landed-drained").await;
        tab.go_back().await.expect("go back");
        assert_eq!(finished_url_of(&mut events, tab.tab_id).await, "https://example.test/");
        scroll_settles_at(&tab, (0, 120), "busy-fragment-back-landed-back").await;

        // a key's scroll, then a fragment link the keyboard follows: the link lands
        const KEY_THEN_LINK: &str = "busy-fragment-key-then-link";
        let _open = test_gate::OpenOnDrop(KEY_THEN_LINK);
        let tab = tab_with(WITH_LINK, &mut events).await;
        key(&tab, "Tab").await;
        hold_document_thread(&tab, KEY_THEN_LINK).await;
        key(&tab, "PageDown").await;
        key(&tab, "Enter").await;
        worker_caught_up(&tab, engine.subscribe_events()).await;
        test_gate::open(KEY_THEN_LINK);
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("#t"));
        scroll_settles_at(&tab, (0, 1028), "busy-fragment-key-then-link-drained").await;

        // a fragment link the keyboard follows, then a key's scroll: it goes on from the target
        const LINK_THEN_KEY: &str = "busy-fragment-link-then-key";
        let _open = test_gate::OpenOnDrop(LINK_THEN_KEY);
        let tab = tab_with(WITH_LINK, &mut events).await;
        key(&tab, "Tab").await;
        hold_document_thread(&tab, LINK_THEN_KEY).await;
        key(&tab, "Enter").await;
        key(&tab, "PageDown").await;
        worker_caught_up(&tab, engine.subscribe_events()).await;
        test_gate::open(LINK_THEN_KEY);
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("#t"));
        scroll_settles_at(&tab, (0, 1588), "busy-fragment-link-then-key-drained").await;

        // a fragment link the keyboard follows, then a fragment navigation: one after the
        // other, URL, entry and offset alike
        const LINK_THEN_U: &str = "busy-fragment-link-then-u";
        let _open = test_gate::OpenOnDrop(LINK_THEN_U);
        let tab = tab_with(WITH_LINK, &mut events).await;
        key(&tab, "Tab").await;
        hold_document_thread(&tab, LINK_THEN_U).await;
        key(&tab, "Enter").await;
        tab.navigate("https://example.test/#u").await.expect("navigate");
        worker_caught_up(&tab, engine.subscribe_events()).await;
        test_gate::open(LINK_THEN_U);
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("#t"));
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("#u"));
        scroll_settles_at(&tab, (0, 2061), "busy-fragment-link-then-u-drained").await;
        tab.go_back().await.expect("go back");
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("#t"));
        scroll_settles_at(&tab, (0, 1028), "busy-fragment-link-then-u-back").await;
        tab.go_back().await.expect("go back");
        assert_eq!(finished_url_of(&mut events, tab.tab_id).await, "https://example.test/");
        scroll_settles_at(&tab, (0, 0), "busy-fragment-link-then-u-back-back").await;

        // a link to another page the keyboard follows, then a fragment navigation of the page
        // shown: made after the link, so it loads the page anew and the link's load is
        // cancelled, as here
        const LINK_THEN_FRAGMENT: &str = "busy-fragment-link-then-fragment";
        let _open = test_gate::OpenOnDrop(LINK_THEN_FRAGMENT);
        let tab = drawing_tab(&mut zone).await;
        tab.send(TabCommand::LoadHtml {
            html: format!(
                r##"<a href="http://127.0.0.1:{port}/slow" style="display:block;height:20px;margin:0">go</a><div style="height:1000px"></div><h2 id="t" style="margin:0">x</h2><div style="height:3000px"></div>"##
            ),
            base_url: format!("http://127.0.0.1:{port}/page"),
        })
        .await
        .expect("load");
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("/page"));
        assert!(redrawn(&mut events, tab.tab_id).await);
        key(&tab, "Tab").await;
        hold_document_thread(&tab, LINK_THEN_FRAGMENT).await;
        key(&tab, "Enter").await;
        tab.navigate(format!("http://127.0.0.1:{port}/page#t"))
            .await
            .expect("navigate");
        worker_caught_up(&tab, engine.subscribe_events()).await;
        test_gate::open(LINK_THEN_FRAGMENT);
        assert!(finished_url_of(&mut events, tab.tab_id).await.ends_with("/page#t"));
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert_eq!(
            tab.history().current_entry().map(|e| e.url.path().to_owned()),
            Some("/page".to_owned())
        );

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// Input goes where the document is: to its thread, after the script running there.
    /// A link the keyboard follows while a script is held is followed once the script ends.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn input_waits_for_the_script_running_on_the_document_thread() {
        use crate::engine::script::test_gate;
        use crate::events::{Modifiers, NavigationEvent, TabCommand};

        const GATE: &str = "input-waits-for-the-script-running-on-the-document-thread";
        let _release = test_gate::OpenOnDrop(GATE);
        let (mut engine, mut events, tab) = script_tab(true).await;
        engine
            .settings()
            .set_transient("scripting.max_run_ms", gosub_config::settings::Setting::UInt(600_000))
            .expect("setting");
        load_html(&tab, &mut events, r#"<a href="https://example.test/next">next</a>"#).await;
        tab.send(TabCommand::ExecuteScript {
            source: format!("console.log('gate:{GATE}')"),
        })
        .await
        .expect("script");
        tokio::time::timeout(Duration::from_secs(10), async {
            while test_gate::waiting(GATE) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the script did not start");

        for key in ["Tab", "Enter"] {
            tab.send(TabCommand::KeyDown {
                key: key.into(),
                code: key.into(),
                modifiers: Modifiers::empty(),
            })
            .await
            .expect("key");
        }
        let started = |ev: &EngineEvent| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Started { url, .. },
                    ..
                } if url.path() == "/next"
            )
        };
        let early = tokio::time::timeout(Duration::from_millis(500), wait_for(&mut events, started)).await;
        assert!(early.is_err(), "followed while the script ran");

        test_gate::open(GATE);
        assert!(wait_for(&mut events, started).await, "followed once it ended");

        engine.shutdown().await.expect("shutdown");
    }

    /// An embedder that sets a process setting to its default value has still
    /// chosen it: on a platform where the default is turned off, that choice is
    /// what keeps it on.
    #[cfg(feature = "process-isolation")]
    #[test]
    fn an_explicit_process_setting_equal_to_its_default_is_not_at_default() {
        let engine = engine_with_max_zones(1);
        let key = "security.network_process";
        assert!(engine.setting_at_default(key), "untouched: at its default");

        let default = engine.settings().get_info(key).expect("known setting").default;
        engine.settings().set(key, default).expect("set to its own default");
        assert!(!engine.setting_at_default(key), "set explicitly, even to the default");
    }

    /// Crash containment: a panicking tab worker produces a TabCrashed event (instead of
    /// dying silently), and the tab's handle then reports closed on further commands.
    #[tokio::test]
    async fn worker_panic_emits_tab_crashed() {
        use crate::events::TabCommand;

        let mut engine = engine_with_max_zones(1);
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        let tab_id = tab.tab_id;

        tab.send(TabCommand::CrashForTest).await.expect("send crash command");

        let crashed = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match event_rx.recv().await {
                    Ok(EngineEvent::TabCrashed {
                        tab_id: crashed_id,
                        error,
                        ..
                    }) => return (crashed_id, error),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for TabCrashed");
        assert_eq!(crashed.0, tab_id);
        assert!(
            crashed.1.contains("deliberate test crash"),
            "panic message: {}",
            crashed.1
        );
        // The worker's own cleanup never ran, so the watchdog drops the tab's
        // identity: a fetch the dead tab left behind gets no cookies.
        assert!(
            engine.context.tab_identities.get(tab_id).is_none(),
            "a crashed tab must not resolve to its cookie jar"
        );

        // The dead tab's handle fails cleanly rather than hanging.
        assert!(tab.send(TabCommand::Reload { ignore_cache: false }).await.is_err());

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// Pointer input on a page parsed here goes to the document half as events and comes back
    /// as effects: a click focuses a checkbox, a move over a link shows the pointer cursor and
    /// a click on it follows it.
    #[tokio::test]
    async fn pointer_focus_and_link_activation() {
        use crate::events::{MouseButton, NavigationEvent, TabCommand};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let body = "<html><title>t</title><body style=\"margin:0\">\
                        <a href=\"/target\" style=\"display:block;width:200px;height:40px\">go</a>\
                        <input type=\"checkbox\" style=\"display:block;width:40px;height:40px;margin:0\">\
                        </body></html>";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 640,
            height: 480,
        })
        .await
        .expect("viewport");
        tab.navigate(format!("http://127.0.0.1:{port}/"))
            .await
            .expect("navigate");
        assert!(
            wait_for(&mut event_rx, |ev| matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            ))
            .await
        );
        tab.send(TabCommand::ResumeDrawing { fps: 60 }).await.expect("drawing");

        // The link shows once the page is laid out: move over it until the hover says so.
        let hovered = tokio::time::timeout(Duration::from_secs(10), async {
            for step in 0u8.. {
                // a point that moves, so each move is tested again
                let x = 20.0 + f32::from(step % 2);
                tab.send(TabCommand::MouseMove { x, y: 20.0 }).await.expect("move");
                let shown = tokio::time::timeout(Duration::from_millis(100), async {
                    loop {
                        match event_rx.recv().await {
                            Ok(EngineEvent::CursorChanged {
                                cursor: crate::engine::events::CursorShape::Pointer,
                                ..
                            }) => return true,
                            Ok(_) => continue,
                            Err(_) => return false,
                        }
                    }
                })
                .await;
                if shown == Ok(true) {
                    return;
                }
            }
        })
        .await;
        assert!(hovered.is_ok(), "the link never showed the pointer cursor");

        // A click on the checkbox focuses it.
        tab.send(TabCommand::MouseMove { x: 20.0, y: 60.0 })
            .await
            .expect("move");
        tab.send(TabCommand::MouseDown {
            x: 20.0,
            y: 60.0,
            button: MouseButton::Left,
        })
        .await
        .expect("press");
        assert!(
            wait_for(&mut event_rx, |ev| matches!(
                ev,
                EngineEvent::FocusChanged {
                    focused: true,
                    editable: false,
                    ..
                }
            ))
            .await,
            "the click did not focus the checkbox"
        );

        // A click on the link follows it.
        tab.send(TabCommand::MouseMove { x: 20.0, y: 20.0 })
            .await
            .expect("move");
        tab.send(TabCommand::MouseDown {
            x: 20.0,
            y: 20.0,
            button: MouseButton::Left,
        })
        .await
        .expect("press");
        // with scripts the link is followed at the click, after the release
        tab.send(TabCommand::MouseUp {
            x: 20.0,
            y: 20.0,
            button: MouseButton::Left,
        })
        .await
        .expect("release");
        assert!(
            wait_for(&mut event_rx, |ev| matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Started { url, .. },
                    ..
                } if url.path() == "/target"
            ))
            .await,
            "the click did not follow the link"
        );

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A picker for a control of a page parsed here is asked for at the control's full border
    /// box, also where the control runs past the viewport: the shell places its window by it.
    #[tokio::test]
    async fn a_picker_is_asked_for_at_the_whole_control() {
        use crate::events::{MouseButton, TabCommand};
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        load_html(
            &tab,
            &mut events,
            r#"<body style="margin:0"><input type="date" style="position:absolute;left:790px;top:10px;width:100px;height:30px;margin:0;padding:0;border:0;box-sizing:border-box"></body>"#,
        )
        .await;
        assert!(
            wait_for(
                &mut events,
                |ev| matches!(ev, EngineEvent::Redraw { tab_id } if *tab_id == tab.tab_id)
            )
            .await
        );
        tab.send(TabCommand::MouseDown {
            x: 795.0,
            y: 20.0,
            button: MouseButton::Left,
        })
        .await
        .expect("press");
        let bounds = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(EngineEvent::PickerRequested {
                    x, y, width, height, ..
                }) = events.recv().await
                {
                    return (x, y, width, height);
                }
            }
        })
        .await
        .expect("no picker was asked for");
        assert_eq!(bounds, (790.0, 10.0, 100.0, 30.0));

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// Keyboard focus end to end: Tab focuses the first link (FocusChanged), Enter
    /// activates it (a real navigation to its href).
    #[tokio::test]
    async fn keyboard_focus_and_link_activation() {
        use crate::events::{NavigationEvent, TabCommand};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let body = "<html><title>t</title><body><a href=\"/target\">go</a></body></html>";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 640,
            height: 480,
        })
        .await
        .expect("viewport");

        tab.navigate(format!("http://127.0.0.1:{port}/"))
            .await
            .expect("navigate");
        wait_for(&mut event_rx, |ev| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            )
        })
        .await;

        // Tab -> the link gets focus; the engine announces it (non-editable).
        tab.send(TabCommand::KeyDown {
            key: "Tab".into(),
            code: "Tab".into(),
            modifiers: crate::engine::events::Modifiers::empty(),
        })
        .await
        .expect("tab key");
        let matched = wait_for(&mut event_rx, |ev| {
            matches!(
                ev,
                EngineEvent::FocusChanged {
                    focused: true,
                    editable: false,
                    ..
                }
            )
        })
        .await;
        assert!(matched, "expected FocusChanged after Tab");

        // Enter -> activates the focused link: a navigation to /target starts.
        tab.send(TabCommand::KeyDown {
            key: "Enter".into(),
            code: "Enter".into(),
            modifiers: crate::engine::events::Modifiers::empty(),
        })
        .await
        .expect("enter key");
        let matched = wait_for(&mut event_rx, |ev| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Started { url, .. },
                    ..
                } if url.path() == "/target"
            )
        })
        .await;
        assert!(matched, "expected navigation to /target after Enter");

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A server for the source-fetch tests. `/set` sets a `Strict` and a `Lax` cookie, `/given`
    /// sets a `Lax` one, `/redirect` answers 302 to `/page`, `/slow` the same after 1.5 s,
    /// `/away?to=<url>` 302 to `<url>`, `/cached` a page fresh for ten minutes,
    /// `/missing` 404 with a body, `/big` a 4 KiB body, anything else `page`. Records each
    /// request's path and `Cookie` header.
    async fn source_site(page: &'static str) -> (u16, Arc<Mutex<Vec<(String, String)>>>) {
        use cow_utils::CowUtils;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).cow_to_ascii_lowercase().into_owned();
                    let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                    let cookie = request
                        .lines()
                        .find_map(|l| l.strip_prefix("cookie: "))
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    log.lock().push((path.clone(), cookie));
                    if path == "/slow" {
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                    }
                    let (status, extra, body) = match path.as_str() {
                        "/redirect" | "/slow" => ("302 Found", "Location: /page\r\n".to_string(), String::new()),
                        p if p.starts_with("/away?to=") => (
                            "302 Found",
                            format!("Location: {}\r\n", &path["/away?to=".len()..]),
                            String::new(),
                        ),
                        "/cached" => (
                            "200 OK",
                            "Cache-Control: max-age=600\r\n".to_string(),
                            "<html><body>cached</body></html>".to_string(),
                        ),
                        "/given" => (
                            "200 OK",
                            "Set-Cookie: given=1; SameSite=Lax; Path=/\r\n".to_string(),
                            "<html><body>given</body></html>".to_string(),
                        ),
                        "/set" => (
                            "200 OK",
                            "Set-Cookie: strict=1; SameSite=Strict; Path=/\r\n\
                             Set-Cookie: lax=1; SameSite=Lax; Path=/\r\n"
                                .to_string(),
                            "<html><body>set</body></html>".to_string(),
                        ),
                        "/missing" => (
                            "404 Not Found",
                            String::new(),
                            "<html><body>gone</body></html>".to_string(),
                        ),
                        "/big" => ("200 OK", String::new(), "x".repeat(4096)),
                        _ => ("200 OK", String::new(), page.to_string()),
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });
        (port, seen)
    }

    /// Sends `FetchSource` and waits for its answer. Fails the test on a navigation starting or
    /// making progress in between, or on download progress: a source fetch must show up as
    /// neither.
    async fn fetch_source(
        tab: &crate::tab::TabHandle,
        events: &mut broadcast::Receiver<EngineEvent>,
        url: &str,
        token: u64,
    ) -> Result<crate::events::SourceBody, String> {
        refetch_source(tab, events, url, token, None).await
    }

    /// [`fetch_source`] with a `reload` mode.
    async fn refetch_source(
        tab: &crate::tab::TabHandle,
        events: &mut broadcast::Receiver<EngineEvent>,
        url: &str,
        token: u64,
        reload: Option<bool>,
    ) -> Result<crate::events::SourceBody, String> {
        use crate::events::{SourceToken, TabCommand};
        tab.send(TabCommand::FetchSource {
            url: url.to_string(),
            token: SourceToken(token),
            reload,
        })
        .await
        .expect("send");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::SourceFetched {
                        token: SourceToken(t),
                        result,
                        ..
                    }) if t == token => return result,
                    Ok(
                        ev @ (EngineEvent::Navigation {
                            event:
                                crate::events::NavigationEvent::Started { .. }
                                | crate::events::NavigationEvent::Progress { .. },
                            ..
                        }
                        | EngineEvent::DownloadProgress { .. }),
                    ) => panic!("a source fetch showed up as {ev:?}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("no SourceFetched")
    }

    /// The source of a page on another site is fetched as the user's own navigation to it
    /// would be: both `SameSite` cookies go along, and the HTML comes back although it is of
    /// another origin than the page the tab shows. The tab stays on that page.
    #[tokio::test]
    async fn a_source_fetch_is_the_users_own_request() {
        use crate::events::NavigationEvent;
        let (site_port, site_seen) = source_site("<html><body>logged in</body></html>").await;
        let (other_port, _) = source_site("<html><head><title>other</title></head></html>").await;
        let finished = |ev: &EngineEvent| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            )
        };

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{site_port}/set"))
            .await
            .expect("set");
        assert!(wait_for(&mut events, finished).await, "the cookie page never finished");
        let other = format!("http://localhost:{other_port}/");
        tab.navigate(other.clone()).await.expect("other");
        assert!(wait_for(&mut events, finished).await, "the other site never finished");
        let back = tab.can_go_back();
        let title = tab.title();
        let security = tab.security();

        let source = fetch_source(&tab, &mut events, &format!("http://127.0.0.1:{site_port}/page"), 1)
            .await
            .expect("fetched");
        assert_eq!(source.status, 200);
        assert_eq!(&source.body[..], b"<html><body>logged in</body></html>");
        let cookie = site_seen
            .lock()
            .iter()
            .find(|(p, _)| p == "/page")
            .map(|(_, c)| c.clone())
            .expect("the page was asked for");
        assert!(cookie.contains("strict=1"), "no Strict cookie: {cookie:?}");
        assert!(cookie.contains("lax=1"), "no Lax cookie: {cookie:?}");

        assert_eq!(tab.url().map(|u| u.to_string()), Some(other));
        assert_eq!(tab.can_go_back(), back);
        assert_eq!(tab.title(), title);
        assert!(match (tab.security(), security) {
            (Some(now), Some(before)) => Arc::ptr_eq(&now, &before),
            (now, before) => now.is_none() && before.is_none(),
        });
        engine.shutdown().await.expect("shutdown");
    }

    /// Cookies follow a redirect within the site, and a tab that never loaded a page sends them
    /// too: the source of a page is asked for as typing its URL into a new tab would ask.
    #[tokio::test]
    async fn a_source_fetch_on_a_new_tab_follows_a_redirect_with_the_cookies() {
        use crate::events::NavigationEvent;
        let (port, seen) = source_site("<html><body>after</body></html>").await;
        let finished = |ev: &EngineEvent| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            )
        };
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let setter = zone.tab_builder().create().await.expect("tab");
        setter
            .navigate(format!("http://127.0.0.1:{port}/set"))
            .await
            .expect("set");
        assert!(wait_for(&mut events, finished).await, "the cookie page never finished");

        let fresh = zone.tab_builder().create().await.expect("tab");
        let source = fetch_source(&fresh, &mut events, &format!("http://127.0.0.1:{port}/redirect"), 1)
            .await
            .expect("fetched");
        assert_eq!(&source.body[..], b"<html><body>after</body></html>");
        let cookie = seen
            .lock()
            .iter()
            .find(|(p, _)| p == "/page")
            .map(|(_, c)| c.clone())
            .expect("the redirect was followed");
        assert!(cookie.contains("strict=1") && cookie.contains("lax=1"), "{cookie:?}");
        engine.shutdown().await.expect("shutdown");
    }

    /// A redirect to another site keeps the `Lax` cookies a navigation keeps (a cross-site
    /// top-level GET), and drops the `Strict` ones.
    #[tokio::test]
    async fn a_source_fetch_redirected_from_another_site_is_judged_as_a_navigation() {
        use crate::events::NavigationEvent;
        let (site_port, site_seen) = source_site("<html><body>landed</body></html>").await;
        let (other_port, _) = source_site("").await;
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{site_port}/set"))
            .await
            .expect("set");
        assert!(
            wait_for(&mut events, |ev| matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            ))
            .await
        );

        let url = format!("http://localhost:{other_port}/away?to=http://127.0.0.1:{site_port}/page");
        let source = fetch_source(&tab, &mut events, &url, 1).await.expect("fetched");
        assert_eq!(&source.body[..], b"<html><body>landed</body></html>");
        let cookie = site_seen
            .lock()
            .iter()
            .find(|(p, _)| p == "/page")
            .map(|(_, c)| c.clone())
            .expect("the redirect was followed");
        assert!(cookie.contains("lax=1"), "{cookie:?}");
        assert!(!cookie.contains("strict=1"), "{cookie:?}");
        engine.shutdown().await.expect("shutdown");
    }

    /// The source of a page the tab just loaded comes from the cache the load filled: a source
    /// fetch shares the user's navigation's cache partition.
    #[tokio::test]
    async fn a_source_fetch_is_served_from_the_navigations_cache() {
        use crate::events::NavigationEvent;
        let (port, seen) = source_site("").await;
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        let url = format!("http://127.0.0.1:{port}/cached");
        tab.navigate(url.clone()).await.expect("navigate");
        assert!(
            wait_for(&mut events, |ev| matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            ))
            .await
        );

        let source = fetch_source(&tab, &mut events, &url, 1).await.expect("fetched");
        assert_eq!(&source.body[..], b"<html><body>cached</body></html>");
        let asked = seen.lock().iter().filter(|(p, _)| p == "/cached").count();
        assert_eq!(asked, 1, "the server was asked again");
        engine.shutdown().await.expect("shutdown");
    }

    /// A reload of a source view asks the server again, as a reload of the page does, though
    /// the first look came from the cache.
    #[tokio::test]
    async fn a_reloaded_source_fetch_goes_past_the_cache() {
        let (port, seen) = source_site("").await;
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        let url = format!("http://127.0.0.1:{port}/cached");
        let asked = || seen.lock().iter().filter(|(p, _)| p == "/cached").count();

        fetch_source(&tab, &mut events, &url, 1).await.expect("fetched");
        fetch_source(&tab, &mut events, &url, 2).await.expect("fetched");
        assert_eq!(asked(), 1, "a second look is served from the cache");
        refetch_source(&tab, &mut events, &url, 3, Some(false))
            .await
            .expect("reloaded");
        assert_eq!(asked(), 2, "a reload revalidates");
        refetch_source(&tab, &mut events, &url, 4, Some(true))
            .await
            .expect("reloaded");
        assert_eq!(asked(), 3, "a reload ignoring the cache fetches again");
        engine.shutdown().await.expect("shutdown");
    }

    /// A `data:` URL is its own source.
    #[tokio::test]
    async fn a_source_fetch_reads_a_data_url() {
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        let source = fetch_source(&tab, &mut events, "data:text/html,%3Cp%3Ehi%3C%2Fp%3E", 1)
            .await
            .expect("fetched");
        assert_eq!(&source.body[..], b"<p>hi</p>");
        engine.shutdown().await.expect("shutdown");
    }

    /// The engine's own protocols build their pages; a source view shows none of them, and
    /// the server is never asked. (Loopback is out of their reach here anyway, so the error
    /// says which refusal it was.)
    #[tokio::test]
    async fn a_source_fetch_of_another_scheme_is_refused_unasked() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            while let Ok((mut stream, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let _ = stream.write_all(b"iA menu line\t\t\t\r\n.\r\n").await;
            }
        });
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        for (token, url) in [
            (1, format!("gopher://127.0.0.1:{port}/")),
            (2, format!("finger://127.0.0.1:{port}/x")),
        ] {
            let refused = fetch_source(&tab, &mut events, &url, token).await;
            assert!(
                refused.as_ref().is_err_and(|e| e.starts_with("no source to show")),
                "{url}: {refused:?}"
            );
        }
        assert_eq!(accepted.load(std::sync::atomic::Ordering::Relaxed), 0);
        engine.shutdown().await.expect("shutdown");
    }

    /// What a source fetch records for its loads goes with it: a tab's record of its page's
    /// loads is not crowded out by source views.
    #[tokio::test]
    async fn a_source_fetch_leaves_no_record_behind() {
        let (port, _) = source_site("").await;
        let mut engine = engine_with_max_zones(1);
        let context = engine.context.clone();
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        for token in 1..=3 {
            fetch_source(&tab, &mut events, &format!("http://127.0.0.1:{port}/page"), token)
                .await
                .expect("fetched");
        }
        let sources = || {
            context.tab_identities.get(tab.tab_id).map_or(0, |identity| {
                identity
                    .documents
                    .iter()
                    .filter(|(r, _)| matches!(r, crate::net::req_ref_tracker::RequestReference::Source(_)))
                    .count()
            })
        };
        for _ in 0..100 {
            if sources() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(sources(), 0);
        engine.shutdown().await.expect("shutdown");
    }

    /// A cookie the response sets is kept, as a navigation's would be.
    #[tokio::test]
    async fn a_source_fetch_keeps_the_cookies_it_is_given() {
        use crate::events::NavigationEvent;
        let (port, seen) = source_site("").await;
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        fetch_source(&tab, &mut events, &format!("http://127.0.0.1:{port}/given"), 1)
            .await
            .expect("fetched");
        tab.navigate(format!("http://127.0.0.1:{port}/after"))
            .await
            .expect("navigate");
        assert!(
            wait_for(&mut events, |ev| matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            ))
            .await
        );
        let cookie = seen
            .lock()
            .iter()
            .find(|(p, _)| p == "/after")
            .map(|(_, c)| c.clone())
            .expect("asked");
        assert!(cookie.contains("given=1"), "{cookie:?}");
        engine.shutdown().await.expect("shutdown");
    }

    /// Under a jar that blocks third-party cookies, a source fetch is judged by its own URL, as
    /// the user's navigation to it is, not by the page the tab shows: it gets the cookies that
    /// navigation gets.
    #[tokio::test]
    async fn a_source_fetch_is_first_party_to_itself_under_a_third_party_block() {
        use crate::events::NavigationEvent;
        let (site_port, site_seen) = source_site("<html><body>logged in</body></html>").await;
        let (other_port, _) = source_site("<html><body>other</body></html>").await;
        let finished = |ev: &EngineEvent| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            )
        };
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut services = services();
        services.cookie_jar = Some(
            crate::cookies::DefaultCookieJar::new()
                .with_policy(crate::ThirdPartyCookiePolicy::Block)
                .into(),
        );
        let mut zone = engine.zone_builder().services(services).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        let other = format!("http://localhost:{other_port}/");
        for url in [
            format!("http://127.0.0.1:{site_port}/set"),
            other.clone(),
            format!("http://127.0.0.1:{site_port}/navigated"),
            other,
        ] {
            tab.navigate(url).await.expect("navigate");
            assert!(wait_for(&mut events, finished).await, "a page never finished");
        }

        fetch_source(&tab, &mut events, &format!("http://127.0.0.1:{site_port}/page"), 1)
            .await
            .expect("fetched");
        let cookie_at = |path: &str| {
            site_seen
                .lock()
                .iter()
                .find(|(p, _)| p == path)
                .map(|(_, c)| c.clone())
                .expect("asked")
        };
        let navigated = cookie_at("/navigated");
        assert!(
            navigated.contains("strict=1"),
            "the navigation itself got {navigated:?}"
        );
        assert_eq!(cookie_at("/page"), navigated);
        engine.shutdown().await.expect("shutdown");
    }

    /// Tokens are the embedder's and need only be unique per tab: two fetches in flight under
    /// one token, in two tabs, each keep their own cookies all the way through a redirect.
    #[tokio::test]
    async fn source_fetches_under_one_token_in_two_tabs_stay_apart() {
        use crate::events::{NavigationEvent, SourceToken, TabCommand};
        let (port, seen) = source_site("").await;
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let first = zone.tab_builder().create().await.expect("tab");
        let second = zone.tab_builder().create().await.expect("tab");
        first
            .navigate(format!("http://127.0.0.1:{port}/set"))
            .await
            .expect("set");
        assert!(
            wait_for(&mut events, |ev| matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            ))
            .await
        );

        let fetch = |path: &str| TabCommand::FetchSource {
            url: format!("http://127.0.0.1:{port}{path}"),
            token: SourceToken(7),
            reload: None,
        };
        first.send(fetch("/slow")).await.expect("send");
        tokio::time::sleep(Duration::from_millis(300)).await;
        second.send(fetch("/quick")).await.expect("send");
        let answered = tokio::time::timeout(Duration::from_secs(10), async {
            let mut answers = 0;
            while answers < 2 {
                if let Ok(EngineEvent::SourceFetched { result, .. }) = events.recv().await {
                    assert!(result.is_ok(), "{result:?}");
                    answers += 1;
                }
            }
        })
        .await;
        assert!(answered.is_ok(), "both fetches were not answered");
        let cookie = seen
            .lock()
            .iter()
            .find(|(p, _)| p == "/page")
            .map(|(_, c)| c.clone())
            .expect("the slow redirect was followed");
        assert!(
            cookie.contains("strict=1"),
            "the redirected hop lost its cookies: {cookie:?}"
        );
        engine.shutdown().await.expect("shutdown");
    }

    /// Zoomed in, an invalid control in the layout viewport but off screen is brought on screen:
    /// the visual viewport moves (the layout viewport with what is left), and the box sent is
    /// inside the part on screen.
    #[tokio::test]
    async fn an_invalid_control_off_screen_when_zoomed_in_is_brought_on_screen() {
        zoomed_invalid_report_is_on_screen("margin:1870px 0 0 700px", false).await;
    }

    /// The same for a fixed control: it belongs to the layout viewport, so the visual viewport
    /// pans to it, and the layout viewport stays where it is, though the control is too near its
    /// bottom to be brought to the middle.
    #[tokio::test]
    async fn a_fixed_invalid_control_off_screen_when_zoomed_in_is_panned_to() {
        zoomed_invalid_report_is_on_screen("position:fixed;left:700px;top:2080px", true).await;
    }

    /// Pinch a phone-sized tab to twice its fitting scale about the middle, press Enter in a
    /// form whose required field is placed by `place`, and check the report is on screen. With
    /// `unscrolled`, also check the layout viewport did not scroll: a link at page y 1100 to 1200
    /// is still at layout-viewport y 1150.
    async fn zoomed_invalid_report_is_on_screen(place: &str, unscrolled: bool) {
        use crate::events::{Modifiers, TabCommand};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let place = place.to_string();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let place = place.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let field = "display:block;box-sizing:border-box;margin:0;width:200px;height:30px";
                    let body = format!(
                        "<html><body style='margin:0'><form action='/go'><input name='q' autofocus style='{field}'><input name='r' required style='{field};{place}'><button>go</button></form><a href='/still' style='position:absolute;left:0;top:1100px;width:980px;height:100px'>still</a><div style='height:5000px'></div></body></html>"
                    );
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });

        let backend = TileCompositingBackend {
            inner: NullBackend::new(),
            views: Arc::new(parking_lot::Mutex::new(Vec::new())),
        };
        let settings = EngineConfig::builder().max_zones(1).build().unwrap();
        let mut engine: GosubEngine<crate::html::DefaultRenderConfig<TileCompositingBackend>> = GosubEngine::new(
            Some(settings),
            Arc::new(backend),
            Arc::new(DefaultCompositor::default()),
        );
        engine
            .settings()
            .set_transient("useragent.viewport.mobile", gosub_config::settings::Setting::Bool(true))
            .expect("the setting is known");
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 360,
            height: 780,
        })
        .await
        .expect("viewport");
        tab.send(TabCommand::ResumeDrawing { fps: 60 }).await.expect("drawing");
        tab.navigate(format!("http://127.0.0.1:{port}/"))
            .await
            .expect("navigate");
        assert!(
            wait_for(&mut event_rx, |ev| matches!(
                ev,
                EngineEvent::PageScaleChanged { layout_width: 980, .. }
            ))
            .await,
            "no PageScaleChanged for a 980px layout"
        );
        // Twice the fitting scale about the middle: a control at (700, 1870) or (700, 2080) is in
        // the layout viewport (980 x 2123) but not on screen (offset 245, 531, size 490 x 1062).
        tab.send(TabCommand::PinchZoom {
            focus_x: 180.0,
            focus_y: 390.0,
            factor: 2.0,
        })
        .await
        .expect("pinch");
        assert!(
            wait_for(&mut event_rx, |ev| matches!(
                ev,
                EngineEvent::VisualViewportChanged { .. }
            ))
            .await,
            "no VisualViewportChanged for the pinch"
        );
        let mut visual = None;
        let mut report = None;
        for _ in 0..40 {
            tab.send(TabCommand::KeyDown {
                key: "Enter".into(),
                code: "Enter".into(),
                modifiers: Modifiers::empty(),
            })
            .await
            .expect("enter");
            let seen = tokio::time::timeout(Duration::from_millis(250), async {
                loop {
                    match event_rx.recv().await {
                        Ok(EngineEvent::VisualViewportChanged {
                            offset_x,
                            offset_y,
                            width,
                            height,
                            ..
                        }) => visual = Some((offset_x, offset_y, width, height)),
                        Ok(EngineEvent::FormInvalid {
                            x, y, width, height, ..
                        }) => return Some((f64::from(x), f64::from(y), f64::from(width), f64::from(height))),
                        Ok(_) => continue,
                        Err(_) => return None,
                    }
                }
            })
            .await;
            if let Ok(Some(seen)) = seen {
                report = Some(seen);
                break;
            }
        }
        let (x, y, width, height) = report.expect("no FormInvalid");
        let (ox, oy, vw, vh) = visual.expect("the visual viewport did not move");
        assert_eq!((width, height), (200.0, 30.0), "the whole control is on screen");
        assert!(
            x >= ox && y >= oy && x + width <= ox + vw && y + height <= oy + vh,
            "({x}, {y}) is not inside the visual viewport at ({ox}, {oy}), {vw} x {vh}"
        );
        if unscrolled {
            use crate::events::HitTestToken;
            let scale = 360.0 / vw;
            tab.send(TabCommand::QueryHitTest {
                x: ((600.0 - ox) * scale) as f32,
                y: ((1150.0 - oy) * scale) as f32,
                token: HitTestToken(7),
            })
            .await
            .expect("hit test");
            let link = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(EngineEvent::HitTestResult { hit, .. }) = event_rx.recv().await {
                        return hit.link_url;
                    }
                }
            })
            .await
            .expect("no HitTestResult");
            assert_eq!(
                link.as_deref(),
                Some(format!("http://127.0.0.1:{port}/still").as_str()),
                "the layout viewport scrolled"
            );
        }
        engine.shutdown().await.expect("shutdown");
    }

    /// A 404 still has a source: the status and its body come back, for the embedder to judge.
    #[tokio::test]
    async fn a_source_fetch_answers_an_error_status_with_its_body() {
        let (port, _) = source_site("").await;
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        let source = fetch_source(&tab, &mut events, &format!("http://127.0.0.1:{port}/missing"), 2)
            .await
            .expect("fetched");
        assert_eq!(source.status, 404);
        assert_eq!(&source.body[..], b"<html><body>gone</body></html>");
        engine.shutdown().await.expect("shutdown");
    }

    /// What cannot be fetched is answered, not dropped: an embedder waiting on the token
    /// would otherwise wait for good.
    #[tokio::test]
    async fn a_source_fetch_that_cannot_be_made_is_an_error() {
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        let invalid = fetch_source(&tab, &mut events, "not a url", 3).await;
        assert!(invalid.is_err_and(|e| e.contains("invalid URL")));
        let refused = fetch_source(&tab, &mut events, "ftp://127.0.0.1/", 4).await;
        assert!(refused.is_err(), "ftp came back as {refused:?}");
        engine.shutdown().await.expect("shutdown");
    }

    /// The body is held to `net.document.max_bytes`, and a larger one is refused rather than
    /// cut off: a source view that silently ends early would mislead.
    #[tokio::test]
    async fn a_source_fetch_over_the_document_limit_is_an_error() {
        use gosub_config::settings::Setting;
        let (port, _) = source_site("").await;
        let mut engine = engine_with_max_zones(1);
        engine
            .settings()
            .set("net.document.max_bytes", Setting::UInt(1024))
            .expect("set");
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        let big = fetch_source(&tab, &mut events, &format!("http://127.0.0.1:{port}/big"), 5).await;
        assert!(big.is_err(), "4 KiB came back under a 1 KiB limit");
        engine.shutdown().await.expect("shutdown");
    }

    /// A local file is read the way a typed `file:` URL is, from any page: save-link-as refuses
    /// one from an http page, a source fetch does not.
    #[tokio::test]
    async fn a_source_fetch_reads_a_local_file() {
        use crate::events::NavigationEvent;
        let (port, _) = source_site("<html><body>web</body></html>").await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.html");
        std::fs::write(&path, "<p>local</p>").unwrap();
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{port}/"))
            .await
            .expect("navigate");
        assert!(
            wait_for(&mut events, |ev| matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            ))
            .await
        );

        let url = url::Url::from_file_path(&path).unwrap();
        let source = fetch_source(&tab, &mut events, url.as_str(), 6).await.expect("fetched");
        assert_eq!(&source.body[..], b"<p>local</p>");
        engine.shutdown().await.expect("shutdown");
    }

    /// With `net.file.enabled` off a local file is refused here too.
    #[tokio::test]
    async fn a_source_fetch_of_a_file_follows_the_file_switch() {
        use gosub_config::settings::Setting;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.html");
        std::fs::write(&path, "<p>local</p>").unwrap();
        let mut engine = engine_with_max_zones(1);
        engine
            .settings()
            .set("net.file.enabled", Setting::Bool(false))
            .expect("set");
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        let url = url::Url::from_file_path(&path).unwrap();
        let refused = fetch_source(&tab, &mut events, url.as_str(), 7).await;
        assert!(refused.is_err(), "read with file: off: {refused:?}");
        engine.shutdown().await.expect("shutdown");
    }

    /// `SameSite` end to end, judged by who asked: `localhost` and `127.0.0.1`
    /// are different sites. The user's own navigation to the cookie site sends
    /// both cookies; a link on the other site sends `Lax` only; an image the
    /// other site embeds sends neither.
    #[tokio::test]
    async fn samesite_cookies_follow_the_initiator() {
        use crate::events::{NavigationEvent, TabCommand};
        use cow_utils::CowUtils;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        type Seen = Arc<Mutex<Vec<(String, String)>>>;
        async fn serve(listener: tokio::net::TcpListener, seen: Seen, page: String) {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen = seen.clone();
                let page = page.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).cow_to_ascii_lowercase().into_owned();
                    let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                    let cookie = request
                        .lines()
                        .find_map(|l| l.strip_prefix("cookie: "))
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    seen.lock().push((path.clone(), cookie));
                    let (extra, body) = if path == "/set" {
                        (
                            "Set-Cookie: strict=1; SameSite=Strict; Path=/\r\n\
                             Set-Cookie: lax=1; SameSite=Lax; Path=/\r\n",
                            "<html><body>set</body></html>".to_string(),
                        )
                    } else {
                        ("", page)
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        }

        let site = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let site_port = site.local_addr().unwrap().port();
        let site_seen: Seen = Arc::new(Mutex::new(Vec::new()));
        tokio::spawn(serve(site, site_seen.clone(), "<html><body>site</body></html>".into()));
        let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other_port = other.local_addr().unwrap().port();
        let other_page = format!(
            "<html><body><a href=\"http://127.0.0.1:{site_port}/link\">go</a>\
             <img src=\"http://127.0.0.1:{site_port}/img\"></body></html>"
        );
        tokio::spawn(serve(other, Arc::new(Mutex::new(Vec::new())), other_page));

        let cookie_at = |path: &str| -> Option<String> {
            site_seen
                .lock()
                .iter()
                .find(|(p, _)| p == path)
                .map(|(_, cookie)| cookie.clone())
        };
        let seen_at = |path: &'static str| {
            let site_seen = site_seen.clone();
            async move {
                for _ in 0..200 {
                    if site_seen.lock().iter().any(|(p, _)| p == path) {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                false
            }
        };
        let finished = |ev: &EngineEvent| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            )
        };

        let mut engine = engine_with_max_zones(1);
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 640,
            height: 480,
        })
        .await
        .expect("viewport");

        tab.navigate(format!("http://127.0.0.1:{site_port}/set"))
            .await
            .expect("set");
        assert!(
            wait_for(&mut event_rx, finished).await,
            "the cookie page never finished"
        );
        tab.navigate(format!("http://localhost:{other_port}/"))
            .await
            .expect("other");
        assert!(wait_for(&mut event_rx, finished).await, "the other site never finished");
        assert!(
            seen_at("/img").await,
            "the other site's image never reached the cookie site"
        );

        tab.send(TabCommand::KeyDown {
            key: "Tab".into(),
            code: "Tab".into(),
            modifiers: crate::engine::events::Modifiers::empty(),
        })
        .await
        .expect("tab key");
        tab.send(TabCommand::KeyDown {
            key: "Enter".into(),
            code: "Enter".into(),
            modifiers: crate::engine::events::Modifiers::empty(),
        })
        .await
        .expect("enter key");
        assert!(seen_at("/link").await, "the link was never followed");

        tab.navigate(format!("http://127.0.0.1:{site_port}/direct"))
            .await
            .expect("direct");
        assert!(seen_at("/direct").await, "the user's navigation never arrived");

        let img = cookie_at("/img").unwrap_or_default();
        assert!(
            !img.contains("lax=1") && !img.contains("strict=1"),
            "a cross-site image sent {img:?}"
        );
        let link = cookie_at("/link").unwrap_or_default();
        assert!(
            link.contains("lax=1") && !link.contains("strict=1"),
            "a cross-site link sent {link:?}"
        );
        let direct = cookie_at("/direct").unwrap_or_default();
        assert!(
            direct.contains("lax=1") && direct.contains("strict=1"),
            "the user's own navigation sent {direct:?}"
        );

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A page being navigated away from still loads (scroll, hover and media
    /// passes, a renderer's brokered loads) while the tab's top level is
    /// already the target. Those loads are the old page's: from another site
    /// to the cookie site they send neither `Strict` nor `Lax` cookies, though
    /// the tab is on its way to the cookie site itself.
    #[tokio::test]
    async fn the_old_pages_late_loads_are_judged_against_the_old_page() {
        use crate::events::{NavigationEvent, TabCommand};
        use crate::net::req_ref_tracker::{RequestReference, REF_REGISTRY};
        use crate::net::types::{FetchRequest, ResourceKind, SubresourceOf as _};
        use cow_utils::CowUtils;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use url::Url;

        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        // Held open until the late load has been answered, so the navigation
        // to `/slow` is still under way when the old page asks.
        let release = Arc::new(tokio::sync::Notify::new());
        let site = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let site_port = site.local_addr().unwrap().port();
        tokio::spawn({
            let seen = seen.clone();
            let release = release.clone();
            async move {
                while let Ok((mut stream, _)) = site.accept().await {
                    let seen = seen.clone();
                    let release = release.clone();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 8192];
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        let request = String::from_utf8_lossy(&buf[..n]).cow_to_ascii_lowercase().into_owned();
                        let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                        let cookie = request
                            .lines()
                            .find_map(|l| l.strip_prefix("cookie: "))
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        seen.lock().push((path.clone(), cookie));
                        if path == "/slow" {
                            release.notified().await;
                        }
                        let extra = if path == "/set" {
                            "Set-Cookie: strict=1; SameSite=Strict; Path=/\r\nSet-Cookie: lax=1; SameSite=Lax; Path=/\r\n"
                        } else {
                            ""
                        };
                        let body = "<html><body>site</body></html>";
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(body.as_bytes()).await;
                    });
                }
            }
        });
        let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other_port = other.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = other.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let _ = stream.read(&mut buf).await;
                    let body = "<html><body>other</body></html>";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });
        let finished = |ev: &EngineEvent| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            )
        };

        let mut engine = engine_with_max_zones(1);
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 640,
            height: 480,
        })
        .await
        .expect("viewport");

        tab.navigate(format!("http://127.0.0.1:{site_port}/set"))
            .await
            .expect("set");
        assert!(
            wait_for(&mut event_rx, finished).await,
            "the cookie page never finished"
        );
        let old_page = Url::parse(&format!("http://localhost:{other_port}/")).unwrap();
        tab.navigate(old_page.to_string()).await.expect("other");
        assert!(wait_for(&mut event_rx, finished).await, "the other site never finished");

        tab.navigate(format!("http://127.0.0.1:{site_port}/slow"))
            .await
            .expect("slow");
        let mut started = false;
        for _ in 0..200 {
            if seen.lock().iter().any(|(p, _)| p == "/slow") {
                started = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(started, "the navigation away never reached the cookie site");

        // The old page's late load, as its loader stamps it.
        let reference = RequestReference::Document(u64::MAX - 0x5a5e);
        zone.context.request_reference_map.write().insert(reference, tab.tab_id);
        let req = FetchRequest::builder(
            http::Method::GET,
            Url::parse(&format!("http://127.0.0.1:{site_port}/late.png")).unwrap(),
        )
        .with_reference(REF_REGISTRY.to_net(reference))
        .with_kind(ResourceKind::Image { imageset: false }.to_net())
        .subresource_of(
            &old_page,
            gosub_sonar::ReferrerPolicy::default(),
            ResourceKind::Image { imageset: false },
        )
        .build();
        let (_handle, rx) = crate::net::submit_to_io(zone.id, Some(tab.tab_id), req, zone.context.io_tx.clone(), None)
            .await
            .expect("submit");
        let _ = tokio::time::timeout(Duration::from_secs(10), rx).await;
        release.notify_one();

        let late = seen
            .lock()
            .iter()
            .find(|(p, _)| p == "/late.png")
            .map(|(_, cookie)| cookie.clone());
        let late = late.expect("the late load never reached the cookie site");
        assert!(
            !late.contains("lax=1") && !late.contains("strict=1"),
            "the old page's late load sent {late:?}"
        );

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// With mobile viewport handling on, a page without a viewport `<meta>` on a phone-sized tab
    /// is laid out at 980px, and the embedder is told the scale to show it at.
    #[tokio::test]
    async fn a_mobile_tab_reports_the_page_scale() {
        use crate::events::TabCommand;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let body = "<html><body><p>written for a desktop</p></body></html>";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        engine
            .settings()
            .set_transient("useragent.viewport.mobile", gosub_config::settings::Setting::Bool(true))
            .expect("the setting is known");
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 360,
            height: 780,
        })
        .await
        .expect("viewport");
        tab.send(TabCommand::ResumeDrawing { fps: 60 }).await.expect("drawing");
        tab.navigate(format!("http://127.0.0.1:{port}/"))
            .await
            .expect("navigate");

        let reported = wait_for(&mut event_rx, |ev| {
            matches!(
                ev,
                EngineEvent::PageScaleChanged {
                    layout_width: 980,
                    layout_height: 2123,
                    scale,
                    ..
                } if (scale - 360.0 / 980.0).abs() < 1e-9
            )
        })
        .await;
        assert!(reported, "no PageScaleChanged for a 980px layout");
    }

    /// A backend that composites GPU tiles, as Vello does on a phone, without a GPU: it keeps
    /// the views it was asked to composite.
    struct TileCompositingBackend {
        inner: NullBackend,
        views: Arc<parking_lot::Mutex<Vec<gosub_render_pipeline::render::backend::CompositeView>>>,
    }

    impl gosub_render_pipeline::render::backend::RenderBackend for TileCompositingBackend {
        fn name(&self) -> &'static str {
            "tile-compositing"
        }
        fn create_surface(
            &self,
            size: gosub_render_pipeline::render::backend::SurfaceSize,
            present: gosub_render_pipeline::render::backend::PresentMode,
        ) -> anyhow::Result<Box<dyn gosub_render_pipeline::render::backend::ErasedSurface + Send>> {
            self.inner.create_surface(size, present)
        }
        fn render(
            &self,
            ctx: &mut dyn gosub_render_pipeline::render::render_context::RenderContext,
            surface: &mut dyn gosub_render_pipeline::render::backend::ErasedSurface,
        ) -> anyhow::Result<()> {
            self.inner.render(ctx, surface)
        }
        fn snapshot(
            &self,
            surface: &mut dyn gosub_render_pipeline::render::backend::ErasedSurface,
            max_dim: u32,
        ) -> anyhow::Result<gosub_render_pipeline::render::backend::RgbaImage> {
            self.inner.snapshot(surface, max_dim)
        }
        fn external_handle(
            &self,
            surface: &mut dyn gosub_render_pipeline::render::backend::ErasedSurface,
        ) -> anyhow::Result<gosub_render_pipeline::render::backend::ExternalHandle> {
            self.inner.external_handle(surface)
        }
        fn renders_to_gpu_texture(&self) -> bool {
            true
        }
        fn gpu_tile_compositing(&self) -> bool {
            true
        }
        fn composite_tiles(
            &self,
            _surface: &mut dyn gosub_render_pipeline::render::backend::ErasedSurface,
            _tiles: &[gosub_render_pipeline::render::backend::PlacedGpuTile],
            view: &gosub_render_pipeline::render::backend::CompositeView,
            _page_height: f32,
        ) -> anyhow::Result<()> {
            self.views.lock().push(*view);
            Ok(())
        }
    }

    /// A tab shown at 150% renders its scene at 1.5: a texture of 1.5 times the viewport, and a
    /// scene drawn at that scale, not at the display's whole ratio.
    #[tokio::test]
    async fn a_scene_is_rendered_at_the_display_scale() {
        use crate::events::TabCommand;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let body = "<html><body><p>zoomed</p></body></html>";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });

        let surfaces = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let scales = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let backend = SceneBackend {
            inner: NullBackend::new(),
            surfaces: surfaces.clone(),
            scales: scales.clone(),
        };
        let settings = EngineConfig::builder().max_zones(1).build().unwrap();
        let mut engine: GosubEngine<crate::html::DefaultRenderConfig<SceneBackend>> = GosubEngine::new(
            Some(settings),
            Arc::new(backend),
            Arc::new(DefaultCompositor::default()),
        );
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 400,
            height: 300,
        })
        .await
        .expect("viewport");
        tab.send(TabCommand::SetDisplayScale { scale: 1.5 })
            .await
            .expect("display scale");
        tab.send(TabCommand::ResumeDrawing { fps: 60 }).await.expect("drawing");
        tab.navigate(format!("http://127.0.0.1:{port}/"))
            .await
            .expect("navigate");

        let rendered = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if surfaces.lock().contains(&(600, 450)) && scales.lock().contains(&Some(1.5)) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(
            rendered.is_ok(),
            "surfaces {:?}, scales {:?}",
            surfaces.lock(),
            scales.lock()
        );
    }

    /// A backend that renders one scene into a GPU texture, as Vello does on a desktop, without
    /// a GPU: it keeps the size of each surface it made and the scale each render was asked for.
    struct SceneBackend {
        inner: NullBackend,
        surfaces: Arc<parking_lot::Mutex<Vec<(u32, u32)>>>,
        scales: Arc<parking_lot::Mutex<Vec<Option<f64>>>>,
    }

    impl gosub_render_pipeline::render::backend::RenderBackend for SceneBackend {
        fn name(&self) -> &'static str {
            "scene"
        }
        fn create_surface(
            &self,
            size: gosub_render_pipeline::render::backend::SurfaceSize,
            present: gosub_render_pipeline::render::backend::PresentMode,
        ) -> anyhow::Result<Box<dyn gosub_render_pipeline::render::backend::ErasedSurface + Send>> {
            self.surfaces.lock().push((size.width, size.height));
            self.inner.create_surface(size, present)
        }
        fn render(
            &self,
            ctx: &mut dyn gosub_render_pipeline::render::render_context::RenderContext,
            surface: &mut dyn gosub_render_pipeline::render::backend::ErasedSurface,
        ) -> anyhow::Result<()> {
            self.scales.lock().push(ctx.raster_scale());
            self.inner.render(ctx, surface)
        }
        fn snapshot(
            &self,
            surface: &mut dyn gosub_render_pipeline::render::backend::ErasedSurface,
            max_dim: u32,
        ) -> anyhow::Result<gosub_render_pipeline::render::backend::RgbaImage> {
            self.inner.snapshot(surface, max_dim)
        }
        fn external_handle(
            &self,
            surface: &mut dyn gosub_render_pipeline::render::backend::ErasedSurface,
        ) -> anyhow::Result<gosub_render_pipeline::render::backend::ExternalHandle> {
            self.inner.external_handle(surface)
        }
        fn renders_to_gpu_texture(&self) -> bool {
            true
        }
    }

    /// A pinch on a phone zooms about the fingers: the tab reports the visual viewport that
    /// gives, and composites that part of the page, larger.
    #[tokio::test]
    async fn a_pinch_zooms_the_visual_viewport() {
        use crate::events::TabCommand;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let body = "<html><body><div style='height:5000px'>written for a desktop</div></body></html>";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });

        let views = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let backend = TileCompositingBackend {
            inner: NullBackend::new(),
            views: views.clone(),
        };
        let settings = EngineConfig::builder().max_zones(1).build().unwrap();
        let mut engine: GosubEngine<crate::html::DefaultRenderConfig<TileCompositingBackend>> = GosubEngine::new(
            Some(settings),
            Arc::new(backend),
            Arc::new(DefaultCompositor::default()),
        );
        engine
            .settings()
            .set_transient("useragent.viewport.mobile", gosub_config::settings::Setting::Bool(true))
            .expect("the setting is known");
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 360,
            height: 780,
        })
        .await
        .expect("viewport");
        tab.send(TabCommand::SetDisplayScale { scale: 3.0 })
            .await
            .expect("display scale");
        tab.send(TabCommand::ResumeDrawing { fps: 60 }).await.expect("drawing");
        tab.navigate(format!("http://127.0.0.1:{port}/"))
            .await
            .expect("navigate");
        assert!(
            wait_for(&mut event_rx, |ev| matches!(
                ev,
                EngineEvent::PageScaleChanged { layout_width: 980, .. }
            ))
            .await,
            "no PageScaleChanged for a 980px layout"
        );

        // Fingers spread to twice their distance around the middle of the screen.
        tab.send(TabCommand::PinchZoom {
            focus_x: 180.0,
            focus_y: 390.0,
            factor: 2.0,
        })
        .await
        .expect("pinch");
        let fit = 360.0 / 980.0;
        let zoomed = wait_for(&mut event_rx, |ev| {
            matches!(
                ev,
                EngineEvent::VisualViewportChanged { scale, offset_x, width, .. }
                    if (scale - 2.0 * fit).abs() < 1e-9
                        // The page point under the fingers, 490px across, stays under them.
                        && (offset_x - 245.0).abs() < 1e-6
                        && (width - 490.0).abs() < 1e-6
            )
        })
        .await;
        assert!(zoomed, "no VisualViewportChanged for the pinch");

        // The frame stays the screen at the display scale, and shows the zoomed-in part.
        let composited = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let found = views
                    .lock()
                    .iter()
                    .any(|v| (v.scale - 2.0 * fit * 3.0).abs() < 1e-9 && (v.origin.0 - 245.0).abs() < 1e-6);
                if found {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(composited.is_ok(), "the zoomed view was never composited");
    }

    /// A navigation answered 204 keeps the page, and so keeps it zoomed where the user had it:
    /// the unzoom at the start of the navigation is undone.
    #[tokio::test]
    async fn a_no_content_navigation_keeps_the_zoom() {
        no_content_after(Before204::Nothing).await;
    }

    /// Also when the 204 replaced a navigation still loading, which had unzoomed the page first.
    #[tokio::test]
    async fn a_no_content_navigation_over_a_loading_one_keeps_the_zoom() {
        no_content_after(Before204::Loading).await;
    }

    /// After a failed navigation the page stays unzoomed; a 204 then keeps the zoom made since.
    #[tokio::test]
    async fn a_no_content_navigation_after_a_failed_one_keeps_the_later_zoom() {
        no_content_after(Before204::Failed).await;
    }

    enum Before204 {
        Nothing,
        Loading,
        Failed,
    }

    /// Zoom a page in by 2, do what `before` says, then navigate to a 204 and check the zoom
    /// the page is left with.
    async fn no_content_after(before: Before204) {
        use crate::events::{NavigationEvent, TabCommand};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if buf[..n].starts_with(b"GET /slow ") {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        return;
                    }
                    let response = if buf[..n].starts_with(b"GET /204 ") {
                        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string()
                    } else {
                        let body = "<html><body><div style='height:5000px'>written for a desktop</div></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    };
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });

        let backend = TileCompositingBackend {
            inner: NullBackend::new(),
            views: Arc::new(parking_lot::Mutex::new(Vec::new())),
        };
        let settings = EngineConfig::builder().max_zones(1).build().unwrap();
        let mut engine: GosubEngine<crate::html::DefaultRenderConfig<TileCompositingBackend>> = GosubEngine::new(
            Some(settings),
            Arc::new(backend),
            Arc::new(DefaultCompositor::default()),
        );
        engine
            .settings()
            .set_transient("useragent.viewport.mobile", gosub_config::settings::Setting::Bool(true))
            .expect("the setting is known");
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 360,
            height: 780,
        })
        .await
        .expect("viewport");
        tab.send(TabCommand::ResumeDrawing { fps: 60 }).await.expect("drawing");
        tab.navigate(format!("http://127.0.0.1:{port}/"))
            .await
            .expect("navigate");
        assert!(
            wait_for(&mut event_rx, |ev| matches!(
                ev,
                EngineEvent::PageScaleChanged { layout_width: 980, .. }
            ))
            .await,
            "no PageScaleChanged for a 980px layout"
        );

        tab.send(TabCommand::PinchZoom {
            focus_x: 180.0,
            focus_y: 390.0,
            factor: 2.0,
        })
        .await
        .expect("pinch");
        let zoomed = 2.0 * 360.0 / 980.0;
        assert!(
            wait_for(&mut event_rx, |ev| matches!(
                ev,
                EngineEvent::VisualViewportChanged { scale, .. } if (scale - zoomed).abs() < 1e-9
            ))
            .await,
            "no VisualViewportChanged for the pinch"
        );

        let mut zoomed = zoomed;
        match before {
            Before204::Nothing => {}
            Before204::Loading => {
                tab.navigate(format!("http://127.0.0.1:{port}/slow"))
                    .await
                    .expect("navigate");
            }
            Before204::Failed => {
                // Nothing listens on port 1.
                tab.navigate("http://127.0.0.1:1/").await.expect("navigate");
                assert!(
                    wait_for(&mut event_rx, |ev| matches!(
                        ev,
                        EngineEvent::Navigation {
                            event: NavigationEvent::Failed { .. },
                            ..
                        }
                    ))
                    .await,
                    "the navigation to port 1 did not fail"
                );
                tab.send(TabCommand::PinchZoom {
                    focus_x: 180.0,
                    focus_y: 390.0,
                    factor: 1.5,
                })
                .await
                .expect("pinch");
                zoomed = 1.5 * 360.0 / 980.0;
                assert!(
                    wait_for(&mut event_rx, |ev| matches!(
                        ev,
                        EngineEvent::VisualViewportChanged { scale, .. } if (scale - zoomed).abs() < 1e-9
                    ))
                    .await,
                    "no VisualViewportChanged for the pinch after the failure"
                );
            }
        }

        tab.navigate(format!("http://127.0.0.1:{port}/204"))
            .await
            .expect("navigate");
        // The last visual viewport the embedder hears of before the navigation ends.
        let last = tokio::time::timeout(Duration::from_secs(10), async {
            let mut last = None;
            loop {
                match event_rx.recv().await {
                    Ok(EngineEvent::VisualViewportChanged { scale, offset_x, .. }) => last = Some((scale, offset_x)),
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Cancelled { url, .. },
                        ..
                    }) if url.path() == "/204" => return last,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for the 204 to end");
        let (scale, offset_x) = last.expect("the navigation reported no visual viewport");
        assert!((scale - zoomed).abs() < 1e-9, "zoom after the 204: {scale}");
        if !matches!(before, Before204::Failed) {
            assert!((offset_x - 245.0).abs() < 1e-6, "pan after the 204: {offset_x}");
        }
    }

    /// A tab that was never asked to draw stays off the GPU, also for input that renders
    /// at once: on a Mali, drawing a page hangs the device (GOS-254).
    #[tokio::test]
    async fn input_does_not_draw_a_tab_that_is_not_drawing() {
        use crate::events::{Modifiers, NavigationEvent, TabCommand};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let body = "<html><body><input><input></body></html>";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });

        let views = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let backend = TileCompositingBackend {
            inner: NullBackend::new(),
            views: views.clone(),
        };
        let settings = EngineConfig::builder().max_zones(1).build().unwrap();
        let mut engine: GosubEngine<crate::html::DefaultRenderConfig<TileCompositingBackend>> = GosubEngine::new(
            Some(settings),
            Arc::new(backend),
            Arc::new(DefaultCompositor::default()),
        );
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        })
        .await
        .expect("viewport");
        tab.navigate(format!("http://127.0.0.1:{port}/"))
            .await
            .expect("navigate");
        assert!(
            wait_for(&mut event_rx, |ev| matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            ))
            .await,
            "the page never finished loading"
        );

        // Tab moves the focus, which renders at once.
        tab.send(TabCommand::KeyDown {
            key: "Tab".into(),
            code: "Tab".into(),
            modifiers: Modifiers::empty(),
        })
        .await
        .expect("tab key");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(views.lock().is_empty(), "a tab that is not drawing composited");

        tab.send(TabCommand::ResumeDrawing { fps: 60 }).await.expect("drawing");
        let composited = tokio::time::timeout(Duration::from_secs(10), async {
            while views.lock().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(composited.is_ok(), "the tab never composited once drawing");

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// Wait (with timeout) for an event matching `pred`; true when it arrived.
    async fn wait_for(rx: &mut broadcast::Receiver<EngineEvent>, pred: impl Fn(&EngineEvent) -> bool) -> bool {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match rx.recv().await {
                    Ok(ev) if pred(&ev) => return true,
                    Ok(_) => continue,
                    Err(_) => return false,
                }
            }
        })
        .await
        .unwrap_or(false)
    }

    /// Whether a page's icon served with `content_type` (none: no header at
    /// all) reaches the embedder as `FavIconChanged`.
    async fn favicon_delivered(content_type: Option<&'static str>) -> bool {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let icon_served = Arc::new(tokio::sync::Notify::new());
        let icon_served_srv = icon_served.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let icon_served = icon_served_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let Some(path) = req.split_whitespace().nth(1) else {
                        return;
                    };
                    let head = if path == "/icon" {
                        let ctype = content_type
                            .map(|t| format!("Content-Type: {t}\r\n"))
                            .unwrap_or_default();
                        format!("HTTP/1.1 200 OK\r\n{ctype}Content-Length: 8\r\nConnection: close\r\n\r\nPNGBYTES")
                    } else {
                        let body = "<html><head><link rel=\"icon\" href=\"/icon\"></head><body>p</body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    };
                    let _ = stream.write_all(head.as_bytes()).await;
                    if path == "/icon" {
                        icon_served.notify_one();
                    }
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.create_zone(None, services(), None).expect("zone");
        let tab = zone.create_tab(Default::default(), None).await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{port}/"))
            .await
            .expect("navigate");

        tokio::time::timeout(Duration::from_secs(10), icon_served.notified())
            .await
            .expect("the page's icon was never requested");
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Ok(EngineEvent::FavIconChanged { .. }) = event_rx.recv().await {
                    return;
                }
            }
        })
        .await
        .is_ok()
    }

    /// A page's icon served without an image Content-Type never reaches the
    /// embedder: it would hand the bytes to an image decoder.
    #[tokio::test]
    async fn a_favicon_without_an_image_type_is_dropped() {
        assert!(
            !favicon_delivered(None).await,
            "an icon without a Content-Type reached the embedder"
        );
        assert!(
            !favicon_delivered(Some("text/html")).await,
            "an icon typed text/html reached the embedder"
        );
    }

    /// The image type is matched without regard to case, as media types are.
    #[tokio::test]
    async fn a_favicon_type_is_matched_without_case() {
        assert!(
            favicon_delivered(Some("Image/PNG")).await,
            "an icon typed Image/PNG was dropped"
        );
    }

    /// Enter on a focused link goes through the same scheme check as a click:
    /// a page's link never opens an internal page.
    #[tokio::test]
    async fn enter_on_a_link_does_not_open_an_internal_page() {
        use crate::events::{Modifiers, NavigationEvent, TabCommand};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let body = "<html><body><a href=\"gosub://settings\">settings</a></body></html>";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.create_zone(None, services(), None).expect("zone");
        let tab = zone.create_tab(Default::default(), None).await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{port}/"))
            .await
            .expect("navigate");
        assert!(
            wait_for(&mut event_rx, |ev| matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            ))
            .await,
            "the page never loaded"
        );

        for key in ["Tab", "Enter"] {
            let _ = tab
                .send(TabCommand::KeyDown {
                    key: key.into(),
                    code: key.into(),
                    modifiers: Modifiers::empty(),
                })
                .await;
        }
        let opened = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Started { url, .. },
                    ..
                }) = event_rx.recv().await
                {
                    return url;
                }
            }
        })
        .await;
        assert!(opened.is_err(), "Enter on a page's gosub: link navigated: {opened:?}");
    }

    /// A server for the history-restore tests: every page is 5000 px tall, `/form` has a POST
    /// form with an autofocused field, and each request is recorded as "METHOD /path".
    async fn history_site() -> (u16, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_srv = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen = seen_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let mut words = req.split_whitespace();
                    let (Some(method), Some(path)) = (words.next(), words.next()) else {
                        return;
                    };
                    if path == "/favicon.ico" {
                        return;
                    }
                    seen.lock().push(format!("{method} {path}"));
                    if path == "/slow" {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                    }
                    if path == "/nocontent" {
                        let _ = stream
                            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    }
                    if method == "POST" && path == "/dl" {
                        let body = "<html><body>a receipt</body></html>";
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=receipt.html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(body.as_bytes()).await;
                        return;
                    }
                    if method == "POST" && path == "/sp" {
                        let _ = stream
                            .write_all(b"HTTP/1.1 303 See Other\r\nLocation: /sp\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    }
                    if method == "POST" && path == "/keep" {
                        let _ = stream
                            .write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /kept\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    }
                    if method == "POST" && path == "/prg" {
                        let _ = stream
                            .write_all(b"HTTP/1.1 303 See Other\r\nLocation: /thanks\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    }
                    let form = |action: &str| {
                        format!("<html><body><form action=\"{action}\" method=\"post\"><input name=\"q\" autofocus></form></body></html>")
                    };
                    let body = if path == "/form" {
                        form("/sent")
                    } else if path == "/prgform" {
                        form("/prg")
                    } else if path == "/selfform" {
                        form("/selfform")
                    } else if path == "/sp" {
                        form("/sp")
                    } else if path == "/keepform" {
                        form("/keep")
                    } else if path == "/dlform" {
                        form("/dl")
                    } else {
                        format!("<html><head><title>{path}</title></head><body style=\"height:5000px\">{path}</body></html>")
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });
        (port, seen)
    }

    /// Type into the autofocused field and press Enter until a navigation finishes at `want`.
    async fn submit_form(
        tab: &crate::tab::TabHandle,
        events: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
        want: &str,
    ) {
        use crate::events::{Modifiers, TabCommand};
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            tab.send(TabCommand::TextInput { text: "x".into() })
                .await
                .expect("text");
            tab.send(TabCommand::KeyDown {
                key: "Enter".into(),
                code: "Enter".into(),
                modifiers: Modifiers::empty(),
            })
            .await
            .expect("enter");
            if tokio::time::timeout(Duration::from_millis(500), finished_url(events))
                .await
                .is_ok_and(|url| url == want)
            {
                return;
            }
        }
        panic!("the form was not submitted to {want}");
    }

    /// A tab that lays out and draws, so scroll offsets are real.
    async fn drawing_tab(zone: &mut crate::zone::Zone) -> crate::tab::TabHandle {
        use crate::events::TabCommand;
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        })
        .await
        .expect("viewport");
        tab.send(TabCommand::ResumeDrawing { fps: 60 }).await.expect("drawing");
        tab
    }

    /// Wait for the next finished navigation and return its URL.
    async fn finished_url(events: &mut broadcast::Receiver<EngineEvent>) -> String {
        use crate::events::NavigationEvent;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Finished { url, .. },
                    ..
                }) = events.recv().await
                {
                    return url.to_string();
                }
            }
        })
        .await
        .expect("no navigation finished")
    }

    /// [`finished_url`] of `tab`'s navigations only: a test that opens a tab per case shares one
    /// event stream with the tabs of the cases before it.
    async fn finished_url_of(events: &mut broadcast::Receiver<EngineEvent>, tab: crate::tab::TabId) -> String {
        use crate::events::NavigationEvent;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(EngineEvent::Navigation {
                    tab_id,
                    event: NavigationEvent::Finished { url, .. },
                }) = events.recv().await
                {
                    if tab_id == tab {
                        return url.to_string();
                    }
                }
            }
        })
        .await
        .expect("no navigation finished")
    }

    /// Wait for a frame of `tab` to be drawn.
    async fn redrawn(events: &mut broadcast::Receiver<EngineEvent>, tab: crate::tab::TabId) -> bool {
        wait_for(
            events,
            |ev| matches!(ev, EngineEvent::Redraw { tab_id } if *tab_id == tab),
        )
        .await
    }

    /// Poll `tab.history()` until the current entry's scroll is `want`.
    async fn current_scroll_becomes(tab: &crate::tab::TabHandle, want: (i32, i32)) -> (i32, i32) {
        let mut seen = (0, 0);
        for _ in 0..200 {
            let history = tab.history();
            seen = history.current_entry().map(|e| e.scroll).unwrap_or_default();
            if seen == want {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        seen
    }

    /// A history saved from one tab and restored in another lands on the same entry at its
    /// scroll offset, and back and forward walk the saved tree. The shown page's offset is
    /// saved without leaving it.
    #[tokio::test]
    async fn a_restored_history_lands_on_its_entry_and_walks_the_saved_tree() {
        use crate::events::TabCommand;
        let (port, seen) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let first = drawing_tab(&mut zone).await;
        for p in ["a", "b", "c"] {
            first.navigate(page(p)).await.expect("navigate");
            assert_eq!(finished_url(&mut events).await, page(p));
        }
        first.go_back().await.expect("back");
        assert_eq!(finished_url(&mut events).await, page("b"));
        first.set_scroll(0, 700).await.expect("scroll");
        assert_eq!(current_scroll_becomes(&first, (0, 700)).await, (0, 700));
        let saved = first.history();

        let second = drawing_tab(&mut zone).await;
        seen.lock().clear();
        second
            .send(TabCommand::RestoreHistory { history: saved })
            .await
            .expect("restore");
        assert_eq!(finished_url(&mut events).await, page("b"));
        assert_eq!(current_scroll_becomes(&second, (0, 700)).await, (0, 700));
        assert!(second.can_go_back() && second.can_go_forward());

        second.go_back().await.expect("back");
        assert_eq!(finished_url(&mut events).await, page("a"));
        second.go_forward().await.expect("forward");
        assert_eq!(finished_url(&mut events).await, page("b"));
        second.go_forward().await.expect("forward");
        assert_eq!(finished_url(&mut events).await, page("c"));
        assert_eq!(*seen.lock(), ["GET /b", "GET /a", "GET /b", "GET /c"]);
        engine.shutdown().await.expect("shutdown");
    }

    /// A POST answered with a redirect (Post/Redirect/Get) ends on a page fetched with GET: it
    /// is an ordinary entry, and a restored tab goes back to it.
    #[tokio::test]
    async fn a_post_redirected_to_a_get_leaves_an_ordinary_entry() {
        use crate::events::TabCommand;
        let (port, seen) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        tab.navigate(page("prgform")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("prgform"));
        submit_form(&tab, &mut events, &page("thanks")).await;
        assert!(seen.lock().contains(&"POST /prg".to_string()));
        let saved = tab.history();
        assert!(saved.current_entry().is_some_and(|e| !e.post), "{saved:?}");

        let restored = drawing_tab(&mut zone).await;
        restored
            .send(TabCommand::RestoreHistory { history: saved })
            .await
            .expect("restore");
        assert_eq!(finished_url(&mut events).await, page("thanks"));
        engine.shutdown().await.expect("shutdown");
    }

    /// What marks an entry is the method its document was fetched with, not where the redirects
    /// went: a POST sent back to its own address with a 303 is a GET of it, a POST a 307 sends
    /// on is still a POST.
    #[tokio::test]
    async fn a_redirect_marks_an_entry_by_the_method_it_leaves() {
        let (port, seen) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        tab.navigate(page("sp")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("sp"));
        submit_form(&tab, &mut events, &page("sp")).await;
        // A copy: assert_eq! would hold the lock while it formats the message, which locks it again.
        let requests = seen.lock().clone();
        assert_eq!(requests.iter().filter(|r| *r == "GET /sp").count(), 2, "{requests:?}");
        let history = tab.history();
        assert!(history.current_entry().is_some_and(|e| !e.post), "{history:?}");

        tab.navigate(page("keepform")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("keepform"));
        submit_form(&tab, &mut events, &page("kept")).await;
        assert!(seen.lock().contains(&"POST /kept".to_string()), "{:?}", seen.lock());
        let history = tab.history();
        assert!(history.current_entry().is_some_and(|e| e.post), "{history:?}");
        engine.shutdown().await.expect("shutdown");
    }

    /// An entry holds what its last fetch got: a form posting to its own address marks the
    /// entry it replaces, and a GET of that address later clears the mark again.
    #[tokio::test]
    async fn an_entry_is_marked_by_the_fetch_that_last_filled_it() {
        let (port, seen) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        let post = |tab: &crate::tab::TabHandle| tab.history().current_entry().map(|e| e.post);

        tab.navigate(page("selfform")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("selfform"));
        submit_form(&tab, &mut events, &page("selfform")).await;
        assert!(seen.lock().contains(&"POST /selfform".to_string()));
        assert_eq!(post(&tab), Some(true));
        tab.navigate(page("selfform")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("selfform"));
        assert_eq!(post(&tab), Some(false));

        // A reload of a POST answer fetches it with GET.
        tab.navigate(page("form")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("form"));
        submit_form(&tab, &mut events, &page("sent")).await;
        assert_eq!(post(&tab), Some(true));
        tab.send(crate::events::TabCommand::Reload { ignore_cache: false })
            .await
            .expect("reload");
        assert_eq!(finished_url(&mut events).await, page("sent"));
        assert_eq!(post(&tab), Some(false));
        engine.shutdown().await.expect("shutdown");
    }

    /// While the next page loads, and before a restored offset is applied, the history keeps
    /// the offset the entry holds rather than the 0 the tab scrolls to meanwhile.
    #[tokio::test]
    async fn a_saved_scroll_offset_is_not_lost_to_a_page_still_loading() {
        use crate::events::TabCommand;
        let (port, _) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        tab.navigate(page("b")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("b"));
        tab.set_scroll(0, 700).await.expect("scroll");
        assert_eq!(current_scroll_becomes(&tab, (0, 700)).await, (0, 700));
        tab.navigate(page("slow")).await.expect("navigate");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let loading = tab.history();
        assert_eq!(loading.current_entry().map(|e| e.scroll), Some((0, 700)), "{loading:?}");

        // A tab that never draws never applies the restored offset; it keeps it.
        let blind = zone.tab_builder().create().await.expect("tab");
        blind
            .send(TabCommand::RestoreHistory { history: loading })
            .await
            .expect("restore");
        assert_eq!(finished_url(&mut events).await, page("b"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(blind.history().current_entry().map(|e| e.scroll), Some((0, 700)));
        engine.shutdown().await.expect("shutdown");
    }

    /// A load that fails shows an error page, whose offset is no entry's: the page left keeps
    /// the offset it had, after a failed link and after a failed step back, until the shell
    /// scrolls it, to the top as well.
    #[tokio::test]
    async fn a_failed_load_leaves_the_saved_offset() {
        use crate::events::{NavigationEvent, TabCommand};
        let (port, _) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let dead = "http://127.0.0.1:1/dead";
        let failed = |ev: &EngineEvent| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Failed { .. },
                    ..
                }
            )
        };
        let offset_of = |history: &crate::tab::History, path: &str| {
            (0..history.len())
                .filter_map(|i| history.entry(crate::tab::HistoryEntryId(i)))
                .find(|e| e.url.path() == path)
                .map(|e| e.scroll)
        };
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");

        let tab = drawing_tab(&mut zone).await;
        tab.navigate(page("b")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("b"));
        tab.set_scroll(0, 700).await.expect("scroll");
        assert_eq!(current_scroll_becomes(&tab, (0, 700)).await, (0, 700));
        tab.navigate(dead).await.expect("navigate");
        assert!(wait_for(&mut events, failed).await, "the load did not fail");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let history = tab.history();
        assert_eq!(offset_of(&history, "/b"), Some((0, 700)), "{history:?}");
        tab.set_scroll(0, 0).await.expect("scroll");
        assert_eq!(current_scroll_becomes(&tab, (0, 0)).await, (0, 0));

        let mut saved = crate::tab::History::default();
        saved.push(url::Url::parse(dead).expect("url"), None);
        saved.push(url::Url::parse(&page("b")).expect("url"), None);
        let back = drawing_tab(&mut zone).await;
        back.send(TabCommand::RestoreHistory { history: saved })
            .await
            .expect("restore");
        assert_eq!(finished_url(&mut events).await, page("b"));
        back.set_scroll(0, 700).await.expect("scroll");
        assert_eq!(current_scroll_becomes(&back, (0, 700)).await, (0, 700));
        back.go_back().await.expect("back");
        assert!(wait_for(&mut events, failed).await, "the step back did not fail");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let history = back.history();
        assert_eq!(offset_of(&history, "/b"), Some((0, 700)), "{history:?}");
        // The shell's page for the failure stands in for the entry; /b keeps its offset.
        back.send(TabCommand::LoadHtml {
            html: "<html><body>offline</body></html>".into(),
            base_url: dead.into(),
        })
        .await
        .expect("error page");
        assert_eq!(finished_url(&mut events).await, dead);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let history = back.history();
        assert_eq!(history.len(), 2, "{history:?}");
        assert_eq!(offset_of(&history, "/b"), Some((0, 700)), "{history:?}");
        engine.shutdown().await.expect("shutdown");
    }

    /// The shell's page standing in for `dead#x` is not the document at `dead`: going back to
    /// `dead` fetches it (and fails again) instead of treating it as a fragment step.
    #[tokio::test]
    async fn a_step_from_a_stand_in_to_its_own_document_fetches() {
        use crate::events::{NavigationEvent, TabCommand};
        let dead = "http://127.0.0.1:1/dead";
        let failed = |ev: &EngineEvent| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Failed { .. },
                    ..
                }
            )
        };
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");

        let mut saved = crate::tab::History::default();
        saved.push(url::Url::parse(dead).expect("url"), None);
        saved.push(url::Url::parse(&format!("{dead}#x")).expect("url"), None);
        let tab = drawing_tab(&mut zone).await;
        tab.send(TabCommand::RestoreHistory { history: saved })
            .await
            .expect("restore");
        assert!(wait_for(&mut events, failed).await, "the restore did not fail");
        tab.send(TabCommand::LoadHtml {
            html: "<html><body>offline</body></html>".into(),
            base_url: format!("{dead}#x"),
        })
        .await
        .expect("error page");
        assert_eq!(finished_url(&mut events).await, format!("{dead}#x"));
        tab.go_back().await.expect("back");
        assert!(wait_for(&mut events, failed).await, "the step back did not fetch");
        engine.shutdown().await.expect("shutdown");
    }

    /// A history restored while the shell's page stands in for `dead` loads `dead` again: the
    /// page shown is not the entry's document, and its scroll is not saved as the entry's.
    #[tokio::test]
    async fn a_history_restored_over_a_stand_in_fetches_its_entry() {
        use crate::events::{NavigationEvent, TabCommand};
        let dead = "http://127.0.0.1:1/dead";
        let failed = |ev: &EngineEvent| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Failed { .. },
                    ..
                }
            )
        };
        let saved = || {
            let mut saved = crate::tab::History::default();
            saved.push(url::Url::parse(dead).expect("url"), None);
            saved
        };
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");

        let tab = drawing_tab(&mut zone).await;
        tab.send(TabCommand::RestoreHistory { history: saved() })
            .await
            .expect("restore");
        assert!(wait_for(&mut events, failed).await, "the restore did not fail");
        tab.send(TabCommand::LoadHtml {
            html: "<html><body>offline</body></html>".into(),
            base_url: dead.into(),
        })
        .await
        .expect("error page");
        assert_eq!(finished_url(&mut events).await, dead);
        tab.send(TabCommand::RestoreHistory { history: saved() })
            .await
            .expect("restore");
        assert!(wait_for(&mut events, failed).await, "the second restore did not fetch");
        tab.set_scroll(0, 400).await.expect("scroll");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let history = tab.history();
        assert_eq!(history.current_entry().map(|e| e.scroll), Some((0, 0)), "{history:?}");
        engine.shutdown().await.expect("shutdown");
    }

    /// A stopped load leaves the page up: once the user scrolls it, that offset is the page's
    /// again, for going back to it and for `history()`.
    #[tokio::test]
    async fn a_page_left_up_by_a_stopped_load_saves_its_scroll_again() {
        use crate::events::{NavigationEvent, TabCommand};
        let (port, _) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");

        let tab = drawing_tab(&mut zone).await;
        tab.navigate(page("b")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("b"));
        tab.set_scroll(0, 700).await.expect("scroll");
        assert_eq!(current_scroll_becomes(&tab, (0, 700)).await, (0, 700));
        tab.navigate(page("slow")).await.expect("navigate");
        tokio::time::sleep(Duration::from_millis(200)).await;
        tab.send(TabCommand::CancelNavigation).await.expect("stop");
        let ended = |ev: &EngineEvent| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Failed { .. } | NavigationEvent::Cancelled { .. },
                    ..
                }
            )
        };
        assert!(wait_for(&mut events, ended).await, "the load did not end");
        tab.set_scroll(0, 300).await.expect("scroll");
        assert_eq!(current_scroll_becomes(&tab, (0, 300)).await, (0, 300));
        assert_eq!(tab.history().current_entry().map(|e| e.scroll), Some((0, 300)));

        tab.navigate(page("a")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("a"));
        tab.go_back().await.expect("back");
        assert_eq!(finished_url(&mut events).await, page("b"));
        assert_eq!(current_scroll_becomes(&tab, (0, 300)).await, (0, 300));
        engine.shutdown().await.expect("shutdown");
    }

    /// A fragment of a POST answer is the same document: its entry is marked too, and a
    /// restore does not ask for it with GET.
    #[tokio::test]
    async fn a_fragment_of_a_post_answer_is_marked_too() {
        use crate::events::TabCommand;
        let (port, seen) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        tab.navigate(page("form")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("form"));
        submit_form(&tab, &mut events, &page("sent")).await;
        tab.navigate(page("sent#x")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("sent#x"));
        let saved = tab.history();
        assert!(saved.current_entry().is_some_and(|e| e.post), "{saved:?}");

        seen.lock().clear();
        let restored = drawing_tab(&mut zone).await;
        restored
            .send(TabCommand::RestoreHistory { history: saved })
            .await
            .expect("restore");
        assert_eq!(finished_url(&mut events).await, page("form"));
        assert_eq!(*seen.lock(), ["GET /form"]);
        engine.shutdown().await.expect("shutdown");
    }

    /// The shell's page for a restored load that failed stands in for the entry: the entry
    /// keeps its offset and no second entry appears. Reload then asks for the entry again.
    #[tokio::test]
    async fn a_failed_restore_keeps_its_entry_under_the_error_page() {
        use crate::events::{NavigationEvent, TabCommand};
        let (port, _) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let dead = "http://127.0.0.1:1/dead";
        let failed = |ev: &EngineEvent| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Failed { .. },
                    ..
                }
            )
        };
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let mut saved = crate::tab::History::default();
        saved.push(url::Url::parse(&page("a")).expect("url"), None);
        saved.push(url::Url::parse(dead).expect("url"), Some("Dead".into()));
        saved.set_current_scroll(0, 700);

        let tab = drawing_tab(&mut zone).await;
        tab.send(TabCommand::RestoreHistory { history: saved })
            .await
            .expect("restore");
        assert!(wait_for(&mut events, failed).await, "the restored load did not fail");
        // What GTK does on every failure.
        tab.send(TabCommand::LoadHtml {
            html: "<html><head><title>Problem loading page</title></head><body>offline</body></html>".into(),
            base_url: dead.into(),
        })
        .await
        .expect("error page");
        assert_eq!(finished_url(&mut events).await, dead);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let history = tab.history();
        assert_eq!(history.len(), 2, "{history:?}");
        let entry = history.current_entry().expect("an entry");
        assert_eq!(
            (entry.url.as_str(), entry.scroll, entry.title.as_deref()),
            (dead, (0, 700), Some("Dead"))
        );

        tab.send(TabCommand::Reload { ignore_cache: false })
            .await
            .expect("reload");
        assert!(
            wait_for(&mut events, failed).await,
            "the reload did not ask for the entry"
        );
        assert_eq!(
            tab.history().current_entry().map(|e| e.url.to_string()).as_deref(),
            Some(dead)
        );
        engine.shutdown().await.expect("shutdown");
    }

    /// A stand-in shows the shell's page in the entry's place and leaves the entry's mark: the
    /// entry still holds a POST answer.
    #[tokio::test]
    async fn a_stand_in_keeps_the_entrys_post_mark() {
        use crate::events::{NavigationEvent, TabCommand};
        let (port, _) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        tab.navigate(page("form")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("form"));
        submit_form(&tab, &mut events, &page("sent")).await;
        // A failed reload of the answer, then the shell's page for it at the entry's address.
        tab.navigate("http://127.0.0.1:1/dead").await.expect("navigate");
        let failed = wait_for(&mut events, |ev| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Failed { .. },
                    ..
                }
            )
        })
        .await;
        assert!(failed, "the load did not fail");
        tab.send(TabCommand::LoadHtml {
            html: "<html><body>offline</body></html>".into(),
            base_url: page("sent"),
        })
        .await
        .expect("error page");
        assert_eq!(finished_url(&mut events).await, page("sent"));
        let history = tab.history();
        assert_eq!(history.len(), 2, "{history:?}");
        assert!(history.current_entry().is_some_and(|e| e.post), "{history:?}");
        engine.shutdown().await.expect("shutdown");
    }

    /// A reload of a page that never loaded asks for its entry, not for about:blank.
    #[tokio::test]
    async fn reloading_a_restored_tab_with_no_page_asks_for_its_entry() {
        use crate::events::{NavigationEvent, TabCommand};
        let dead = "http://127.0.0.1:1/dead";
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        let mut saved = crate::tab::History::default();
        saved.push(url::Url::parse(dead).expect("url"), None);
        let failed_at = |events: &mut tokio::sync::broadcast::Receiver<EngineEvent>| {
            let mut events = events.resubscribe();
            async move {
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if let Ok(EngineEvent::Navigation {
                            event: NavigationEvent::Failed { url, .. },
                            ..
                        }) = events.recv().await
                        {
                            return url;
                        }
                    }
                })
                .await
                .expect("a failure")
            }
        };
        // Listening before the restore: the load can fail before it is waited for.
        let first = failed_at(&mut events);
        tab.send(TabCommand::RestoreHistory { history: saved })
            .await
            .expect("restore");
        assert_eq!(first.await.as_str(), dead);
        let second = failed_at(&mut events);
        tab.send(TabCommand::Reload { ignore_cache: false })
            .await
            .expect("reload");
        assert_eq!(second.await.as_str(), dead);
        assert_eq!(
            tab.history().current_entry().map(|e| e.url.to_string()).as_deref(),
            Some(dead)
        );
        engine.shutdown().await.expect("shutdown");
    }

    /// The same with a page still up from before the restore: none of the restored entries
    /// holds it, so a reload asks for the entry, and the entry keeps its address and title.
    #[tokio::test]
    async fn reloading_a_restored_tab_over_an_old_page_asks_for_its_entry() {
        use crate::events::{NavigationEvent, TabCommand};
        let (port, _) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let dead = "http://127.0.0.1:1/dead";
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        tab.navigate(page("b")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("b"));
        let mut saved = crate::tab::History::default();
        saved.push(url::Url::parse(dead).expect("url"), Some("Dead".into()));
        let ended_at = |events: &mut tokio::sync::broadcast::Receiver<EngineEvent>| {
            let mut events = events.resubscribe();
            async move {
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        match events.recv().await {
                            Ok(EngineEvent::Navigation {
                                event: NavigationEvent::Failed { url, .. } | NavigationEvent::Finished { url, .. },
                                ..
                            }) => return url,
                            _ => continue,
                        }
                    }
                })
                .await
                .expect("an end")
            }
        };
        let first = ended_at(&mut events);
        tab.send(TabCommand::RestoreHistory { history: saved })
            .await
            .expect("restore");
        assert_eq!(first.await.as_str(), dead);
        let second = ended_at(&mut events);
        tab.send(TabCommand::Reload { ignore_cache: false })
            .await
            .expect("reload");
        assert_eq!(second.await.as_str(), dead);
        let history = tab.history();
        let entry = history.current_entry();
        assert_eq!(entry.map(|e| e.url.as_str()), Some(dead), "{history:?}");
        assert_eq!(entry.and_then(|e| e.title.as_deref()), Some("Dead"), "{history:?}");
        engine.shutdown().await.expect("shutdown");
    }

    /// A restored entry at the address of the page still up is loaded, not taken for that
    /// page: none of the restored entries holds it.
    #[tokio::test]
    async fn a_restored_entry_at_the_shown_address_is_loaded() {
        use crate::events::TabCommand;
        let (port, seen) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        tab.navigate(page("b")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("b"));
        let mut saved = crate::tab::History::default();
        saved.push(url::Url::parse(&page("b")).expect("url"), None);
        tab.send(TabCommand::RestoreHistory { history: saved })
            .await
            .expect("restore");
        assert_eq!(finished_url(&mut events).await, page("b"));
        let requests = seen.lock().clone();
        assert_eq!(requests.iter().filter(|r| *r == "GET /b").count(), 2, "{requests:?}");
        engine.shutdown().await.expect("shutdown");
    }

    /// A POST answered with a download the shell renders is a POST answer like any other.
    #[tokio::test]
    async fn a_rendered_post_download_is_marked() {
        let (port, seen) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        tab.navigate(page("dlform")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("dlform"));
        let mut offer = None;
        for _ in 0..40 {
            tab.send(crate::events::TabCommand::KeyDown {
                key: "Enter".into(),
                code: "Enter".into(),
                modifiers: crate::events::Modifiers::empty(),
            })
            .await
            .expect("enter");
            let got = tokio::time::timeout(Duration::from_millis(250), async {
                loop {
                    if let Ok(EngineEvent::DownloadRequested { offer, .. }) = events.recv().await {
                        return offer;
                    }
                }
            })
            .await;
            if let Ok(got) = got {
                offer = Some(got);
                break;
            }
        }
        let offer = offer.unwrap_or_else(|| panic!("no download offered: {:?}", seen.lock()));
        tab.render_download(offer).await.expect("render");
        assert_eq!(finished_url(&mut events).await, page("dl"));
        let history = tab.history();
        assert!(history.current_entry().is_some_and(|e| e.post), "{history:?}");
        engine.shutdown().await.expect("shutdown");
    }

    /// A restored load that ends in place (a 204) leaves the cursor where the restore put it:
    /// the page still shown is in none of the restored entries.
    #[tokio::test]
    async fn a_restored_load_that_ends_in_place_keeps_the_restored_cursor() {
        use crate::events::TabCommand;
        let (port, _) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let source = drawing_tab(&mut zone).await;
        source.navigate(page("a")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("a"));
        // A 204 makes no entry of its own; add the one a session could hold for it.
        let mut saved = source.history();
        saved.push(url::Url::parse(&page("nocontent")).expect("url"), None);

        let tab = drawing_tab(&mut zone).await;
        tab.navigate(page("x")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("x"));
        tab.send(TabCommand::RestoreHistory { history: saved })
            .await
            .expect("restore");
        tokio::time::sleep(Duration::from_millis(600)).await;
        let history = tab.history();
        assert_eq!(
            history.current_entry().map(|e| e.url.path().to_string()).as_deref(),
            Some("/nocontent"),
            "{history:?}"
        );
        engine.shutdown().await.expect("shutdown");
    }

    /// A history restored into a tab that already shows a page takes nothing from that page.
    #[tokio::test]
    async fn a_history_restored_over_a_page_keeps_its_own_offsets() {
        use crate::events::TabCommand;
        let (port, _) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let source = drawing_tab(&mut zone).await;
        source.navigate(page("a")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("a"));
        source.set_scroll(0, 55).await.expect("scroll");
        assert_eq!(current_scroll_becomes(&source, (0, 55)).await, (0, 55));
        let saved = source.history();

        let tab = drawing_tab(&mut zone).await;
        tab.navigate(page("x")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("x"));
        tab.set_scroll(0, 300).await.expect("scroll");
        assert_eq!(current_scroll_becomes(&tab, (0, 300)).await, (0, 300));
        tab.send(TabCommand::RestoreHistory { history: saved })
            .await
            .expect("restore");
        assert_eq!(finished_url(&mut events).await, page("a"));
        assert_eq!(current_scroll_becomes(&tab, (0, 55)).await, (0, 55));
        let history = tab.history();
        assert_eq!(history.len(), 1, "{history:?}");
        engine.shutdown().await.expect("shutdown");
    }

    /// The answer to a posted form is marked as one. Restored, it cannot be reached again: its
    /// body is gone, and asking for it with GET is not what the user did. A tab restored on it
    /// opens on the form instead, and back from a later page passes it by.
    #[tokio::test]
    async fn a_restored_post_answer_is_never_asked_for_again() {
        use crate::events::TabCommand;
        let (port, seen) = history_site().await;
        let page = |p: &str| format!("http://127.0.0.1:{port}/{p}");
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        tab.navigate(page("form")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("form"));
        submit_form(&tab, &mut events, &page("sent")).await;
        assert!(seen.lock().contains(&"POST /sent".to_string()));
        let on_answer = tab.history();
        assert!(on_answer.current_entry().is_some_and(|e| e.post), "{on_answer:?}");
        tab.navigate(page("after")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, page("after"));
        let after = tab.history();

        seen.lock().clear();
        let restored = drawing_tab(&mut zone).await;
        restored
            .send(TabCommand::RestoreHistory { history: on_answer })
            .await
            .expect("restore");
        assert_eq!(finished_url(&mut events).await, page("form"));
        assert!(!restored.can_go_forward(), "the answer is still reachable");

        let walked = drawing_tab(&mut zone).await;
        walked
            .send(TabCommand::RestoreHistory { history: after })
            .await
            .expect("restore");
        assert_eq!(finished_url(&mut events).await, page("after"));
        walked.go_back().await.expect("back");
        assert_eq!(finished_url(&mut events).await, page("form"));
        assert_eq!(*seen.lock(), ["GET /form", "GET /after", "GET /form"]);
        engine.shutdown().await.expect("shutdown");
    }

    /// An empty history, or one whose only page is a POST answer, loads nothing.
    #[tokio::test]
    async fn a_restored_history_with_nothing_to_show_loads_nothing() {
        use crate::events::TabCommand;
        use crate::tab::History;
        let (port, seen) = history_site().await;
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        let mut only_post = History::default();
        let entry = only_post.push(url::Url::parse(&format!("http://127.0.0.1:{port}/sent")).unwrap(), None);
        only_post.set_post(entry, true);
        for history in [History::default(), only_post] {
            tab.send(TabCommand::RestoreHistory { history }).await.expect("restore");
        }
        // Each restore says it ended, so a shell's spinner stops.
        for _ in 0..2 {
            let ended = wait_for(&mut events, |ev| {
                matches!(
                    ev,
                    EngineEvent::Navigation {
                        event: crate::events::NavigationEvent::Cancelled { .. },
                        ..
                    }
                )
            })
            .await;
            assert!(ended, "a restore with nothing to show did not end");
        }
        let loaded = tokio::time::timeout(Duration::from_millis(800), finished_url(&mut events)).await;
        assert!(loaded.is_err(), "loaded {loaded:?}");
        assert!(seen.lock().is_empty(), "{:?}", seen.lock());
        assert_eq!(tab.history().len(), 1);
        engine.shutdown().await.expect("shutdown");
    }

    /// A restore ends the load still running as cancelled, so the shell stops its spinner,
    /// even when the restored history has nothing to load.
    #[tokio::test]
    async fn a_restore_cancels_the_load_in_flight() {
        use crate::events::{NavigationEvent, TabCommand};
        let (port, _) = history_site().await;
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate(format!("http://127.0.0.1:{port}/slow"))
            .await
            .expect("navigate");
        tokio::time::sleep(Duration::from_millis(300)).await;
        tab.send(TabCommand::RestoreHistory {
            history: crate::tab::History::default(),
        })
        .await
        .expect("restore");
        let cancelled = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Cancelled { .. },
                    ..
                }) = events.recv().await
                {
                    return;
                }
            }
        })
        .await;
        assert!(cancelled.is_ok(), "no Cancelled for the load the restore replaced");
        engine.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn session_history_back_and_forward() {
        use crate::events::NavigationEvent;
        use crate::tab::HistoryEntryId;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Tiny HTTP server answering every request; records the paths it served.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = Arc::new(Mutex::new(Vec::<String>::new()));
        let served_srv = served.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let served = served_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    // A connection that closes without a request line is a fetch the
                    // engine abandoned (the next navigation cancels the last one's icon),
                    // not a page load: it must not count as one.
                    let Some(path) = req.split_whitespace().nth(1).map(str::to_string) else {
                        return;
                    };
                    if path != "/icon.png" {
                        served.lock().push(path.clone());
                    }
                    // Every page advertises the same icon; the icon itself is a fixed byte blob.
                    let (ctype, body): (&str, Vec<u8>) = if path == "/icon.png" {
                        ("image/png", b"PNGBYTES".to_vec())
                    } else {
                        (
                            "text/html",
                            format!(
                                "<html><head><title>{path}</title><link rel=\"icon\" href=\"/icon.png\"></head><body>{path}</body></html>"
                            )
                            .into_bytes(),
                        )
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        // Collect HistoryChanged snapshots until `pred` holds (or time out).
        async fn next_history(
            rx: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
            pred: impl Fn(&crate::tab::HistorySnapshot) -> bool,
        ) -> crate::tab::HistorySnapshot {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Ok(EngineEvent::Navigation {
                        event: NavigationEvent::HistoryChanged { history },
                        ..
                    }) = rx.recv().await
                    {
                        if pred(&history) {
                            return history;
                        }
                    }
                }
            })
            .await
            .expect("timed out waiting for HistoryChanged")
        }

        let a = format!("http://127.0.0.1:{port}/a");
        let b = format!("http://127.0.0.1:{port}/b");

        tab.navigate(a.clone()).await.expect("navigate a");
        let h = next_history(&mut event_rx, |h| h.entries.len() == 1).await;
        assert_eq!(h.current, Some(HistoryEntryId(0)));
        assert!(!h.can_go_back);
        assert!(h.forward.is_empty());
        assert_eq!(h.entries[0].url.as_str(), a);
        assert_eq!(h.entries[0].title.as_deref(), Some("/a"));

        // The page's <link rel=icon> is fetched through the zone fetcher and delivered as bytes.
        let favicon = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(EngineEvent::FavIconChanged { favicon, .. }) = event_rx.recv().await {
                    return favicon;
                }
            }
        })
        .await
        .expect("timed out waiting for FavIconChanged");
        assert_eq!(favicon, b"PNGBYTES");

        tab.navigate(b.clone()).await.expect("navigate b");
        let h = next_history(&mut event_rx, |h| h.entries.len() == 2).await;
        assert_eq!(h.current, Some(HistoryEntryId(1)));
        assert!(h.can_go_back);
        assert!(h.forward.is_empty());
        assert_eq!(h.entries[1].parent, Some(HistoryEntryId(0)));

        // Back: cursor moves to /a immediately, /a is refetched, /b becomes the forward entry.
        let served_before = served.lock().len();
        tab.go_back().await.expect("go back");
        let h = next_history(&mut event_rx, |h| h.current == Some(HistoryEntryId(0))).await;
        assert!(!h.can_go_back);
        assert_eq!(h.forward.len(), 1);
        assert_eq!(h.forward[0].id, HistoryEntryId(1));
        assert_eq!(h.forward[0].url.as_str(), b);
        // The traversal commits (Finished + another HistoryChanged) and still has 2 entries:
        // a traversal must not push.
        let h = next_history(&mut event_rx, |h| h.current == Some(HistoryEntryId(0))).await;
        assert_eq!(h.entries.len(), 2, "back must not create a new entry");
        for _ in 0..100 {
            if served.lock().len() > served_before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            served.lock().last().map(String::as_str),
            Some("/a"),
            "back must refetch /a"
        );

        // Forward returns to /b, again without pushing.
        tab.go_forward().await.expect("go forward");
        let h = next_history(&mut event_rx, |h| h.current == Some(HistoryEntryId(1))).await;
        assert!(h.can_go_back);
        assert!(h.forward.is_empty());
        assert_eq!(h.entries.len(), 2);
        // A traversal announces the cursor move first and again when the load commits; wait
        // for the commit so the document is loaded before navigating within it.
        let _ = next_history(&mut event_rx, |h| h.current == Some(HistoryEntryId(1))).await;

        // Fragment navigation within /b: a history entry, but no fetch.
        let served_before = served.lock().len();
        let b_frag = format!("{b}#section");
        tab.navigate(b_frag.clone()).await.expect("navigate fragment");
        let h = next_history(&mut event_rx, |h| h.entries.len() == 3).await;
        assert_eq!(h.current, Some(HistoryEntryId(2)));
        assert_eq!(h.entries[2].url.as_str(), b_frag);
        assert_eq!(h.entries[2].parent, Some(HistoryEntryId(1)));
        // Back to /b (same document): cursor moves, still no fetch.
        tab.go_back().await.expect("go back from fragment");
        let h = next_history(&mut event_rx, |h| h.current == Some(HistoryEntryId(1))).await;
        assert_eq!(h.forward[0].id, HistoryEntryId(2));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            served.lock().len(),
            served_before,
            "fragment navigation and same-document back must not refetch"
        );
        // The document's own URL without a fragment is a fresh load: HTML navigates to a
        // fragment only when the URL has one. It takes the current entry's place rather than
        // pushing another, and the forward entry stays.
        tab.navigate(b.clone()).await.expect("navigate to the current url");
        for _ in 0..100 {
            if served.lock().len() > served_before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            served.lock()[served_before..],
            ["/b".to_string()],
            "navigating to the current URL must load it again"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut last = None;
        while let Ok(event) = event_rx.try_recv() {
            if let EngineEvent::Navigation {
                event: NavigationEvent::HistoryChanged { history },
                ..
            } = event
            {
                last = Some(history);
            }
        }
        let h = last.expect("the load committed to history");
        assert_eq!(h.entries.len(), 3, "a load of the current URL pushed an entry");
        assert_eq!(h.current, Some(HistoryEntryId(1)));
        assert_eq!(h.forward.len(), 1);

        // Internal pages: served by the engine's registry (no fetch), real history entries,
        // titles from the page, `about:` alias, and embedder overrides.
        engine.internal_pages().register_html(
            "mine",
            "<html><head><title>Mine</title></head><body>custom</body></html>",
        );
        let served_before = served.lock().len();
        tab.navigate("gosub://version").await.expect("navigate internal");
        let h = next_history(&mut event_rx, |h| {
            h.entries.last().is_some_and(|e| e.url.as_str() == "gosub://version")
        })
        .await;
        assert_eq!(h.entries.last().unwrap().title.as_deref(), Some("Version"));
        tab.navigate("about:blank").await.expect("navigate about");
        let _ = next_history(&mut event_rx, |h| {
            h.entries.last().is_some_and(|e| e.url.as_str() == "about:blank")
        })
        .await;
        tab.navigate("gosub://mine").await.expect("navigate override");
        let h = next_history(&mut event_rx, |h| {
            h.entries.last().is_some_and(|e| e.url.as_str() == "gosub://mine")
        })
        .await;
        assert_eq!(h.entries.last().unwrap().title.as_deref(), Some("Mine"));
        // Back over internal pages traverses (no new entries) and still fetches nothing.
        let n = h.entries.len();
        tab.go_back().await.expect("back");
        let h = next_history(&mut event_rx, |h| {
            h.entries.last().is_some_and(|e| e.title.as_deref() == Some("Mine")) && h.forward.len() == 1
        })
        .await;
        assert_eq!(h.entries.len(), n, "back over internal pages must not push");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            served.lock().len(),
            served_before,
            "internal pages must never hit the network"
        );

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// A failed back leaves the cursor on the entry it was going to while the old page stays
    /// shown. That page linking to its own URL then pushes from the cursor; replacing would
    /// write it over the entry the user went back to.
    #[tokio::test]
    async fn a_failed_back_keeps_the_entry_it_was_going_to() {
        use crate::events::NavigationEvent;
        use crate::tab::HistoryEntryId;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Serves every page, until `fail_a` is set: from then on /a closes without an answer.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let fail_a = Arc::new(AtomicBool::new(false));
        let fail_srv = fail_a.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let fail_a = fail_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let Some(path) = req.split_whitespace().nth(1).map(str::to_string) else {
                        return;
                    };
                    if path == "/a" && fail_a.load(Ordering::SeqCst) {
                        return;
                    }
                    let body = format!("<html><head><title>{path}</title></head><body>{path}</body></html>");
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        // The last HistoryChanged once `event` has been seen.
        async fn history_after(
            rx: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
            event: impl Fn(&NavigationEvent) -> bool,
        ) -> crate::tab::HistorySnapshot {
            let mut last = None;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match rx.recv().await {
                        Ok(EngineEvent::Navigation {
                            event: NavigationEvent::HistoryChanged { history },
                            ..
                        }) => last = Some(history),
                        Ok(EngineEvent::Navigation { event: e, .. }) if event(&e) => break,
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(e) => panic!("event stream closed: {e}"),
                    }
                }
            })
            .await
            .expect("timed out waiting for the navigation");
            // A commit may report its history just after the event that ended the load.
            tokio::time::sleep(Duration::from_millis(300)).await;
            while let Ok(e) = rx.try_recv() {
                if let EngineEvent::Navigation {
                    event: NavigationEvent::HistoryChanged { history },
                    ..
                } = e
                {
                    last = Some(history);
                }
            }
            last.expect("a history snapshot")
        }
        let finished = |url: &str| {
            let url = url.to_string();
            move |e: &NavigationEvent| matches!(e, NavigationEvent::Finished { url: u, .. } if u.as_str() == url)
        };

        let a = format!("http://127.0.0.1:{port}/a");
        let b = format!("http://127.0.0.1:{port}/b");
        tab.navigate(a.clone()).await.expect("navigate a");
        history_after(&mut event_rx, finished(&a)).await;
        tab.navigate(b.clone()).await.expect("navigate b");
        let h = history_after(&mut event_rx, finished(&b)).await;
        assert_eq!(h.entries.len(), 2);

        fail_a.store(true, Ordering::SeqCst);
        tab.go_back().await.expect("go back");
        let h = history_after(&mut event_rx, |e| matches!(e, NavigationEvent::Failed { .. })).await;
        assert_eq!(
            h.current,
            Some(HistoryEntryId(0)),
            "the cursor stays where back took it"
        );

        tab.navigate(b.clone()).await.expect("navigate to the shown url");
        let h = history_after(&mut event_rx, finished(&b)).await;
        assert_eq!(h.entries[0].url.as_str(), a, "the entry back went to was overwritten");
        assert_eq!(h.entries.len(), 3);
        assert_eq!(h.current, Some(HistoryEntryId(2)));
        assert_eq!(h.entries[2].parent, Some(HistoryEntryId(0)));

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn close_zone_frees_slot_and_releases_cookies() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.json");
        let store: CookieStoreHandle = crate::cookies::JsonCookieStore::new(path.clone()).unwrap().into();

        let mut engine = engine_with_max_zones(1);
        let mut event_rx = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));

        let mut zone_services = services();
        zone_services.cookie_store = Some(store.clone());
        let mut zone = engine.zone_builder().services(zone_services).create().expect("zone");
        let zone_id = zone.id;
        let _tab = zone.tab_builder().create().await.expect("tab");

        // Store a cookie through the zone's persistent jar.
        let jar = store.jar_for(zone_id).expect("persistent jar");
        let url = url::Url::parse("https://example.com/").unwrap();
        let mut headers = http::HeaderMap::new();
        headers.append(http::header::SET_COOKIE, "sid=closed42; Path=/".parse().unwrap());
        jar.write().store_response_cookies(&url, &headers, None);

        // The single max_zones slot is taken.
        assert!(matches!(
            engine.zone_builder().services(services()).create(),
            Err(EngineError::ZoneLimitExceeded)
        ));

        engine.close_zone(zone).await;

        // ZoneClosed must have been emitted.
        let mut saw_closed = false;
        while let Ok(ev) = event_rx.try_recv() {
            if matches!(ev, EngineEvent::ZoneClosed { zone_id: z } if z == zone_id) {
                saw_closed = true;
            }
        }
        assert!(saw_closed, "expected a ZoneClosed event");

        // The slot is free again.
        let zone2 = engine
            .zone_builder()
            .services(services())
            .create()
            .expect("slot freed after close");

        // The closed zone's cookies survived on disk (release, not remove).
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(
            contents.contains("closed42"),
            "cookies must survive zone close, got: {contents}"
        );

        engine.close_zone(zone2).await;
        engine.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn create_zone_enforces_max_zones() {
        let mut engine = engine_with_max_zones(1);
        // Zones need the I/O runtime.
        let _join = tokio::spawn(engine.start().expect("start"));

        // `None` config also exercises the default_zone_config fallback.
        engine
            .zone_builder()
            .services(services())
            .create()
            .expect("first zone fits");

        let err = engine.zone_builder().services(services()).create().unwrap_err();
        assert!(matches!(err, EngineError::ZoneLimitExceeded));

        engine.shutdown().await.expect("shutdown");
    }

    /// A cookie store that cannot provision the zone's jar fails the zone: an in-memory jar in
    /// its place would take cookies the store never persists.
    #[tokio::test]
    async fn a_store_that_cannot_provision_a_jar_fails_the_zone() {
        struct Broken;
        impl crate::cookies::CookieStore for Broken {
            fn jar_for(&self, _: ZoneId) -> Option<crate::cookies::CookieJarHandle> {
                None
            }
            fn persist_zone_from_snapshot(&self, _: ZoneId, _: &crate::cookies::DefaultCookieJar) {}
            fn remove_zone(&self, _: ZoneId) {}
            fn release_zone(&self, _: ZoneId) {}
            fn persist_all(&self) {}
        }

        let mut engine = engine_with_max_zones(1);
        let _join = tokio::spawn(engine.start().expect("start"));
        // The vault provisions from the store's snapshot, not its jar: this is the in-process path.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        if engine.cookie_vault().is_some() {
            engine.shutdown().await.expect("shutdown");
            return;
        }

        let store: CookieStoreHandle = Arc::new(Broken).into();
        let err = engine.zone_builder().cookie_store(Some(store)).create().unwrap_err();
        assert!(matches!(err, EngineError::CookieStore(_)), "{err:?}");
        // No zone came of it, so the slot is still free.
        engine.zone_builder().create().expect("a zone without a store");

        engine.shutdown().await.expect("shutdown");
    }

    /// A second zone with a live zone's id is refused: it would share that zone's vault entry,
    /// cookie store and place in the zone map, and close them for both on its way out.
    #[tokio::test]
    async fn create_zone_refuses_a_live_zones_id() {
        let mut engine = engine_with_max_zones(2);
        let _join = tokio::spawn(engine.start().expect("start"));

        let id = ZoneId::new();
        let zone = engine
            .zone_builder()
            .id(id)
            .services(services())
            .create()
            .expect("first zone");
        let err = engine.zone_builder().id(id).services(services()).create().unwrap_err();
        assert!(matches!(err, EngineError::ZoneAlreadyExists));

        // Closed, the id is free again.
        engine.close_zone(zone).await;
        engine
            .zone_builder()
            .id(id)
            .services(services())
            .create()
            .expect("the id of a closed zone");

        engine.shutdown().await.expect("shutdown");
    }

    /// A started engine with one tab in a zone that has `javascript_enabled` as given.
    async fn script_tab(
        javascript_enabled: bool,
    ) -> (GosubEngine, broadcast::Receiver<EngineEvent>, crate::tab::TabHandle) {
        let mut engine = engine_with_max_zones(1);
        let events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let config = crate::zone::ZoneConfig::builder()
            .javascript_enabled(javascript_enabled)
            .build()
            .expect("zone config");
        let mut zone = engine
            .zone_builder()
            .config(config)
            .services(services())
            .create()
            .expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        (engine, events, tab)
    }

    /// Runs `source` in the tab and returns the event that answers it.
    async fn script_answer(
        tab: &crate::tab::TabHandle,
        events: &mut broadcast::Receiver<EngineEvent>,
        source: &str,
    ) -> EngineEvent {
        tab.send(crate::events::TabCommand::ExecuteScript {
            source: source.to_owned(),
        })
        .await
        .expect("send script");

        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match events.recv().await {
                    Ok(ev @ (EngineEvent::ScriptResult { .. } | EngineEvent::JavaScriptError { .. })) => return ev,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("no answer to the script")
    }

    fn script_error(answer: EngineEvent) -> (String, u32, u32) {
        match answer {
            EngineEvent::JavaScriptError {
                message, line, column, ..
            } => (message, line, column),
            other => panic!("expected JavaScriptError, got {other:?}"),
        }
    }

    #[cfg(feature = "js")]
    fn script_value(answer: EngineEvent) -> serde_json::Value {
        match answer {
            EngineEvent::ScriptResult { result, .. } => result,
            other => panic!("expected ScriptResult, got {other:?}"),
        }
    }

    /// Load `html` in an 800x600 tab, press Enter in its autofocused field, and return the
    /// `FormInvalid` that comes of it (x, y, width, height, message). A navigation fails the test.
    async fn invalid_report_for(html: &str) -> (f32, f32, f32, f32, String) {
        invalid_report_scrolled_to(html, 0).await
    }

    /// [`invalid_report_for`] with the page scrolled to `scroll_y` before the Enter.
    async fn invalid_report_scrolled_to(html: &str, scroll_y: i32) -> (f32, f32, f32, f32, String) {
        invalid_report_and_focus(html, scroll_y).await.0
    }

    /// The `FormInvalid` an Enter gives and the last `FocusChanged` (focused, editable) before
    /// it. Nothing may navigate, also for a while after the report.
    async fn invalid_report_and_focus(
        html: &str,
        scroll_y: i32,
    ) -> ((f32, f32, f32, f32, String), Option<(bool, bool)>) {
        use crate::events::{Modifiers, NavigationEvent, TabCommand};
        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        })
        .await
        .expect("viewport");
        tab.send(TabCommand::ResumeDrawing { fps: 60 }).await.expect("drawing");
        load_html(&tab, &mut events, html).await;
        if scroll_y != 0 {
            tab.send(TabCommand::SetScroll { x: 0, y: scroll_y })
                .await
                .expect("scroll");
        }
        let mut report = None;
        for _ in 0..40 {
            tab.send(TabCommand::KeyDown {
                key: "Enter".into(),
                code: "Enter".into(),
                modifiers: Modifiers::empty(),
            })
            .await
            .expect("enter");
            let mut focus = None;
            let seen = tokio::time::timeout(Duration::from_millis(250), async {
                loop {
                    match events.recv().await {
                        Ok(EngineEvent::FormInvalid {
                            x,
                            y,
                            width,
                            height,
                            message,
                            ..
                        }) => return Some((x, y, width, height, message)),
                        Ok(EngineEvent::FocusChanged { focused, editable, .. }) => focus = Some((focused, editable)),
                        Ok(EngineEvent::Navigation {
                            event: NavigationEvent::Started { url, .. },
                            ..
                        }) => panic!("the form was submitted to {url}"),
                        Ok(_) => continue,
                        Err(_) => return None,
                    }
                }
            })
            .await;
            if let Ok(Some(seen)) = seen {
                report = Some((seen, focus));
                break;
            }
        }
        // A submission would come after the report.
        let _ = tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Started { url, .. },
                        ..
                    }) => panic!("the form was submitted to {url}"),
                    Ok(_) => continue,
                    Err(_) => return,
                }
            }
        })
        .await;
        engine.shutdown().await.expect("shutdown");
        report.expect("no FormInvalid")
    }

    const FIELD: &str = "display:block;box-sizing:border-box;margin:0;width:200px;height:20px";

    /// Enter in a form whose other field is required and empty: the tab says so with
    /// `FormInvalid`, at the field, and navigates nowhere.
    #[tokio::test]
    async fn an_invalid_form_is_reported_and_not_submitted() {
        let html = format!(
            r#"<body style="margin:0"><form action="/go"><input name="q" autofocus style="{FIELD}"><input name="r" required style="{FIELD};margin-top:100px;height:30px"><button>go</button></form></body>"#
        );
        let report = invalid_report_for(&html).await;
        assert_eq!(
            report,
            (0.0, 120.0, 200.0, 30.0, "Please fill out this field.".to_string())
        );
    }

    /// The focus the report moves to the invalid field is told to the shell, before the report:
    /// it raises the on-screen keyboard for an editable control.
    #[tokio::test]
    async fn the_focus_an_invalid_report_moves_is_told() {
        let html = format!(
            r#"<body style="margin:0"><form action="/go"><input name="q" autofocus style="{FIELD}"><input type="checkbox" name="c" required><input name="r" required style="{FIELD}"><button>go</button></form></body>"#
        );
        let (report, focus) = invalid_report_and_focus(&html, 0).await;
        assert_eq!(report.4, "Please check this box if you want to proceed.");
        assert_eq!(focus, Some((true, false)));
    }

    /// A control below the viewport is scrolled to the middle of it, and the report is where
    /// it lands: page y 2020, scrolled to 2020 + 15 - 300.
    #[tokio::test]
    async fn an_invalid_control_out_of_view_is_scrolled_into_it() {
        let html = format!(
            r#"<body style="margin:0"><form action="/go"><input name="q" autofocus style="{FIELD}"><input name="r" required style="{FIELD};margin-top:2000px;height:30px"><button>go</button></form><div style="height:3000px"></div></body>"#
        );
        let report = invalid_report_for(&html).await;
        assert_eq!(
            report,
            (0.0, 285.0, 200.0, 30.0, "Please fill out this field.".to_string())
        );
    }

    /// A fixed control is in viewport px whatever the scroll: the page stays where it is and the
    /// report is where the control is drawn.
    #[tokio::test]
    async fn an_invalid_fixed_control_is_reported_where_it_is_drawn() {
        let html = format!(
            r#"<body style="margin:0"><form action="/go"><input name="q" autofocus style="{FIELD}"><input name="r" required style="{FIELD};position:fixed;top:500px;left:40px;height:30px"><button>go</button></form><div style="height:3000px"></div></body>"#
        );
        let report = invalid_report_scrolled_to(&html, 700).await;
        assert_eq!(
            report,
            (40.0, 500.0, 200.0, 30.0, "Please fill out this field.".to_string())
        );
    }

    /// A sticky control stuck to the top is in view far from its place in the flow: the page
    /// stays where it is and the report is where the control is drawn.
    #[tokio::test]
    async fn an_invalid_sticky_control_is_reported_where_it_is_drawn() {
        let html = format!(
            r#"<body style="margin:0"><form action="/go"><input name="q" autofocus style="{FIELD}"><div style="height:3000px"><input name="r" required style="{FIELD};position:sticky;top:0;height:30px"></div><button>go</button></form></body>"#
        );
        let report = invalid_report_scrolled_to(&html, 700).await;
        assert_eq!(
            report,
            (0.0, 0.0, 200.0, 30.0, "Please fill out this field.".to_string())
        );
    }

    /// A control taller than the viewport: the report is cut to the viewport.
    #[tokio::test]
    async fn an_invalid_report_stays_inside_the_viewport() {
        let html = format!(
            r#"<body style="margin:0"><form action="/go"><input name="q" autofocus style="{FIELD}"><textarea name="r" required style="{FIELD};margin-top:1000px;height:1000px"></textarea><button>go</button></form><div style="height:3000px"></div></body>"#
        );
        let (x, y, width, height, _) = invalid_report_for(&html).await;
        assert_eq!((x, y, width, height), (0.0, 0.0, 200.0, 600.0));
    }

    /// A multipart form reaches the server as `multipart/form-data` with the boundary its
    /// Content-Type names, one part per entry.
    #[tokio::test]
    async fn a_multipart_form_reaches_the_server_as_multipart() {
        use crate::events::{Modifiers, NavigationEvent, TabCommand};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let posted = std::sync::Arc::new(parking_lot::Mutex::new(None::<(String, Vec<u8>)>));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = posted.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let head_end = loop {
                        let Ok(n) = stream.read(&mut chunk).await else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let header = |name: &str| {
                        head.lines()
                            .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case(name)))
                            .map(|(_, v)| v.trim().to_string())
                    };
                    let page = if head.starts_with("POST /up ") {
                        let len: usize = header("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
                        while buf.len() < head_end + len {
                            let Ok(n) = stream.read(&mut chunk).await else { return };
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                        }
                        *seen.lock() = Some((header("content-type").unwrap_or_default(), buf[head_end..].to_vec()));
                        "<html><body>sent</body></html>".to_string()
                    } else {
                        r#"<html><body><form action="/up" method="post" enctype="multipart/form-data"><input name="q" value="x" autofocus><input type="hidden" name="h" value="a&#10;b"></form></body></html>"#.to_string()
                    };
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                        page.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });

        let mut engine = engine_with_max_zones(1);
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        })
        .await
        .expect("viewport");
        tab.send(TabCommand::ResumeDrawing { fps: 60 }).await.expect("drawing");
        tab.navigate(format!("http://127.0.0.1:{port}/form"))
            .await
            .expect("navigate");
        let loaded = wait_for(&mut events, |ev| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            )
        })
        .await;
        assert!(loaded, "the form did not load");
        // Enter in the autofocused field, until autofocus has landed and the form goes.
        for _ in 0..40 {
            if posted.lock().is_some() {
                break;
            }
            tab.send(TabCommand::KeyDown {
                key: "Enter".into(),
                code: "Enter".into(),
                modifiers: Modifiers::empty(),
            })
            .await
            .expect("enter");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let (content_type, body) = posted.lock().take().expect("nothing was posted");
        let boundary = content_type
            .strip_prefix("multipart/form-data; boundary=")
            .unwrap_or_else(|| panic!("content type {content_type}"));
        assert!(boundary.len() >= 24, "{boundary}");
        let entries = [
            ("q".to_string(), "x".to_string()),
            ("h".to_string(), "a\nb".to_string()),
        ];
        assert_eq!(
            String::from_utf8_lossy(&body),
            String::from_utf8_lossy(&crate::engine::form::multipart_body(&entries, boundary))
        );
        engine.shutdown().await.expect("shutdown");
    }

    /// A setting changes through the real navigation path only from a form on gosub://config:
    /// a web page's form aimed at it and a typed URL carrying the fields change nothing.
    #[tokio::test]
    async fn only_the_config_page_changes_a_setting() {
        use crate::events::{Modifiers, NavigationEvent, TabCommand};
        const KEY: &str = "useragent.tab.default_title";

        let mut engine = engine_with_max_zones(1);
        let settings = engine.settings().clone();
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        let enter = || TabCommand::KeyDown {
            key: "Enter".into(),
            code: "Enter".into(),
            modifiers: Modifiers::empty(),
        };

        // A web page posting the same fields the config page does.
        load_html(
            &tab,
            &mut events,
            &format!(
                r#"<form action="gosub://config" method="post"><input type="hidden" name="token" value="guess"><input type="hidden" name="key" value="{KEY}"><input name="value" value="Owned" autofocus><input type="submit"></form>"#
            ),
        )
        .await;
        for _ in 0..8 {
            tab.send(enter()).await.expect("enter");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // The address bar, with the fields in the query.
        tab.navigate(format!("gosub://config?key={KEY}&value=Owned&token=guess"))
            .await
            .expect("navigate");
        assert!(finished_url(&mut events).await.starts_with("gosub://config?"));
        assert_eq!(settings.get_string(KEY), "New Tab", "changed from outside the page");

        // The page's own form: Tab to the row's text field (the second editable control, after
        // the search box), type over it and press Enter.
        tab.navigate(format!("gosub://config?q={KEY}")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, format!("gosub://config?q={KEY}"));
        let mut editable = 0;
        for _ in 0..20 {
            tab.send(TabCommand::KeyDown {
                key: "Tab".into(),
                code: "Tab".into(),
                modifiers: Modifiers::empty(),
            })
            .await
            .expect("tab");
            let text_field = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Ok(EngineEvent::FocusChanged {
                        focused: true,
                        editable,
                        ..
                    }) = events.recv().await
                    {
                        return editable;
                    }
                }
            })
            .await
            .expect("Tab moved no focus");
            if text_field {
                editable += 1;
                if editable == 2 {
                    break;
                }
            }
        }
        assert_eq!(editable, 2, "no text field for {KEY}");
        tab.send(TabCommand::TextInput { text: "Typed".into() })
            .await
            .expect("text");
        tab.send(enter()).await.expect("enter");
        let saved = wait_for(&mut events, |ev| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            )
        })
        .await;
        assert!(saved, "the form was not submitted");
        assert_eq!(settings.get_string(KEY), "Typed");
        assert!(settings.is_overridden(KEY));

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    /// Reset works while the row's number field holds a value out of its range: a stored value
    /// from before a range was added would otherwise block the reset meant to clear it.
    #[tokio::test]
    async fn the_config_page_resets_past_an_invalid_number() {
        use crate::events::{Modifiers, NavigationEvent, TabCommand};
        use crate::Setting;
        const KEY: &str = "renderer.tab.default_fps";

        let mut engine = engine_with_max_zones(1);
        let settings = engine.settings().clone();
        settings.set(KEY, Setting::UInt(100)).expect("set");
        let mut events = engine.subscribe_events();
        let _join = tokio::spawn(engine.start().expect("start"));
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = drawing_tab(&mut zone).await;
        let key = |name: &str| TabCommand::KeyDown {
            key: name.into(),
            code: name.into(),
            modifiers: Modifiers::empty(),
        };
        let next_focus = |events: &mut broadcast::Receiver<EngineEvent>| {
            let mut events = events.resubscribe();
            async move {
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if let Ok(EngineEvent::FocusChanged {
                            focused: true,
                            editable,
                            ..
                        }) = events.recv().await
                        {
                            return editable;
                        }
                    }
                })
                .await
                .expect("Tab moved no focus")
            }
        };

        tab.navigate(format!("gosub://config?q={KEY}")).await.expect("navigate");
        assert_eq!(finished_url(&mut events).await, format!("gosub://config?q={KEY}"));
        // The row's number field is the second editable control, after the search box.
        let mut editable = 0;
        for _ in 0..20 {
            let focus = next_focus(&mut events);
            tab.send(key("Tab")).await.expect("tab");
            if focus.await {
                editable += 1;
                if editable == 2 {
                    break;
                }
            }
        }
        assert_eq!(editable, 2, "no number field for {KEY}");
        // 100 becomes 100999, past the field's max of 200.
        tab.send(TabCommand::TextInput { text: "999".into() })
            .await
            .expect("text");
        // Set, then Reset.
        for _ in 0..2 {
            let focus = next_focus(&mut events);
            tab.send(key("Tab")).await.expect("tab");
            assert!(!focus.await, "expected a button");
        }
        tab.send(key("Enter")).await.expect("enter");
        let reset = wait_for(&mut events, |ev| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            )
        })
        .await;
        assert!(reset, "the reset was not submitted");
        assert!(!settings.is_overridden(KEY));
        assert_eq!(settings.get_uint(KEY), 60);

        engine.close_zone(zone).await;
        engine.shutdown().await.expect("shutdown");
    }

    async fn load_html(tab: &crate::tab::TabHandle, events: &mut broadcast::Receiver<EngineEvent>, html: &str) {
        use crate::events::{NavigationEvent, TabCommand};

        tab.send(TabCommand::LoadHtml {
            html: html.to_owned(),
            base_url: "https://example.test/".into(),
        })
        .await
        .expect("load");
        let finished = wait_for(events, |ev| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }
            )
        })
        .await;
        assert!(finished, "the page did not load");
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn execute_script_answers_with_the_value() {
        use serde_json::json;

        let (mut engine, mut events, tab) = script_tab(true).await;

        let answer = script_answer(&tab, &mut events, "1 + 1").await;
        assert!(
            matches!(&answer, EngineEvent::ScriptResult { tab_id, .. } if *tab_id == tab.tab_id),
            "{answer:?}"
        );
        assert_eq!(script_value(answer), json!(2.0));
        assert_eq!(
            script_value(script_answer(&tab, &mut events, "({a: [1, 'b']})").await),
            json!({"a": [1, "b"]})
        );
        assert_eq!(
            script_value(script_answer(&tab, &mut events, "undefined").await),
            json!(null)
        );
        // JSON has no BigInt: its decimal text, exact
        assert_eq!(
            script_value(script_answer(&tab, &mut events, "2n ** 100n").await),
            json!("1267650600228229401496703205376")
        );

        engine.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_script_that_fails_answers_with_a_javascript_error() {
        let (mut engine, mut events, tab) = script_tab(true).await;

        let (message, line, column) = script_error(script_answer(&tab, &mut events, "var = 1").await);
        assert!(message.starts_with("SyntaxError"), "{message}");
        assert_eq!((line, column), (1, 5));

        let (message, line, column) = script_error(script_answer(&tab, &mut events, "\n  missing()").await);
        assert_eq!(message, "ReferenceError: missing is not defined");
        assert_eq!((line, column), (2, 3));

        engine.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_runaway_script_is_terminated() {
        let (mut engine, mut events, tab) = script_tab(true).await;
        engine
            .settings()
            .set_transient("scripting.max_run_ms", gosub_config::settings::Setting::UInt(200))
            .expect("setting");

        let (message, ..) = script_error(script_answer(&tab, &mut events, "for (;;) {}").await);
        assert_eq!(message, "script execution was terminated");
        // the page's scope is still there and still runs
        assert_eq!(
            script_value(script_answer(&tab, &mut events, "1 + 1").await),
            serde_json::json!(2.0)
        );

        engine.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_script_that_fills_the_heap_is_ended() {
        let (mut engine, mut events, tab) = script_tab(true).await;
        engine
            .settings()
            .set_transient(
                "scripting.heap_limit_bytes",
                gosub_config::settings::Setting::UInt(32 * 1024 * 1024),
            )
            .expect("setting");

        let hoard = "(function () { const a = []; for (;;) a.push(new Array(1000).fill(0)); })()";
        let (message, ..) = script_error(script_answer(&tab, &mut events, hoard).await);
        assert_eq!(message, "script reached the heap limit");
        // what the page's scripts kept stays in the heap, so none of them runs again
        let (message, ..) = script_error(script_answer(&tab, &mut events, "1 + 1").await);
        assert_eq!(message, "the page's scripts were ended: they reached the heap limit");
        // the next page has scripts again
        load_html(&tab, &mut events, "<html><body><p>next</p></body></html>").await;
        assert_eq!(
            script_value(script_answer(&tab, &mut events, "1 + 1").await),
            serde_json::json!(2.0)
        );

        engine.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn globals_last_as_long_as_the_document() {
        use serde_json::json;

        let (mut engine, mut events, tab) = script_tab(true).await;

        assert_eq!(
            script_value(script_answer(&tab, &mut events, "var kept = 41").await),
            json!(null)
        );
        assert_eq!(
            script_value(script_answer(&tab, &mut events, "kept + 1").await),
            json!(42.0)
        );

        load_html(&tab, &mut events, "<html><body><p>next</p></body></html>").await;
        assert_eq!(
            script_value(script_answer(&tab, &mut events, "typeof kept").await),
            json!("undefined")
        );
        // named after the document it runs in
        let stack = script_value(script_answer(&tab, &mut events, "new Error('x').stack").await);
        assert!(
            stack.as_str().is_some_and(|s| s.contains("https://example.test/:1")),
            "{stack}"
        );

        engine.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_script_on_a_page_is_ended_at_the_limit_set_after_the_load() {
        let (mut engine, mut events, tab) = script_tab(true).await;
        let set_limit = |ms| {
            engine
                .settings()
                .set_transient("scripting.max_run_ms", gosub_config::settings::Setting::UInt(ms))
                .expect("setting");
        };
        // longer than `script_answer` waits
        set_limit(600_000);
        load_html(&tab, &mut events, "<html><body><script>1</script></body></html>").await;
        set_limit(200);

        let (message, ..) = script_error(script_answer(&tab, &mut events, "for (;;) {}").await);
        assert_eq!(message, "script execution was terminated");
        assert_eq!(
            script_value(script_answer(&tab, &mut events, "document.body.tagName").await),
            serde_json::json!("BODY")
        );

        engine.shutdown().await.expect("shutdown");
    }

    /// What `script_answer` says of values, errors and order holds on a page as on a tab without
    /// a document, which runs its scripts another way.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn scripts_sent_to_a_page_answer_with_values_and_errors_in_order() {
        use crate::events::TabCommand;
        use serde_json::json;

        let (mut engine, mut events, tab) = script_tab(true).await;
        engine
            .settings()
            .set_transient(
                "scripting.heap_limit_bytes",
                gosub_config::settings::Setting::UInt(32 * 1024 * 1024),
            )
            .expect("setting");
        load_html(&tab, &mut events, "<html><body><p>page</p></body></html>").await;

        let (message, line, column) = script_error(script_answer(&tab, &mut events, "var = 1").await);
        assert!(message.starts_with("SyntaxError"), "{message}");
        assert_eq!((line, column), (1, 5));
        let (message, line, column) = script_error(script_answer(&tab, &mut events, "\n  missing()").await);
        assert_eq!(message, "ReferenceError: missing is not defined");
        assert_eq!((line, column), (2, 3));

        for n in 0..20 {
            tab.send(TabCommand::ExecuteScript { source: n.to_string() })
                .await
                .expect("send script");
        }
        // `script_answer` takes the first answer there is, which is not its own
        let mut answers = vec![script_value(script_answer(&tab, &mut events, "'last'").await)];
        for _ in 0..20 {
            let answer = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    if let Ok(answer @ EngineEvent::ScriptResult { .. }) = events.recv().await {
                        return script_value(answer);
                    }
                }
            });
            answers.push(answer.await.expect("not every script answered"));
        }
        let mut expected: Vec<_> = (0..20).map(|n| json!(f64::from(n))).collect();
        expected.push(json!("last"));
        assert_eq!(answers, expected);

        let hoard = "(function () { const a = []; for (;;) a.push(new Array(1000).fill(0)); })()";
        let (message, ..) = script_error(script_answer(&tab, &mut events, hoard).await);
        assert_eq!(message, "script reached the heap limit");
        let (message, ..) = script_error(script_answer(&tab, &mut events, "1 + 1").await);
        assert_eq!(message, "the page's scripts were ended: they reached the heap limit");

        engine.shutdown().await.expect("shutdown");
    }

    /// A fragment navigation comes after the script sent before it, as after any other command
    /// to the page.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_fragment_navigation_waits_for_the_script_sent_before_it() {
        use crate::engine::script::test_gate;
        use crate::events::{NavigationEvent, TabCommand};

        const GATE: &str = "a-fragment-navigation-waits-for-the-script";
        let _open = test_gate::OpenOnDrop(GATE);
        let (mut engine, mut events, tab) = script_tab(true).await;
        load_html(&tab, &mut events, "<html><body><p id=x>page</p></body></html>").await;
        tab.send(TabCommand::ExecuteScript {
            source: format!("console.log('gate:{GATE}'); location.hash"),
        })
        .await
        .expect("send script");
        tab.navigate("https://example.test/#x").await.expect("navigate");
        // time for the navigation to be made, if it does not wait
        tokio::time::sleep(Duration::from_millis(200)).await;
        test_gate::open(GATE);

        let mut seen = Vec::new();
        tokio::time::timeout(Duration::from_secs(20), async {
            while seen.len() < 2 {
                match events.recv().await {
                    Ok(EngineEvent::ScriptResult { result, .. }) => seen.push(format!("script {result}")),
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Started { url, .. },
                        ..
                    }) => seen.push(format!("navigation {url}")),
                    Ok(_) => {}
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("the script and the navigation");
        assert_eq!(seen, ["script \"\"", "navigation https://example.test/#x"]);

        engine.shutdown().await.expect("shutdown");
    }

    /// The errors come when the page is replaced: nobody waits for the script, which is held
    /// until they are in, or for the one behind it.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_script_that_outlives_its_page_answers_with_an_error() {
        use crate::engine::script::test_gate;
        use crate::events::TabCommand;

        const GATE: &str = "a-script-that-outlives-its-page";
        let _open = test_gate::OpenOnDrop(GATE);
        let (mut engine, mut events, tab) = script_tab(true).await;
        load_html(&tab, &mut events, "<html><body><p>first</p></body></html>").await;
        // one that is answered is not answered again
        assert_eq!(script_value(script_answer(&tab, &mut events, "1").await), 1.0);

        for source in [format!("console.log('gate:{GATE}'); 'late'"), "'later'".to_owned()] {
            tab.send(TabCommand::ExecuteScript { source })
                .await
                .expect("send script");
        }
        let held = tokio::time::timeout(Duration::from_secs(20), async {
            while test_gate::waiting(GATE) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        held.await.expect("the first script runs");
        tab.send(TabCommand::LoadHtml {
            html: "<html><body><p>next</p></body></html>".to_owned(),
            base_url: "https://example.test/next.html".into(),
        })
        .await
        .expect("load");

        for _ in 0..2 {
            let answer = tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    match events.recv().await {
                        Ok(EngineEvent::ScriptResult { result, .. }) => return Ok(result),
                        Ok(EngineEvent::JavaScriptError { message, .. }) => return Err(message),
                        Ok(_) => continue,
                        Err(e) => panic!("event stream closed: {e}"),
                    }
                }
            })
            .await
            .expect("no answer while the script is held");
            assert_eq!(answer, Err("the page was replaced while the script ran".to_owned()));
        }
        assert_eq!(test_gate::waiting(GATE), 1, "the script is still there");
        test_gate::open(GATE);

        // the page that replaced it runs scripts as any other
        assert_eq!(
            script_value(script_answer(&tab, &mut events, "1 + 1").await),
            serde_json::json!(2.0)
        );

        engine.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn console_output_reaches_the_embedder() {
        use gosub_interface::script::ConsoleLevel;

        let (mut engine, mut events, tab) = script_tab(true).await;
        let mut console = engine.subscribe_console_events();
        load_html(&tab, &mut events, "<html><body></body></html>").await;

        let source = "console.log('a', 1); console.warn('careful'); 7";
        let result = script_value(script_answer(&tab, &mut events, source).await);

        // the lines are on their stream by the time the result of the script that wrote them is
        let mut seen = Vec::new();
        while let Ok(line) = console.try_recv() {
            assert_eq!(line.tab_id, tab.tab_id);
            seen.push((line.level, line.text, line.origin));
        }

        assert_eq!(result, serde_json::json!(7.0));
        let origin = "https://example.test/".to_owned();
        assert_eq!(
            seen,
            [
                (ConsoleLevel::Log, "a 1".to_owned(), origin.clone()),
                (ConsoleLevel::Warn, "careful".to_owned(), origin),
            ]
        );

        engine.shutdown().await.expect("shutdown");
    }

    /// A page that logs more than the console stream holds loses console lines, not control
    /// events: an engine receiver that read nothing while the page ran still has its
    /// navigation from the start.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn console_flood_does_not_evict_control_events() {
        use crate::events::{NavigationEvent, TabCommand};
        use broadcast::error::{RecvError, TryRecvError};

        let (mut engine, mut events, tab) = script_tab(true).await;
        let mut idle = engine.subscribe_events();
        let mut console = engine.subscribe_console_events();
        let lines = CONSOLE_CHANNEL_CAPACITY + 1000;
        tab.send(TabCommand::LoadHtml {
            html: format!("<script>for (let i = 0; i < {lines}; i++) console.log(i)</script>"),
            base_url: "https://example.test/".into(),
        })
        .await
        .expect("load");

        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    }) => break,
                    Ok(_) | Err(RecvError::Lagged(_)) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("the page did not load");

        let mut control = Vec::new();
        loop {
            match idle.try_recv() {
                Ok(event) => control.push(event),
                Err(TryRecvError::Empty) => break,
                Err(e) => panic!("the control bus lost events to console output: {e}"),
            }
        }
        let navigation = |want: fn(&NavigationEvent) -> bool| {
            control
                .iter()
                .any(|e| matches!(e, EngineEvent::Navigation { event, .. } if want(event)))
        };
        assert!(
            navigation(|e| matches!(e, NavigationEvent::Started { .. })),
            "no navigation start on the control bus: {control:?}"
        );
        assert!(
            navigation(|e| matches!(e, NavigationEvent::Finished { .. })),
            "no navigation end on the control bus: {control:?}"
        );

        // the console stream dropped its oldest lines and kept the newest
        assert!(
            matches!(console.try_recv(), Err(TryRecvError::Lagged(_))),
            "{lines} lines fit in the console stream"
        );
        let mut last = None;
        while let Ok(line) = console.try_recv() {
            last = Some(line.text);
        }
        assert_eq!(last, Some((lines - 1).to_string()));

        engine.shutdown().await.expect("shutdown");
    }

    /// The URL of the tab's current history entry once it ends with `suffix`, or the last one
    /// seen.
    #[cfg(feature = "js")]
    async fn entry_url_becomes(tab: &crate::tab::TabHandle, suffix: &str) -> String {
        let mut seen = String::new();
        for _ in 0..400 {
            seen = tab
                .history()
                .current_entry()
                .map(|e| e.url.to_string())
                .unwrap_or_default();
            if seen.ends_with(suffix) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        seen
    }

    /// `history.pushState` makes entries of the same document, also from the parse: the tab's
    /// address follows them, and back (the user's or `history.back()`) moves between them
    /// without a load, the page hearing `popstate` with each entry's state.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn push_state_entries_are_traversed_in_the_document() {
        use crate::events::TabCommand;

        let (mut engine, mut events, tab) = script_tab(true).await;
        load_html(
            &tab,
            &mut events,
            "<html><body><script>
                window.log = [];
                addEventListener('popstate', e => log.push(location.search + ' ' + JSON.stringify(e.state)));
                history.pushState({ step: 1 }, '', '?step=1');
            </script></body></html>",
        )
        .await;
        assert_eq!(entry_url_becomes(&tab, "?step=1").await, "https://example.test/?step=1");
        let answer = script_answer(&tab, &mut events, "history.pushState({ step: 2 }, '', '?step=2'); 1").await;
        assert_eq!(script_value(answer), serde_json::json!(1.0));
        assert_eq!(entry_url_becomes(&tab, "?step=2").await, "https://example.test/?step=2");
        assert_eq!(tab.history().len(), 3);
        assert_eq!(
            tab.url().map(String::from).as_deref(),
            Some("https://example.test/?step=2")
        );

        tab.send(TabCommand::GoBack).await.expect("back");
        assert_eq!(entry_url_becomes(&tab, "?step=1").await, "https://example.test/?step=1");
        let answer = script_answer(&tab, &mut events, "history.back(); 1").await;
        assert_eq!(script_value(answer), serde_json::json!(1.0));
        assert_eq!(entry_url_becomes(&tab, "test/").await, "https://example.test/");

        // the same realm heard both: the document was not loaded again
        let answer = script_answer(&tab, &mut events, "log.join(' | ')").await;
        assert_eq!(script_value(answer), serde_json::json!("?step=1 {\"step\":1} |  null"));

        engine.shutdown().await.expect("shutdown");
    }

    /// Back to entries an earlier document gave a state, taken in the shown document by their
    /// URL, gives `null`: the key was made by the other document's realm.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_state_of_an_earlier_document_is_not_given_to_the_shown_one() {
        use crate::events::TabCommand;

        let (mut engine, mut events, tab) = script_tab(true).await;
        load_html(
            &tab,
            &mut events,
            "<script>history.replaceState({ who: 'first' }, '')</script>",
        )
        .await;
        tab.navigate("https://example.test/#a").await.expect("navigate");
        assert!(finished_url(&mut events).await.ends_with("#a"));
        tab.send(TabCommand::LoadHtml {
            html: "<script>
                window.log = [];
                addEventListener('popstate', e => log.push(location.hash + ' ' + JSON.stringify(e.state)));
                history.replaceState({ who: 'second' }, '');
            </script>"
                .to_owned(),
            base_url: "https://example.test/#a".into(),
        })
        .await
        .expect("load");
        assert!(finished_url(&mut events).await.ends_with("#a"));

        // the load made its own entry at #a: back twice to the first document's
        tab.send(TabCommand::GoBack).await.expect("back");
        tab.send(TabCommand::GoBack).await.expect("back");
        assert_eq!(entry_url_becomes(&tab, "test/").await, "https://example.test/");
        let answer = script_answer(
            &tab,
            &mut events,
            "log.join(' | ') + ' / ' + JSON.stringify(history.state)",
        )
        .await;
        assert_eq!(script_value(answer), serde_json::json!("#a null |  null / null"));

        engine.shutdown().await.expect("shutdown");
    }

    /// `location.replace` to a fragment replaces the current entry: the realm stays at it, so
    /// a push after it counts the entries before.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_replaced_fragment_keeps_the_realm_at_its_entry() {
        let (mut engine, mut events, tab) = script_tab(true).await;
        load_html(&tab, &mut events, "<p>page</p>").await;
        let answer = script_answer(
            &tab,
            &mut events,
            "history.pushState({ a: 1 }, '', '?1'); location.replace('#x'); history.length",
        )
        .await;
        assert_eq!(script_value(answer), serde_json::json!(2.0));
        assert_eq!(entry_url_becomes(&tab, "#x").await, "https://example.test/?1#x");
        let answer = script_answer(
            &tab,
            &mut events,
            "history.pushState({ b: 2 }, '', '?2'); history.length",
        )
        .await;
        assert_eq!(script_value(answer), serde_json::json!(3.0));
        assert_eq!(entry_url_becomes(&tab, "?2").await, "https://example.test/?2");
        assert_eq!(tab.history().len(), 3);

        engine.shutdown().await.expect("shutdown");
    }

    /// A document's scripts make at most 50 entries in the tab's history: a push past them
    /// drops the oldest, so a page that pushes in a loop cannot grow the history and back
    /// still goes to the entry before.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn pushes_past_the_cap_drop_the_oldest_entry() {
        let (mut engine, mut events, tab) = script_tab(true).await;
        load_html(&tab, &mut events, "<html><body></body></html>").await;
        let answer = script_answer(
            &tab,
            &mut events,
            "for (let i = 1; i <= 500; i++) history.pushState(null, '', '?' + i); 1",
        )
        .await;
        assert_eq!(script_value(answer), serde_json::json!(1.0));
        assert_eq!(entry_url_becomes(&tab, "?500").await, "https://example.test/?500");
        // the last 50 pushes; the page's own entry and ?1 to ?450 were dropped on the way
        assert_eq!(tab.history().len(), 50);
        let answer = script_answer(&tab, &mut events, "history.length").await;
        assert_eq!(script_value(answer), serde_json::json!(50.0));
        tab.send(crate::events::TabCommand::GoBack).await.expect("back");
        assert_eq!(entry_url_becomes(&tab, "?499").await, "https://example.test/?499");
        let first = tab.history().snapshot().entries[0].url.to_string();
        assert_eq!(first, "https://example.test/?451");

        // a push after going back drops the entry forward of it, as below the cap
        let answer = script_answer(&tab, &mut events, "history.pushState(null, '', '?c'); history.length").await;
        assert_eq!(script_value(answer), serde_json::json!(50.0));
        assert_eq!(entry_url_becomes(&tab, "?c").await, "https://example.test/?c");
        assert!(tab.history().snapshot().forward.is_empty());

        // location.hash keeps to the same cap
        let answer = script_answer(
            &tab,
            &mut events,
            "for (let i = 1; i <= 100; i++) location.hash = 'h' + i; history.length",
        )
        .await;
        assert_eq!(script_value(answer), serde_json::json!(50.0));
        assert_eq!(entry_url_becomes(&tab, "#h100").await, "https://example.test/?c#h100");
        let reachable = tab.history().snapshot();
        let mut back = 0;
        let mut entry = reachable.current;
        while let Some(parent) = entry.and_then(|id| reachable.entries[id.0].parent) {
            back += 1;
            entry = Some(parent);
        }
        assert_eq!(back, 49);

        engine.shutdown().await.expect("shutdown");
    }

    /// `location.hash` makes an entry of the document: the page hears `hashchange`, its
    /// `history.length` counts the entry, and back returns to the entry before without a load.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn location_hash_makes_an_entry_and_fires_hashchange() {
        use crate::events::TabCommand;

        let (mut engine, mut events, tab) = script_tab(true).await;
        load_html(
            &tab,
            &mut events,
            "<script>
                window.log = [];
                addEventListener('hashchange', e => log.push(e.newURL.split('#')[1] + ' ' + history.length));
            </script>",
        )
        .await;
        let answer = script_answer(&tab, &mut events, "location.hash = 'a'; history.length").await;
        assert_eq!(script_value(answer), serde_json::json!(2.0));
        assert_eq!(entry_url_becomes(&tab, "#a").await, "https://example.test/#a");
        assert_eq!(tab.history().len(), 2);

        tab.send(TabCommand::GoBack).await.expect("back");
        assert_eq!(entry_url_becomes(&tab, "test/").await, "https://example.test/");
        let answer = script_answer(&tab, &mut events, "log.join() + ' / ' + history.length + location.hash").await;
        assert_eq!(script_value(answer), serde_json::json!("a 2,undefined 2 / 2"));

        engine.shutdown().await.expect("shutdown");
    }

    /// The URL of the next navigation the tab starts.
    #[cfg(feature = "js")]
    async fn started_url(events: &mut tokio::sync::broadcast::Receiver<EngineEvent>) -> String {
        use crate::events::NavigationEvent;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Started { url, .. },
                    ..
                }) = events.recv().await
                {
                    return url.to_string();
                }
            }
        })
        .await
        .expect("no navigation started")
    }

    /// `location.href` set to another document navigates the tab; a script may take
    /// the tab where a link may, so not from the web to a file, `data:` or an internal page.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn location_href_navigates_the_tab() {
        let (mut engine, mut events, tab) = script_tab(true).await;
        load_html(
            &tab,
            &mut events,
            "<p>first</p><a id=a href='file:///etc/hostname'>a</a>",
        )
        .await;
        let answer = script_answer(
            &tab,
            &mut events,
            "setTimeout(() => { location.href = 'file:///etc/hostname'; location.replace('data:text/html,x'); \
             location.assign('about:blank'); document.getElementById('a').click(); \
             location.href = '?next'; }, 50); 1",
        )
        .await;
        assert_eq!(script_value(answer), serde_json::json!(1.0));
        // the first navigation the tab starts; the timer's comes after the answer, which
        // `script_answer` waits for
        assert_eq!(started_url(&mut events).await, "https://example.test/?next");

        engine.shutdown().await.expect("shutdown");
    }

    /// A link a script clicks sends the `Referer` the link asks for, as a pointer click on it
    /// does: none for `rel="noreferrer"`, the document's otherwise.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_link_a_script_clicks_keeps_its_referrer_policy() {
        use std::collections::HashMap;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(HashMap::<String, String>::new()));
        let captured = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = request.split(' ').nth(1).unwrap_or("").to_string();
                let link = match path.as_str() {
                    "/private" => Some(r#"<a id=a rel="nofollow noreferrer" href="/private-next">a</a>"#),
                    "/plain" => Some(r#"<a id=a href="/plain-next">a</a>"#),
                    _ => None,
                };
                let body = match link {
                    Some(link) => {
                        format!("{link}<script>setTimeout(() => document.getElementById('a').click(), 0)</script>")
                    }
                    None => {
                        captured.lock().entry(path).or_insert(request);
                        String::new()
                    }
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });

        let (mut engine, _events, tab) = script_tab(true).await;
        let referer = |path: &'static str| {
            let seen = seen.clone();
            async move {
                for _ in 0..200 {
                    if let Some(request) = seen.lock().get(path) {
                        use cow_utils::CowUtils;
                        return request
                            .cow_to_ascii_lowercase()
                            .lines()
                            .find_map(|line| line.strip_prefix("referer: ").map(str::to_string));
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                panic!("{path} was never requested");
            }
        };
        tab.navigate(format!("http://127.0.0.1:{port}/plain"))
            .await
            .expect("navigation");
        assert_eq!(
            referer("/plain-next").await,
            Some(format!("http://127.0.0.1:{port}/plain"))
        );
        tab.navigate(format!("http://127.0.0.1:{port}/private"))
            .await
            .expect("navigation");
        assert_eq!(referer("/private-next").await, None);

        engine.shutdown().await.expect("shutdown");
    }

    /// The page's images are fetched for their `load` and `error` events: the parser's at
    /// `DOMContentLoaded`, one a script makes when it gets its `src`.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn an_image_fires_load_or_error_once_it_came() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut png = Vec::new();
        image::RgbaImage::new(7, 5)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = request.split(' ').nth(1).unwrap_or("").to_string();
                let (status, kind, body): (&str, &str, Vec<u8>) = match path.as_str() {
                    "/page" => (
                        "200 OK",
                        "text/html",
                        b"<script>var seen = []</script>\
                          <img src=/pic.png onload=\"seen.push('pic ' + this.naturalWidth + 'x' + this.naturalHeight)\">\
                          <img src=/gone.png onerror=\"seen.push('gone')\">\
                          <img src=/soft.png onload=\"seen.push('soft load')\" onerror=\"seen.push('soft')\">\
                          <script>const late = new Image(); late.onload = () => seen.push('late'); \
                          late.src = '/pic.png?late'</script>"
                            .to_vec(),
                    ),
                    p if p.starts_with("/pic.png") => ("200 OK", "image/png", png.clone()),
                    // a page that is no image, with an inline svg in it
                    "/soft.png" => (
                        "200 OK",
                        "text/html",
                        b"<!DOCTYPE html><p>not found</p><svg width='3' height='3'></svg>".to_vec(),
                    ),
                    _ => ("404 Not Found", "text/plain", b"no".to_vec()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            }
        });

        let (mut engine, mut events, tab) = script_tab(true).await;
        tab.navigate(format!("http://127.0.0.1:{port}/page"))
            .await
            .expect("navigation");
        // a script sent before the page is committed runs on the one it replaces
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: crate::events::NavigationEvent::Finished { .. },
                        ..
                    }) => break,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("the page did not load");
        let mut seen = serde_json::Value::Null;
        for _ in 0..100 {
            seen = script_value(
                script_answer(
                    &tab,
                    &mut events,
                    "typeof seen === 'undefined' ? '' : seen.slice().sort().join()",
                )
                .await,
            );
            if seen == serde_json::json!("gone,late,pic 7x5,soft") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(seen, serde_json::json!("gone,late,pic 7x5,soft"));

        engine.shutdown().await.expect("shutdown");
    }

    /// The fetch that tells an image's listeners whether it came goes under the image's own
    /// referrer policy, as the fetch layout shows it from does.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn an_images_load_fetch_keeps_its_referrer_policy() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut png = Vec::new();
        image::RgbaImage::new(2, 2)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode");
        let referers = std::sync::Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let seen = std::sync::Arc::clone(&referers);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = request.split(' ').nth(1).unwrap_or("").to_string();
                let (kind, body): (&str, Vec<u8>) = if path.starts_with("/pic.png") {
                    let referer = request
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("Referer: ")
                                .or_else(|| line.strip_prefix("referer: "))
                        })
                        .unwrap_or("none")
                        .to_owned();
                    seen.lock().push(referer);
                    ("image/png", png.clone())
                } else {
                    (
                        "text/html",
                        b"<meta name=referrer content=unsafe-url>\
                          <img src=/pic.png referrerpolicy=no-referrer onload=\"window.came = true\">"
                            .to_vec(),
                    )
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            }
        });

        let (mut engine, mut events, tab) = script_tab(true).await;
        tab.navigate(format!("http://127.0.0.1:{port}/page?secret"))
            .await
            .expect("navigation");
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: crate::events::NavigationEvent::Finished { .. },
                        ..
                    }) => break,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("the page did not load");
        let mut came = serde_json::Value::Null;
        for _ in 0..100 {
            came = script_value(script_answer(&tab, &mut events, "window.came === true").await);
            if came == serde_json::json!(true) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(came, serde_json::json!(true));
        let referers = referers.lock().clone();
        assert!(!referers.is_empty());
        assert!(referers.iter().all(|referer| referer == "none"), "{referers:?}");

        engine.shutdown().await.expect("shutdown");
    }

    /// A script of a file page may take the tab to another file.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_file_page_navigates_to_another_file() {
        use crate::events::TabCommand;

        let (mut engine, mut events, tab) = script_tab(true).await;
        tab.send(TabCommand::LoadHtml {
            html: "<p>file</p>".to_owned(),
            base_url: "file:///pages/page.html".into(),
        })
        .await
        .expect("load");
        assert_eq!(finished_url(&mut events).await, "file:///pages/page.html");
        let answer = script_answer(
            &tab,
            &mut events,
            "setTimeout(() => location.href = 'other.html', 50); 1",
        )
        .await;
        assert_eq!(script_value(answer), serde_json::json!(1.0));
        assert_eq!(started_url(&mut events).await, "file:///pages/other.html");

        engine.shutdown().await.expect("shutdown");
    }

    /// A submit button a script clicks submits its form: the tab starts the request the user's
    /// click would make, from the form's controls.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_submit_button_clicked_by_a_script_submits_the_form() {
        use crate::events::{NavigationEvent, TabCommand};

        let (mut engine, mut events, tab) = script_tab(true).await;
        tab.send(TabCommand::LoadHtml {
            html: "<form action='sent.html'><input name=q value=x><button id=b>go</button></form>".to_owned(),
            base_url: "file:///pages/page.html".into(),
        })
        .await
        .expect("load");
        assert_eq!(finished_url(&mut events).await, "file:///pages/page.html");
        tab.send(TabCommand::ExecuteScript {
            source: "document.getElementById('b').click(); 1".to_owned(),
        })
        .await
        .expect("send script");
        // the submission can start before the script's answer is sent, so take both, in either
        // order (`script_answer` skips what comes before the answer)
        let (mut answer, mut url) = (None, None);
        tokio::time::timeout(Duration::from_secs(10), async {
            while answer.is_none() || url.is_none() {
                match events.recv().await {
                    Ok(ev @ (EngineEvent::ScriptResult { .. } | EngineEvent::JavaScriptError { .. })) => {
                        answer = Some(ev);
                    }
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Started { url: started, .. },
                        ..
                    }) => url = Some(started),
                    Ok(_) => {}
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("no answer to the script, or no navigation started");
        assert_eq!(script_value(answer.expect("answered")), serde_json::json!(1.0));
        assert_eq!(url.expect("started").to_string(), "file:///pages/sent.html?q=x");

        engine.shutdown().await.expect("shutdown");
    }

    /// A `file:` document may push entries that change its query and fragment: the tab makes
    /// them as the realm does, though the two URLs are not of one origin.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_file_document_pushes_an_entry_with_another_query() {
        use crate::events::TabCommand;

        let (mut engine, mut events, tab) = script_tab(true).await;
        tab.send(TabCommand::LoadHtml {
            html: "<html><body></body></html>".to_owned(),
            base_url: "file:///pages/page.html".into(),
        })
        .await
        .expect("load");
        assert_eq!(finished_url(&mut events).await, "file:///pages/page.html");
        let answer = script_answer(
            &tab,
            &mut events,
            "history.pushState(null, '', '?x=1#y'); location.href",
        )
        .await;
        assert_eq!(script_value(answer), serde_json::json!("file:///pages/page.html?x=1#y"));
        assert_eq!(entry_url_becomes(&tab, "?x=1#y").await, "file:///pages/page.html?x=1#y");
        assert_eq!(tab.history().len(), 2);

        engine.shutdown().await.expect("shutdown");
    }

    /// Loads `html` and returns what its scripts wrote to the console, then the errors they
    /// ended with, each in the order they came.
    #[cfg(feature = "js")]
    async fn page_script_output(javascript_enabled: bool, html: &str) -> Vec<String> {
        page_script_output_in(script_tab(javascript_enabled).await, javascript_enabled, html).await
    }

    /// [`page_script_output`] in a tab of [`script_tab`], for an engine set up first.
    #[cfg(feature = "js")]
    async fn page_script_output_in(
        (mut engine, mut events, tab): (GosubEngine, broadcast::Receiver<EngineEvent>, crate::tab::TabHandle),
        javascript_enabled: bool,
        html: &str,
    ) -> Vec<String> {
        use crate::events::{NavigationEvent, TabCommand};

        let mut console = engine.subscribe_console_events();
        tab.send(TabCommand::LoadHtml {
            html: html.to_owned(),
            base_url: "https://example.test/page.html".into(),
        })
        .await
        .expect("load");

        let mut errors = Vec::new();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::JavaScriptError {
                        message, line, column, ..
                    }) => errors.push(format!("{message} @{line}:{column}")),
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { .. },
                        ..
                    }) => break,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("the page did not load");

        let mut output = Vec::new();
        while let Ok(line) = console.try_recv() {
            assert_eq!(line.origin, "https://example.test/page.html");
            output.push(line.text);
        }
        output.append(&mut errors);

        // what the scripts left behind is what a later ExecuteScript sees
        if javascript_enabled {
            let left =
                script_value(script_answer(&tab, &mut events, "typeof left === 'undefined' ? null : left").await);
            if !left.is_null() {
                output.push(format!("left: {left}"));
            }
        }

        engine.shutdown().await.expect("shutdown");
        output
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn inline_scripts_run_while_the_page_is_parsed() {
        let html = "<html><head><script>console.log(1 + 1); var left = 'head'</script></head>\
                    <body><p>text</p><script>console.log('second'); left += ' body'</script></body></html>";

        assert_eq!(
            page_script_output(true, html).await,
            ["2", "second", "left: \"head body\""]
        );
    }

    /// The scripts the parse runs, and its DOMContentLoaded listeners, read the viewport the
    /// page is laid out in and the styles of what was parsed so far, the user-agent sheet's
    /// included; the size they read is the one a script reads after the load.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn scripts_read_the_viewport_and_styles_while_the_page_is_parsed() {
        let html = "<style>p { color: rgb(0, 128, 0) }</style><p id=a>x</p>\
                    <script>const show = (when) => console.log(when, innerWidth > 0, innerHeight > 0, \
                        devicePixelRatio >= 1, getComputedStyle(document.getElementById('a')).color, getComputedStyle(document.body).display, \
                        getComputedStyle(document.head).display); \
                    show('inline'); document.addEventListener('DOMContentLoaded', () => show('dcl')); \
                    const width = innerWidth, height = innerHeight; \
                    Object.defineProperty(globalThis, 'left', { get: () => width === innerWidth && height === innerHeight }); 0</script>\
                    <script>const p = document.getElementById('a'), before = getComputedStyle(p).color; \
                    document.querySelector('style').firstChild.data = 'p { color: rgb(2, 2, 2) }'; \
                    console.log('sheet', before, getComputedStyle(p).color)</script>";

        assert_eq!(
            page_script_output(true, html).await,
            [
                "inline true true true rgb(0, 128, 0) block none",
                "sheet rgb(0, 128, 0) rgb(2, 2, 2)",
                "dcl true true true rgb(2, 2, 2) block none",
                "left: true",
            ]
        );
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn page_scripts_read_and_change_the_document_as_it_is_parsed() {
        let html = "<p id=a>one</p>\
                    <script>const a = document.getElementById('a'); console.log(a.textContent);\
                    a.textContent = 'two'; var left = document.querySelectorAll('p').length</script>\
                    <p>b</p><script>console.log(a.textContent, document.querySelectorAll('p').length)</script>";

        assert_eq!(page_script_output(true, html).await, ["one", "two 2", "left: 1.0"]);
    }

    /// The document is the page's for a script sent after the load, also on a page that ran
    /// no script of its own.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn execute_script_sees_the_document_the_page_was_parsed_into() {
        use crate::events::{NavigationEvent, TabCommand};

        let (mut engine, mut events, tab) = script_tab(true).await;
        tab.send(TabCommand::LoadHtml {
            html: "<p id=a>one</p><p>two</p>".to_owned(),
            base_url: "https://example.test/page.html".into(),
        })
        .await
        .expect("load");
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Ok(EngineEvent::Navigation {
                    event: NavigationEvent::Finished { .. },
                    ..
                }) = events.recv().await
                {
                    break;
                }
            }
        })
        .await
        .expect("the page did not load");

        let answer = script_answer(
            &tab,
            &mut events,
            "document.getElementById('a').textContent + ' ' + document.querySelectorAll('p').length",
        )
        .await;
        assert_eq!(script_value(answer), serde_json::json!("one 2"));

        engine.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn an_inline_script_that_fails_is_reported_and_the_next_one_runs() {
        let html = "<html>\n<body>\n<script>\n  missing()\n</script>\n<script>console.log('after')</script>";

        assert_eq!(
            page_script_output(true, html).await,
            ["after", "ReferenceError: missing is not defined @4:3"]
        );
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn promise_jobs_of_an_inline_script_run_before_the_next_script() {
        let html = "<script>Promise.resolve().then(() => console.log('job')); console.log('script')</script>\
                    <script>console.log('next')</script>";

        assert_eq!(page_script_output(true, html).await, ["script", "job", "next"]);
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn promise_jobs_of_a_script_that_throws_run_before_the_next_script() {
        let html = "<script>Promise.resolve().then(() => console.log('job')); missing()</script>\
                    <script>console.log('next')</script>";

        assert_eq!(
            page_script_output(true, html).await,
            ["job", "next", "ReferenceError: missing is not defined @1:51"]
        );
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_script_that_threw_and_whose_promise_job_ran_away_reports_both() {
        let tab = script_tab(true).await;
        tab.0
            .settings()
            .set_transient("scripting.max_run_ms", gosub_config::settings::Setting::UInt(200))
            .expect("setting");
        let html = "<script>Promise.resolve().then(() => { for (;;) {} }); missing()</script>\
                    <script>console.log('next')</script>";

        assert_eq!(
            page_script_output_in(tab, true, html).await,
            [
                "next",
                "ReferenceError: missing is not defined @1:48",
                "script execution was terminated @0:0"
            ]
        );
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_runaway_promise_job_is_terminated() {
        let (mut engine, mut events, tab) = script_tab(true).await;
        engine
            .settings()
            .set_transient("scripting.max_run_ms", gosub_config::settings::Setting::UInt(200))
            .expect("setting");

        let spin = "Promise.resolve().then(() => { for (;;) {} }); 1";
        let (message, ..) = script_error(script_answer(&tab, &mut events, spin).await);
        assert_eq!(message, "script execution was terminated");
        assert_eq!(
            script_value(script_answer(&tab, &mut events, "1 + 1").await),
            serde_json::json!(2.0)
        );

        engine.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_runaway_promise_job_of_a_script_that_threw_is_reported_as_terminated() {
        let (mut engine, mut events, tab) = script_tab(true).await;
        engine
            .settings()
            .set_transient("scripting.max_run_ms", gosub_config::settings::Setting::UInt(200))
            .expect("setting");

        let spin = "Promise.resolve().then(() => { for (;;) {} }); missing()";
        let (message, ..) = script_error(script_answer(&tab, &mut events, spin).await);
        assert_eq!(message, "script execution was terminated");

        engine.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn the_promise_jobs_of_a_script_that_was_ended_never_run() {
        let (mut engine, mut events, tab) = script_tab(true).await;
        engine
            .settings()
            .set_transient("scripting.max_run_ms", gosub_config::settings::Setting::UInt(200))
            .expect("setting");

        // one that loops is not charged to the next script
        let spin = "Promise.resolve().then(() => { for (;;) {} }); for (;;) {}";
        let (message, ..) = script_error(script_answer(&tab, &mut events, spin).await);
        assert_eq!(message, "script execution was terminated");
        assert_eq!(script_value(script_answer(&tab, &mut events, "1 + 1").await), 2.0);

        // nor does one that would change the page run later
        let mark = "globalThis.seen = 0; Promise.resolve().then(() => { seen = 1 }); for (;;) {}";
        let (message, ..) = script_error(script_answer(&tab, &mut events, mark).await);
        assert_eq!(message, "script execution was terminated");
        assert_eq!(script_value(script_answer(&tab, &mut events, "1").await), 1.0);
        assert_eq!(script_value(script_answer(&tab, &mut events, "seen").await), 0.0);

        engine.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_reaction_of_a_script_that_was_ended_runs_on_the_time_of_the_script_that_settles_it() {
        let (mut engine, mut events, tab) = script_tab(true).await;
        engine
            .settings()
            .set_transient("scripting.max_run_ms", gosub_config::settings::Setting::UInt(200))
            .expect("setting");

        let pending = "globalThis.p = new Promise(r => { globalThis.settle = r }); \
                       p.then(() => { for (;;) {} }); for (;;) {}";
        let (message, ..) = script_error(script_answer(&tab, &mut events, pending).await);
        assert_eq!(message, "script execution was terminated");
        let (message, ..) = script_error(script_answer(&tab, &mut events, "settle()").await);
        assert_eq!(message, "script execution was terminated");
        assert_eq!(script_value(script_answer(&tab, &mut events, "1 + 1").await), 2.0);

        engine.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "js")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn scripts_run_and_answer_in_the_order_they_were_sent() {
        let (mut engine, mut events, tab) = script_tab(true).await;

        for n in 0..40 {
            tab.send(crate::events::TabCommand::ExecuteScript { source: n.to_string() })
                .await
                .expect("send script");
        }

        let mut answers = Vec::new();
        tokio::time::timeout(Duration::from_secs(20), async {
            while answers.len() < 40 {
                match events.recv().await {
                    Ok(EngineEvent::ScriptResult { result, .. }) => answers.push(result),
                    Ok(EngineEvent::JavaScriptError { message, .. }) => panic!("script failed: {message}"),
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("not every script answered");

        let expected: Vec<serde_json::Value> = (0..40).map(|n| serde_json::json!(f64::from(n))).collect();
        assert_eq!(answers, expected);

        engine.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn inline_scripts_do_not_run_with_javascript_disabled() {
        let html = "<script>console.log('ran')</script><noscript><p>off</p></noscript>";

        assert_eq!(page_script_output(false, html).await, [] as [&str; 0]);
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_runaway_inline_script_is_terminated_and_the_page_loads() {
        use crate::events::TabCommand;

        let (mut engine, mut events, tab) = script_tab(true).await;
        engine
            .settings()
            .set_transient("scripting.max_run_ms", gosub_config::settings::Setting::UInt(200))
            .expect("setting");
        tab.send(TabCommand::LoadHtml {
            html: "<script>for (;;) {}</script><script>var after = 1</script>".to_owned(),
            base_url: "https://example.test/".into(),
        })
        .await
        .expect("load");

        let (message, ..) = script_error(
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    match events.recv().await {
                        Ok(ev @ EngineEvent::JavaScriptError { .. }) => return ev,
                        Ok(_) => continue,
                        Err(e) => panic!("event stream closed: {e}"),
                    }
                }
            })
            .await
            .expect("the script was not terminated"),
        );
        assert_eq!(message, "script execution was terminated");
        // the parse went on to the second script, and the page committed
        let finished = wait_for(&mut events, |ev| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: crate::events::NavigationEvent::Finished { .. },
                    ..
                }
            )
        })
        .await;
        assert!(finished, "the page did not load");
        assert_eq!(
            script_value(script_answer(&tab, &mut events, "after").await),
            serde_json::json!(1.0)
        );

        engine.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn an_inline_script_that_fills_the_heap_is_ended_and_the_page_loads() {
        let (mut engine, mut events, tab) = script_tab(true).await;
        engine
            .settings()
            .set_transient(
                "scripting.heap_limit_bytes",
                gosub_config::settings::Setting::UInt(32 * 1024 * 1024),
            )
            .expect("setting");
        tab.send(crate::events::TabCommand::LoadHtml {
            html: "<script>(function () { const a = []; for (;;) a.push(new Array(1000).fill(0)); })()</script>\
                   <script>var after = 1</script>"
                .to_owned(),
            base_url: "https://example.test/".into(),
        })
        .await
        .expect("load");

        let (message, ..) = script_error(
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    match events.recv().await {
                        Ok(ev @ EngineEvent::JavaScriptError { .. }) => return ev,
                        Ok(_) => continue,
                        Err(e) => panic!("event stream closed: {e}"),
                    }
                }
            })
            .await
            .expect("the script was not ended"),
        );
        assert_eq!(message, "script reached the heap limit");
        let finished = wait_for(&mut events, |ev| {
            matches!(
                ev,
                EngineEvent::Navigation {
                    event: crate::events::NavigationEvent::Finished { .. },
                    ..
                }
            )
        })
        .await;
        assert!(finished, "the page did not load");
        // the scripts after it are not run
        let (message, ..) = script_error(script_answer(&tab, &mut events, "after").await);
        assert_eq!(message, "the page's scripts were ended: they reached the heap limit");

        engine.shutdown().await.expect("shutdown");
    }

    /// A page whose parse is held up by a script is replaced: nothing of the first page is
    /// left in the one that replaced it, or runs after it. The script is held at a test gate
    /// until the replacement has started, so no time limit decides the order.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_page_replaced_while_its_script_runs_leaves_nothing_behind() {
        use crate::engine::script::test_gate;
        use crate::events::{NavigationEvent, TabCommand};

        const GATE: &str = "a-page-replaced-while-its-script-runs";
        let _release = test_gate::OpenOnDrop(GATE);
        let (mut engine, mut events, tab) = script_tab(true).await;
        let mut console = engine.subscribe_console_events();
        // far longer than the test: the gate ends the script, not the limit
        engine
            .settings()
            .set_transient("scripting.max_run_ms", gosub_config::settings::Setting::UInt(600_000))
            .expect("setting");
        tab.send(TabCommand::LoadHtml {
            html: format!(
                "<script>var first = 1; console.log('gate:{GATE}')</script>\
                 <script>console.log('first page')</script>"
            ),
            base_url: "https://example.test/first.html".into(),
        })
        .await
        .expect("load");
        let entered = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match console.recv().await {
                    Ok(line) if line.text == format!("gate:{GATE}") => return true,
                    Ok(_) => continue,
                    Err(_) => return false,
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(entered, "the first page's script did not start");

        tab.send(TabCommand::LoadHtml {
            html: "<script>var second = 2</script>".to_owned(),
            base_url: "https://example.test/second.html".into(),
        })
        .await
        .expect("load");

        // the tab sends Started after it cancelled the first navigation
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Started { url, .. },
                        ..
                    }) if url.path() == "/second.html" => break,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("the second page did not start");
        test_gate::open(GATE);

        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::Navigation {
                        event: NavigationEvent::Finished { url, .. },
                        ..
                    }) if url.path() == "/second.html" => break,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("the second page did not load");
        tab.send(TabCommand::ExecuteScript {
            source: "typeof first + ' ' + second".to_owned(),
        })
        .await
        .expect("send script");
        let answer = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::ScriptResult { result, .. }) => return result,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("no answer to the script");
        assert_eq!(answer, serde_json::json!("undefined 2"));

        // the first page's parse runs nothing after its script. A late line would show up
        // here; a slow machine only makes the test wait longer, it cannot fail it.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut logged = Vec::new();
        while let Ok(line) = console.try_recv() {
            logged.push(line.text);
        }
        assert_eq!(logged, [] as [&str; 0]);

        engine.shutdown().await.expect("shutdown");
    }

    /// Serves `page` at `/` and `console.log('<name>')` at `/<name>.js` (404 for
    /// `/missing.js`), loads the page in a tab, and returns what its scripts logged and how
    /// often each path was requested.
    #[cfg(feature = "js")]
    async fn served_page_output(page: &'static str) -> (Vec<String>, HashMap<String, usize>) {
        served_page_output_with(page, &[], None).await
    }

    /// [`served_page_output`], with `files` served at their paths before the rest, and
    /// `ORIGIN` in the page and the files replaced by the server's origin. With `until`, it
    /// waits past the page's load for a line that starts with it.
    #[cfg(feature = "js")]
    async fn served_page_output_with(
        page: &'static str,
        files: &'static [(&'static str, &'static str)],
        until: Option<&'static str>,
    ) -> (Vec<String>, HashMap<String, usize>) {
        use crate::events::NavigationEvent;
        use cow_utils::CowUtils;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let requests = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
        let counted = requests.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let counted = counted.clone();
                let origin = origin.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let Some(path) = req.split_whitespace().nth(1).map(str::to_owned) else {
                        return;
                    };
                    *counted.lock().entry(path.clone()).or_default() += 1;

                    let script = path.strip_prefix('/').and_then(|p| p.strip_suffix(".js"));
                    let file = files.iter().find(|(served, _)| *served == path);
                    let (status, ctype, body) = match script {
                        _ if file.is_some() => (
                            "200 OK",
                            "text/javascript",
                            file.map(|(_, body)| body.cow_replace("ORIGIN", &origin).into_owned())
                                .unwrap_or_default(),
                        ),
                        Some("missing") => ("404 Not Found", "text/plain", "gone".to_owned()),
                        // one with a byte order mark, which is not part of the script
                        Some("bom") => ("200 OK", "text/javascript", "\u{feff}console.log('bom')".to_owned()),
                        Some(name) => ("200 OK", "text/javascript", format!("console.log('{name}')")),
                        None if path == "/" => {
                            ("200 OK", "text/html", page.cow_replace("ORIGIN", &origin).into_owned())
                        }
                        None => ("404 Not Found", "text/plain", "gone".to_owned()),
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });

        let (mut engine, mut events, tab) = script_tab(true).await;
        let mut console = engine.subscribe_console_events();
        tab.navigate(format!("http://127.0.0.1:{port}/"))
            .await
            .expect("navigate");

        // a line is from the script that wrote it; a listener's ("page ...") carries the URL
        // of the script that ran last
        let take = |output: &mut Vec<String>, line: ConsoleMessage| {
            let (text, origin) = (line.text, line.origin);
            let file = origin.rsplit('/').next().unwrap_or_default();
            assert!(
                file.is_empty() || file == format!("{text}.js") || text.starts_with("page "),
                "{text} logged from {origin}"
            );
            output.push(text);
        };
        let mut output: Vec<String> = Vec::new();
        let mut loaded = false;
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let waited = until.is_none_or(|until| output.iter().any(|line| line.starts_with(until)));
                if loaded && waited {
                    break;
                }
                tokio::select! {
                    line = console.recv() => match line {
                        Ok(line) => take(&mut output, line),
                        Err(e) => panic!("console stream closed: {e}"),
                    },
                    event = events.recv() => match event {
                        Ok(EngineEvent::Navigation {
                            event: NavigationEvent::Finished { .. },
                            ..
                        }) => loaded = true,
                        Ok(_) => continue,
                        Err(e) => panic!("event stream closed: {e}"),
                    },
                }
            }
        })
        .await
        .expect("the page did not load");

        while let Ok(line) = console.try_recv() {
            take(&mut output, line);
        }

        engine.shutdown().await.expect("shutdown");
        let requests = requests.lock().clone();
        (output, requests)
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn external_scripts_run_in_order_and_are_fetched_once() {
        let page = "<html><head>\
            <script defer src=\"/defer1.js\"></script>\
            <script>console.log('inline1')</script>\
            <script src=\"/block1.js\"></script>\
            <script async src=\"/async1.js\"></script>\
            </head><body>\
            <script src=\"/missing.js\"></script>\
            <script src=\"/bom.js\"></script>\
            <script>console.log('inline2')</script>\
            <script defer src=\"/defer2.js\"></script>\
            </body></html>";

        let (output, requests) = served_page_output(page).await;

        assert_eq!(
            output,
            ["inline1", "block1", "bom", "inline2", "defer1", "async1", "defer2"]
        );
        for path in [
            "/defer1.js",
            "/block1.js",
            "/async1.js",
            "/missing.js",
            "/bom.js",
            "/defer2.js",
        ] {
            assert_eq!(requests.get(path), Some(&1), "{path}: {requests:?}");
        }
    }

    /// A parser-inserted external script fires `load` after it ran, and `error` when it
    /// could not be fetched, deferred or not.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn an_external_script_fires_load_or_error_at_its_element() {
        let page = "<script>globalThis.seen = []; \
            document.addEventListener('DOMContentLoaded', () => console.log('page ' + seen.join()))</script>\
            <script src=\"/block1.js\" onload=\"seen.push('load')\"></script>\
            <script defer src=\"/missing.js\" onerror=\"seen.push('deferred ' + event.type)\"></script>\
            <script src=\"/missing.js\" onerror=\"seen.push(event.type)\"></script>";

        let (output, _) = served_page_output(page).await;

        assert_eq!(output, ["block1", "page load,error,deferred error"]);
    }

    /// Two elements with the same `src` each run what the scan had fetched for them, which
    /// is one request: neither falls back to a fetch of its own.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_script_named_twice_is_not_fetched_again_by_the_parse() {
        let page = "<script src=\"/twice.js\"></script><script src=\"/twice.js\"></script>";

        let (output, requests) = served_page_output(page).await;

        assert_eq!(output, ["twice", "twice"]);
        assert_eq!(requests.get("/twice.js"), Some(&1), "{requests:?}");
    }

    /// The modules a module script imports, relative and absolute, run before it and once
    /// each, also the one two of them import.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_module_graph_runs_each_module_once_in_order() {
        let page = "<script>globalThis.seen = []; \
            document.addEventListener('DOMContentLoaded', () => console.log('page ' + seen.join()))</script>\
            <script type=\"module\">import './mods/a.js'; import 'ORIGIN/b.js'; seen.push('inline');</script>";
        const FILES: &[(&str, &str)] = &[
            ("/mods/a.js", "import '../shared.js'; seen.push('a');"),
            ("/b.js", "import 'ORIGIN/shared.js'; seen.push('b');"),
            ("/shared.js", "seen.push('shared');"),
        ];

        let (output, requests) = served_page_output_with(page, FILES, None).await;

        assert_eq!(output, ["page shared,a,b,inline"]);
        for path in ["/mods/a.js", "/b.js", "/shared.js"] {
            assert_eq!(requests.get(path), Some(&1), "{path}: {requests:?}");
        }
    }

    /// Module scripts run after the parse with the `defer` ones, in document order; one whose
    /// import cannot be had gets `error` and the next still runs; a `nomodule` one does not.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn module_scripts_run_with_the_deferred_ones_and_nomodule_does_not() {
        let page = "<script type=\"module\" src=\"/m1.js\"></script>\
            <script defer src=\"/defer1.js\"></script>\
            <script type=\"module\" src=\"/imports-missing.js\" onerror=\"console.log('page error')\"></script>\
            <script>console.log('inline')</script>\
            <script type=\"module\" async src=\"/async1.js\"></script>\
            <script nomodule src=\"/nomodule.js\"></script><script nomodule>console.log('nomodule')</script>\
            <script type=\"module\">console.log('inline-module')</script>";
        const FILES: &[(&str, &str)] = &[("/imports-missing.js", "import './missing.js'; console.log('no');")];

        let (output, _) = served_page_output_with(page, FILES, None).await;

        assert_eq!(
            output,
            ["inline", "m1", "defer1", "page error", "async1", "inline-module"]
        );
    }

    /// `import()` loads a module after the page and settles with its namespace; a module
    /// awaits at top level and knows its own URL.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn import_loads_a_module_and_a_module_awaits_at_top_level() {
        let page = "<script type=\"module\">\
            const dynamic = await import('./dyn.js');\
            console.log('page ' + dynamic.name + ' ' + (import.meta.url === location.href));\
            </script>";
        const FILES: &[(&str, &str)] = &[("/dyn.js", "export const name = new URL(import.meta.url).pathname;")];

        let (output, _) = served_page_output_with(page, FILES, Some("page ")).await;

        assert_eq!(output, ["page /dyn.js true"]);
    }

    /// What es-module-shims does: a module's source is fetched, made a Blob, and imported from
    /// its blob URL, which imports another one.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_module_made_from_a_blob_is_imported_from_its_blob_url() {
        let page = "<script type=\"module\">\
            const dep = URL.createObjectURL(new Blob([await (await fetch('/dep.js')).text()], {type: 'text/javascript'}));\
            const main = URL.createObjectURL(new Blob([\"import { name } from '\" + dep + \"'; export default name + '!';\"]));\
            const ns = await import(main);\
            console.log('page ' + ns.default + ' ' + main.startsWith('blob:ORIGIN/'));\
            </script>";
        const FILES: &[(&str, &str)] = &[("/dep.js", "export const name = 'dep';")];

        let (output, requests) = served_page_output_with(page, FILES, Some("page ")).await;

        assert_eq!(output, ["page dep! true"]);
        assert_eq!(requests.get("/dep.js"), Some(&1), "{requests:?}");
    }

    /// A `src` the document scan does not see is fetched when the parser gets to it.
    #[cfg(feature = "js")]
    #[tokio::test]
    async fn a_script_the_scan_missed_is_fetched_by_the_parse() {
        // the scan reads the attribute as it is written, the parser as what it says
        let page = "<script src=\"/sca&#110;.js\"></script>";

        let (output, requests) = served_page_output(page).await;

        assert_eq!(output, ["scan"]);
        assert_eq!(requests.get("/scan.js"), Some(&1), "{requests:?}");
    }

    #[cfg(not(feature = "js"))]
    #[tokio::test]
    async fn execute_script_without_the_js_feature_is_an_error() {
        let (mut engine, mut events, tab) = script_tab(true).await;

        let (message, ..) = script_error(script_answer(&tab, &mut events, "1 + 1").await);
        assert!(message.contains("`js`"), "{message}");

        engine.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn nothing_runs_in_a_zone_with_javascript_disabled() {
        let (mut engine, mut events, tab) = script_tab(false).await;

        let (message, line, column) = script_error(script_answer(&tab, &mut events, "1 + 1").await);
        assert_eq!(message, "JavaScript is disabled");
        assert_eq!((line, column), (0, 0));

        engine.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn nothing_runs_with_javascript_disabled_engine_wide() {
        let (mut engine, mut events, tab) = script_tab(true).await;
        engine
            .settings()
            .set_transient(
                "scripting.javascript_enabled",
                gosub_config::settings::Setting::Bool(false),
            )
            .expect("setting");

        let (message, ..) = script_error(script_answer(&tab, &mut events, "1 + 1").await);
        assert_eq!(message, "JavaScript is disabled");

        engine.shutdown().await.expect("shutdown");
    }

    /// Whether the first thing Tab focuses is editable, in a page whose only link is inside
    /// `<noscript>` and is followed by a text field.
    async fn first_focus_is_editable(javascript_enabled: bool) -> bool {
        use crate::events::TabCommand;

        let (mut engine, mut events, tab) = script_tab(javascript_enabled).await;
        tab.send(TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 640,
            height: 480,
        })
        .await
        .expect("viewport");
        load_html(
            &tab,
            &mut events,
            "<html><body><noscript><a href=\"/plain\">plain</a></noscript><input type=\"text\"></body></html>",
        )
        .await;

        tab.send(TabCommand::KeyDown {
            key: "Tab".into(),
            code: "Tab".into(),
            modifiers: crate::engine::events::Modifiers::empty(),
        })
        .await
        .expect("tab key");
        let editable = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::FocusChanged {
                        focused: true,
                        editable,
                        ..
                    }) => return editable,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream closed: {e}"),
                }
            }
        })
        .await
        .expect("nothing got focus");

        engine.shutdown().await.expect("shutdown");
        editable
    }

    /// `javascript_enabled` reaches the parser: `<noscript>` holds markup only when scripts
    /// do not run.
    #[tokio::test]
    async fn noscript_content_is_markup_only_with_javascript_disabled() {
        assert!(first_focus_is_editable(true).await, "the link in <noscript> took focus");
        assert!(
            !first_focus_is_editable(false).await,
            "the link in <noscript> was skipped"
        );
    }
}
