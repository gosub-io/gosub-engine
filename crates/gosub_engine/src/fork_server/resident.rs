//! The resident renderer: a forked, confined child that stays alive and
//! renders for every tab of one (zone, site) until its last tab closes.
//!
//! Each tab's page is retained after `Navigate` (see
//! [`renderer::RetainedPage`]), so a `Scroll` only tiles, paints and
//! rasterizes what came into the raster window - no parse, no layout.

use crate::fork_server::loader::ForkedResourceLoader;
use crate::fork_server::protocol::{
    Effect, FromRenderer, HitRegion, PageSummary, ScriptReport, TileHeader, ToRenderer,
};
use crate::fork_server::renderer::{self, RenderedTile, RetainedPage};
use crate::fork_server::scripts::{LoaderScripts, PageScripts};
use crate::html::RenderConfiguration;
use gosub_interface::font_system::FontSystem;
use gosub_ipc::Endpoint;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::os::fd::AsRawFd;
use std::sync::Arc;

/// Decoded media a resident renderer keeps between pages. Above this, a new
/// page starts with an empty media cache; the broker still holds the bytes.
const MEDIA_CACHE_BUDGET: usize = 64 * 1024 * 1024;

/// Retained pages one renderer holds at once. A heavy site with many tabs
/// would otherwise stack a laid-out page per tab until the process's memory
/// limit kills it; past the cap the least recently used tab's page is let go
/// of, and its next scroll comes back empty - which makes the broker render
/// it afresh.
const MAX_RETAINED_PAGES: usize = 3;

/// The longest one request may run before this process ends itself with
/// `SIGALRM`. The broker gives up on a render well before (and replaces the
/// process), but it holds only a socket: nothing on its side can end a
/// renderer spinning in layout, which would otherwise burn a core at its
/// memory limit until the engine exits. Same bound as a one-shot render.
const REQUEST_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

/// The longest one input pass may run: a keystroke that takes longer than
/// this on a retained page is a wedged renderer, not a slow one. Re-armed
/// over [`REQUEST_DEADLINE`] for `Input` only.
const INPUT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// One incremental request, bound to run against a tab's retained page.
type PagePass<C> = Box<dyn FnOnce(&mut RetainedPage<C>) -> renderer::RenderPass>;

/// This renderer's `ps` name: `renderer-<6 hex>`, drawn once per process.
/// Deliberately not the site or tab: the process list is visible to every
/// user on the machine, and what a renderer renders is not their business.
pub(super) fn comm() -> String {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        let id = uuid::Uuid::new_v4().simple().to_string();
        format!("renderer-{}", &id[..6])
    })
    .clone()
}

/// The cmdline to go with [`comm`].
pub(super) fn title() -> String {
    format!("gosub: {}", comm())
}

/// Serve [`ToRenderer`] requests over `link` until told to stop or the link
/// closes. Runs in a forked child that has already confined itself; never
/// returns, since a forked child must leave through `exit_now`.
pub fn serve<C: RenderConfiguration>(
    link: Endpoint,
    fonts: C::FontSystem,
    media_store: Arc<gosub_render_pipeline::common::media::MediaStore>,
    forked_loader: Arc<ForkedResourceLoader>,
    label: &str,
) -> ! {
    // Shared between the loader (mid-render round trips) and the request
    // loop - safe because this process is single-threaded and strictly
    // alternates: nothing else touches the link while a render runs.
    let link = Arc::new(Mutex::new(link));
    forked_loader.connect(Arc::clone(&link));
    let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(fonts));
    let _ = label; // the pool's key; the process is named after itself
    let comm = comm();

    let mut pages: HashMap<String, RetainedPage<C>> = HashMap::new();
    // The media store's partition for each tab's document: the store is shared by every tab
    // of the site, and one document's answer for a URL is not another's.
    let mut documents: HashMap<String, u64> = HashMap::new();
    // The script host of each tab's document, for as long as its page is retained.
    let mut scripts: HashMap<String, PageScripts> = HashMap::new();
    // Tab names, most recently used last; parallel to `pages`.
    let mut recent: Vec<String> = Vec::new();
    let touch = |recent: &mut Vec<String>, tab: &str| {
        recent.retain(|t| t != tab);
        recent.push(tab.to_string());
    };
    loop {
        let request = link.lock().recv::<ToRenderer>();
        let request = match request {
            Ok(request) => request,
            // The broker went away (or closed the link on purpose).
            Err(_) => gosub_sandbox::exit_now(0),
        };
        // Armed per request, not per process: a resident lives as long as
        // its site's tabs, so only the work in flight is bounded.
        if gosub_sandbox::arm_deadline(REQUEST_DEADLINE).is_err() {
            gosub_sandbox::exit_now(1);
        }
        let request_ends = std::time::Instant::now() + REQUEST_DEADLINE;
        match request {
            ToRenderer::OpenTab { .. } => {}
            ToRenderer::CloseTab { tab } => {
                pages.remove(&tab);
                // Closed, or moved to another site's renderer: nothing here shows its document again.
                if let Some(partition) = documents.remove(&tab) {
                    media_store.drop_partition(partition);
                }
                scripts.remove(&tab);
                recent.retain(|t| t != &tab);
            }
            ToRenderer::Shutdown => gosub_sandbox::exit_now(0),
            ToRenderer::CrashForTest => gosub_sandbox::exit_now(139),
            ToRenderer::Audit => {
                let report = gosub_sandbox::audit::run(gosub_sandbox::audit::Role::Renderer, &[]);
                if link.lock().send(&FromRenderer::Audit(report)).is_err() {
                    gosub_sandbox::exit_now(1);
                }
            }
            ToRenderer::Navigate {
                tab,
                html,
                url,
                document,
                viewport_width,
                viewport_height,
                dpr,
                media,
                scroll_x,
                scroll_y,
                known_tiles,
                hovered_node,
                scripts: script_settings,
            } => {
                let _ = &url;
                gosub_sandbox::set_process_title(&comm, &title());
                // A new page: what earlier pages decoded is dead weight past
                // the budget, and this process lives as long as the site's tabs.
                media_store.trim(MEDIA_CACHE_BUDGET);
                let partition = document_partition(&tab, &url, document);
                // The tab's last document is not shown again: a reload is a new one.
                if let Some(last) = documents
                    .insert(tab.clone(), partition)
                    .filter(|last| *last != partition)
                {
                    media_store.drop_partition(last);
                }
                media_store.set_partition(partition);
                let known_tiles: HashSet<u64> = known_tiles.into_iter().collect();
                // The previous document's host goes first: one script heap per tab.
                scripts.remove(&tab);
                let page_scripts =
                    script_settings.and_then(|settings| PageScripts::new::<C>(settings, &url, request_ends));
                let parser = gosub_html5::parser::Html5ParserOptions {
                    scripting_enabled: script_settings.is_some(),
                    stylesheets: None,
                    scripts: page_scripts.as_ref().map(PageScripts::for_parser),
                    script_sources: page_scripts.as_ref().map(|_| {
                        let loader = Arc::clone(&forked_loader) as Arc<dyn crate::net::resource_loader::ResourceLoader>;
                        Arc::new(LoaderScripts(loader)) as Arc<dyn gosub_html5::parser::ScriptSource>
                    }),
                };
                let mut page = RetainedPage::<C>::build_with(
                    renderer::PageRequest {
                        html: &html,
                        page_url: &url,
                        viewport_width,
                        viewport_height,
                        known_tiles: &known_tiles,
                        hovered_node,
                        dpr,
                        media,
                    },
                    Arc::clone(&fonts),
                    Arc::clone(&media_store),
                    Arc::clone(&forked_loader) as Arc<dyn crate::net::resource_loader::ResourceLoader>,
                    parser,
                );
                let reports = page_scripts.as_ref().map(PageScripts::take_reports).unwrap_or_default();
                if let Some(page_scripts) = page_scripts {
                    scripts.insert(tab.clone(), page_scripts);
                }
                // The page's first update of the rendering: autofocus, then the frame.
                let focus = page.flush_autofocus();
                let pass = page.render(Some((scroll_x, scroll_y)), &known_tiles);
                let hit_regions = page.hit_regions.clone();
                touch(&mut recent, &tab);
                pages.insert(tab, page);
                while pages.len() > MAX_RETAINED_PAGES {
                    let Some(oldest) = recent.first().cloned() else {
                        break;
                    };
                    recent.remove(0);
                    pages.remove(&oldest);
                    scripts.remove(&oldest);
                }
                if !send_script_reports(&mut link.lock(), reports) {
                    gosub_sandbox::exit_now(1);
                }
                if !stream_rendered(
                    &mut link.lock(),
                    &pass.tiles,
                    &pass.evicted,
                    pass.summary,
                    hit_regions,
                    focus.into_iter().collect(),
                ) {
                    gosub_sandbox::exit_now(1);
                }
            }
            ToRenderer::Input {
                tab,
                scroll_x,
                scroll_y,
                known_tiles,
                event,
            } => {
                media_store.set_partition(documents.get(&tab).copied().unwrap_or_default());
                if gosub_sandbox::arm_deadline(INPUT_DEADLINE).is_err() {
                    gosub_sandbox::exit_now(1);
                }
                let known: HashSet<u64> = known_tiles.into_iter().collect();
                let (pass, hit_regions, effects) = match pages.get_mut(&tab) {
                    Some(page) => {
                        touch(&mut recent, &tab);
                        let out = page.input((scroll_x, scroll_y), &known, event);
                        // The geometry changed only when the page was laid out again;
                        // the broker keeps the regions it has otherwise.
                        let regions = if out.relayouted {
                            page.hit_regions.clone()
                        } else {
                            Vec::new()
                        };
                        (out.pass, regions, out.effects)
                    }
                    None => (no_page_pass(), Vec::new(), Vec::new()),
                };
                if !stream_rendered(
                    &mut link.lock(),
                    &pass.tiles,
                    &pass.evicted,
                    pass.summary,
                    hit_regions,
                    effects,
                ) {
                    gosub_sandbox::exit_now(1);
                }
            }
            ToRenderer::Resize {
                tab,
                viewport_width,
                viewport_height,
                dpr,
                media,
                scroll_x,
                scroll_y,
                known_tiles,
            } => {
                media_store.set_partition(documents.get(&tab).copied().unwrap_or_default());
                // Bounded like input: a layout is what it costs.
                if gosub_sandbox::arm_deadline(INPUT_DEADLINE).is_err() {
                    gosub_sandbox::exit_now(1);
                }
                let known: HashSet<u64> = known_tiles.into_iter().collect();
                let (pass, hit_regions) = match pages.get_mut(&tab) {
                    Some(page) => {
                        touch(&mut recent, &tab);
                        let out = page.resize(
                            (viewport_width, viewport_height),
                            dpr,
                            media,
                            (scroll_x, scroll_y),
                            &known,
                        );
                        (out.pass, page.hit_regions.clone())
                    }
                    None => (no_page_pass(), Vec::new()),
                };
                if !stream_rendered(
                    &mut link.lock(),
                    &pass.tiles,
                    &pass.evicted,
                    pass.summary,
                    hit_regions,
                    Vec::new(),
                ) {
                    gosub_sandbox::exit_now(1);
                }
            }
            ToRenderer::MediaLanded {
                tab,
                scroll_x,
                scroll_y,
                known_tiles,
            } => {
                media_store.set_partition(documents.get(&tab).copied().unwrap_or_default());
                // Bounded like a resize: the page is laid out again, nothing is parsed.
                if gosub_sandbox::arm_deadline(INPUT_DEADLINE).is_err() {
                    gosub_sandbox::exit_now(1);
                }
                let known: HashSet<u64> = known_tiles.into_iter().collect();
                let (pass, hit_regions) = match pages.get_mut(&tab) {
                    Some(page) => {
                        touch(&mut recent, &tab);
                        let out = page.media_landed((scroll_x, scroll_y), &known);
                        (out.pass, page.hit_regions.clone())
                    }
                    None => (no_page_pass(), Vec::new()),
                };
                if !stream_rendered(
                    &mut link.lock(),
                    &pass.tiles,
                    &pass.evicted,
                    pass.summary,
                    hit_regions,
                    Vec::new(),
                ) {
                    gosub_sandbox::exit_now(1);
                }
            }
            ToRenderer::ExecuteScript {
                tab,
                source,
                max_run_ms,
            } => {
                let reports = match scripts.get(&tab) {
                    Some(page_scripts) => {
                        // a page whose scripts are being used is not the one to let go of
                        if pages.contains_key(&tab) {
                            touch(&mut recent, &tab);
                        }
                        page_scripts.begin_request(request_ends);
                        page_scripts.execute(&source, std::time::Duration::from_millis(max_run_ms));
                        page_scripts.take_reports()
                    }
                    // never loaded here with scripts, or let go of with its page
                    None => vec![ScriptReport::Error {
                        message: "this tab's document runs no scripts in its renderer".to_owned(),
                        line: 0,
                        column: 0,
                    }],
                };
                // without the page the broker has it loaded again before the next script
                let closing = if pages.contains_key(&tab) {
                    PageSummary::default()
                } else {
                    no_page_pass().summary
                };
                if !send_script_reports(&mut link.lock(), reports)
                    || !stream_rendered(&mut link.lock(), &[], &[], closing, Vec::new(), Vec::new())
                {
                    gosub_sandbox::exit_now(1);
                }
            }
            ToRenderer::Scroll {
                tab,
                scroll_x,
                scroll_y,
            } => {
                media_store.set_partition(documents.get(&tab).copied().unwrap_or_default());
                let run: PagePass<C> = Box::new(move |page| page.render(Some((scroll_x, scroll_y)), &HashSet::new()));
                incremental_pass(&link, &mut pages, &mut recent, tab, run);
            }
            ToRenderer::Hover { tab, node } => {
                media_store.set_partition(documents.get(&tab).copied().unwrap_or_default());
                incremental_pass(
                    &link,
                    &mut pages,
                    &mut recent,
                    tab,
                    Box::new(move |page| page.hover(node)),
                );
            }
        }
        gosub_sandbox::disarm_deadline();
        // The pipeline's timing table is process-global and grows by every
        // timer it records - each with its context, which for an image decode
        // is the source URL, a whole data: URL included. The broker's metrics
        // scrape clears it; nothing scrapes a renderer, so a resident one
        // cleared its own after each request or grew by a page's worth of
        // labels per navigation (measured by `renderer-soak`).
        gosub_shared::timing::reset_stats();
    }
}

/// The media store partition for `tab` showing `url` as `document` (see
/// [`ToRenderer::Navigate`]). A media pass renders the same document again under the same name,
/// so it keeps what the document already loaded; a reload is another document, and loads its
/// images again, as in process.
fn document_partition(tab: &str, url: &str, document: u64) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (tab, url, document).hash(&mut hasher);
    hasher.finish()
}

/// Run a scroll or hover pass over `tab`'s retained page and stream it out. A tab with no
/// retained page (never navigated, or closed) gets an empty pass, so the exchange still
/// completes. Exits the process when the link is gone.
fn incremental_pass<C: RenderConfiguration>(
    link: &Mutex<Endpoint>,
    pages: &mut HashMap<String, RetainedPage<C>>,
    recent: &mut Vec<String>,
    tab: String,
    run: PagePass<C>,
) {
    let pass = match pages.get_mut(&tab) {
        Some(page) => {
            recent.retain(|t| t != &tab);
            recent.push(tab);
            run(page)
        }
        None => no_page_pass(),
    };
    // Hit regions travel with the navigate pass only; the broker
    // keeps those and ignores any sent here.
    if !stream_rendered(
        &mut link.lock(),
        &pass.tiles,
        &pass.evicted,
        pass.summary,
        Vec::new(),
        Vec::new(),
    ) {
        gosub_sandbox::exit_now(1);
    }
}

/// The answer for a tab with no retained page (never navigated, or let go
/// of): an empty pass that says so, so the exchange still completes.
fn no_page_pass() -> renderer::RenderPass {
    renderer::RenderPass {
        summary: PageSummary {
            no_page: true,
            ..PageSummary::default()
        },
        tiles: Vec::new(),
        evicted: Vec::new(),
    }
}

/// Stream a render pass out over `link`: evictions first, then every CPU tile
/// sealed into an immutable memfd and sent as header + fd, one at a time (so
/// this process never holds more than one tile fd regardless of page height),
/// then the summary. All of it - memfd_create, ftruncate, mmap, the seals -
/// is in the renderer baseline precisely so a confined renderer can hand off
/// pixels. `false` means the link is gone and the caller should exit.
pub(super) fn stream_rendered(
    link: &mut Endpoint,
    tiles: &[RenderedTile],
    evicted: &[u64],
    summary: PageSummary,
    hit_regions: Vec<HitRegion>,
    effects: Vec<Effect>,
) -> bool {
    if !evicted.is_empty()
        && link
            .send(&FromRenderer::Evict {
                hashes: evicted.to_vec(),
            })
            .is_err()
    {
        return false;
    }
    for tile in tiles {
        let sent = match tile {
            RenderedTile::Unchanged {
                page_x,
                page_y,
                layer_id,
                hash,
            } => link
                .send(&FromRenderer::TileUnchanged(unchanged_header(
                    *page_x, *page_y, *layer_id, *hash,
                )))
                .is_ok(),
            RenderedTile::Fresh { tile, hash } => {
                let gosub_render_pipeline::common::texture::TilePixels::Cpu(bytes) = &tile.pixels else {
                    // GPU handles are process-local and cannot cross; a
                    // forked rasterizer should never produce one.
                    continue;
                };
                let Ok(fd) = gosub_ipc::shm::create_sealed_tile(tile.width, tile.height, |buf| {
                    let n = buf.len().min(bytes.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                }) else {
                    return false;
                };
                let header = TileHeader {
                    page_x: tile.page_x,
                    page_y: tile.page_y,
                    layer_id: tile.layer_id,
                    width: tile.width,
                    height: tile.height,
                    format: tile.format.into(),
                    content_hash: *hash,
                    opacity: tile.opacity,
                    anchor: tile.anchor.into(),
                };
                link.send(&FromRenderer::Tile(header)).is_ok() && link.tx.send_fd(fd.as_raw_fd()).is_ok()
                // `fd` drops here: SCM_RIGHTS duplicated it onward.
            }
        };
        if !sent {
            return false;
        }
    }
    link.send(&FromRenderer::Rendered {
        summary,
        hit_regions,
        effects,
    })
    .is_ok()
}

/// What the scripts of a request reported, ahead of the answer that closes it. `false`
/// means the link is gone.
fn send_script_reports(link: &mut Endpoint, reports: Vec<ScriptReport>) -> bool {
    reports
        .into_iter()
        .all(|report| link.send(&FromRenderer::Script(report)).is_ok())
}

/// The header for a tile the broker already holds. Its physical dimensions
/// are left at zero deliberately: nothing rasterized them here, and the
/// broker fills them from the pixels it kept.
fn unchanged_header(page_x: f64, page_y: f64, layer_id: u64, hash: u64) -> TileHeader {
    TileHeader {
        page_x,
        page_y,
        layer_id,
        width: 0,
        height: 0,
        format: crate::fork_server::protocol::TileWireFormat::PreMulArgb32,
        content_hash: hash,
        opacity: 1.0,
        anchor: crate::fork_server::protocol::TileWireAnchor::Scroll,
    }
}
