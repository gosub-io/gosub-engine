//! The exec'd renderer role: set up, confine, render one page, exit.

use crate::fork_server::protocol::{FromForkServer, ResourceReply, TileHeader, ToForkServer};
use crate::fork_server::renderer;
use crate::html::RenderConfiguration;
use crate::net::resource_loader::{LoadError, LoadedResource, ResourceLoader};
use crate::net::types::ResourceKind;
use gosub_interface::font_system::{Confinement, FontSystem};
use gosub_ipc::Endpoint;
use parking_lot::Mutex;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use url::Url;

/// The renderer's loader when it talks to the broker *directly* (no fork
/// server in between): `NeedResource` out, `Resource` back, on the same link
/// the render request arrived on. Blocking, one exchange in flight - the
/// renderer is single-threaded where it loads.
struct DirectBrokeredLoader {
    link: Arc<Mutex<Endpoint>>,
}

impl std::fmt::Debug for DirectBrokeredLoader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DirectBrokeredLoader")
    }
}

impl ResourceLoader for DirectBrokeredLoader {
    fn load(&self, url: &Url, kind: ResourceKind) -> Result<LoadedResource, LoadError> {
        let mut link = self.link.lock();
        link.send(&FromForkServer::NeedResource {
            url: url.to_string(),
            kind,
            deferred: false,
        })
        .map_err(|e| LoadError::Failed(format!("could not reach the broker: {e}")))?;
        match link
            .recv::<ToForkServer>()
            .map_err(|e| LoadError::Failed(format!("the broker never answered: {e}")))?
        {
            ToForkServer::Resource(ResourceReply::Ok {
                status,
                content_type,
                body,
                final_url,
                opaque,
            }) => Ok(LoadedResource {
                status,
                content_type,
                body: bytes::Bytes::from(body),
                // The broker is trusted to name it; one that does not parse is the URL asked for.
                final_url: final_url.and_then(|url| Url::parse(&url).ok()),
                opaque,
            }),
            ToForkServer::Resource(ResourceReply::Shared {
                status,
                content_type,
                len,
                final_url,
                opaque,
            }) => Ok(LoadedResource {
                status,
                content_type,
                body: bytes::Bytes::from(crate::fork_server::loader::receive_shared_body(&mut link, len)?),
                // The broker is trusted to name it; one that does not parse is the URL asked for.
                final_url: final_url.and_then(|url| Url::parse(&url).ok()),
                opaque,
            }),
            ToForkServer::Resource(ResourceReply::Pending) => Err(LoadError::Pending),
            ToForkServer::Resource(ResourceReply::Failed(reason)) => Err(LoadError::Failed(reason)),
            other => Err(LoadError::Failed(format!("expected a resource, got {other:?}"))),
        }
    }
}

/// Render one page for the broker, then return the process exit code.
///
/// The filesystem is scoped first, while the process is still one thread:
/// Landlock restricts the calling thread only, and the font system built
/// after it may start a library worker thread (which then inherits the
/// scope). What needs `/proc` - the title region, SVG's stack bounds - runs
/// before that. The seccomp filter comes last, applied with TSYNC over every
/// thread; the parse and render happen under both, reading only font paths
/// and the private scratch, fetching everything else through the broker.
pub fn serve<C: RenderConfiguration>(link: Endpoint) -> i32 {
    // Before the lockdown (it reads /proc), so the rename on the incoming
    // request can rewrite the cmdline too.
    gosub_sandbox::capture_process_title_region();
    // Parsing SVG finds its stack bounds through /proc/self/maps; do it before that is gone.
    gosub_render_pipeline::common::media::SvgDecoder::prepare_for_confinement();
    // Before Landlock, which takes the library paths away.
    gosub_sandbox::preload_lazy_libraries();
    // Before the lockdown and the first thread: scripts cannot look the time zone up later.
    gosub_sandbox::prime_time_zone();

    // Before the font system, which may start a thread: `TMPDIR` is set here.
    let scratch = match gosub_sandbox::claim_scratch_dir("renderer") {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("[renderer] could not create a private scratch directory: {e}");
            return 1;
        }
    };

    // The font-readable tier, whatever the instance answered: a `Full` system
    // routed here still works under the weaker profile, and this role exists
    // for the systems that need it.
    let paths = gosub_sandbox::font_filesystem_paths();
    let mut refs: Vec<(&std::path::Path, bool)> = paths.iter().map(|p| (p.as_path(), false)).collect();
    refs.push((scratch.as_path(), true));
    gosub_sandbox::scope_renderer_font_filesystem(&refs);

    let mut fonts = C::FontSystem::default();
    let _ = fonts.families();
    let answer = fonts.prepare_for_confinement();
    if let Confinement::Unsupported(reason) = &answer {
        let mut link = link;
        let _ = link.send(&FromForkServer::Refused(format!(
            "this font system cannot run isolated: {reason}"
        )));
        return 1;
    }

    let link = Arc::new(Mutex::new(link));
    let loader: Arc<dyn ResourceLoader> = Arc::new(DirectBrokeredLoader {
        link: Arc::clone(&link),
    });
    let media_store = Arc::new(gosub_render_pipeline::common::media::MediaStore::new());
    media_store.set_source(Arc::new(crate::net::resource_loader::LoaderMediaSource::new(
        Arc::clone(&loader),
    )));
    media_store.set_synchronous_fetch(true);

    gosub_sandbox::lock_down_renderer_with_font_access();

    // One request, one render, gone.
    let request = {
        let mut link = link.lock();
        match link.recv::<ToForkServer>() {
            Ok(msg) => msg,
            // The broker went away before asking; nothing to do.
            Err(_) => return 0,
        }
    };
    let ToForkServer::RenderPage {
        html,
        url,
        tab,
        viewport_width,
        viewport_height,
        dpr,
        media,
        known_tiles,
        hovered_node,
    } = request
    else {
        let _ = link.lock().send(&FromForkServer::Refused(
            "an exec'd renderer serves exactly one RenderPage".into(),
        ));
        return 1;
    };

    // Display only, like the forked path: name the process after its tab.
    // PR_SET_NAME is on this filter's allowlist; the cmdline rewrite is
    // plain memory writes into the region captured above.
    // Not the tab or the URL: the process list is visible to every user on the machine.
    let _ = (&tab, &url);
    let id = uuid::Uuid::new_v4().simple().to_string();
    let comm = format!("renderer-{}", &id[..6]);
    gosub_sandbox::set_process_title(&comm, &format!("gosub: {comm}"));

    let shared: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(fonts));
    let (summary, tiles, hit_regions) = renderer::render_page::<C>(
        renderer::PageRequest {
            html: &html,
            page_url: &url,
            viewport_width,
            viewport_height,
            known_tiles: &known_tiles.into_iter().collect(),
            hovered_node,
            dpr,
            media,
        },
        shared,
        media_store,
        loader,
    );

    // Stream the tiles out exactly as a forked renderer does: seal, send,
    // drop, one at a time.
    let mut link = link.lock();
    for tile in &tiles {
        let sent = match tile {
            renderer::RenderedTile::Unchanged {
                page_x,
                page_y,
                layer_id,
                hash,
            } => link
                .send(&FromForkServer::TileUnchanged(TileHeader {
                    page_x: *page_x,
                    page_y: *page_y,
                    layer_id: *layer_id,
                    // Zero dimensions: nothing rasterized here, so the broker
                    // fills them from the pixels it kept.
                    width: 0,
                    height: 0,
                    format: crate::fork_server::protocol::TileWireFormat::PreMulArgb32,
                    content_hash: *hash,
                    opacity: 1.0,
                    anchor: crate::fork_server::protocol::TileWireAnchor::Scroll,
                }))
                .is_ok(),
            renderer::RenderedTile::Fresh { tile, hash } => {
                let gosub_render_pipeline::common::texture::TilePixels::Cpu(bytes) = &tile.pixels else {
                    continue;
                };
                let Ok(fd) = gosub_ipc::shm::create_sealed_tile(tile.width, tile.height, |buf| {
                    let n = buf.len().min(bytes.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                }) else {
                    return 1;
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
                link.send(&FromForkServer::Tile(header)).is_ok() && link.tx.send_fd(fd.as_raw_fd()).is_ok()
            }
        };
        if !sent {
            return 1;
        }
    }
    if link
        .send(&FromForkServer::PageRendered { summary, hit_regions })
        .is_err()
    {
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fork_server::client::{drive_render_exchange, RenderResources, TileMemory};

    /// What the broker knows of a response reaches the page, its body in the reply or in shared
    /// memory.
    #[test]
    fn a_load_says_whether_the_response_is_opaque() {
        struct Scripts;
        impl RenderResources for Scripts {
            fn load(&self, url: &Url, _: ResourceKind) -> Result<LoadedResource, LoadError> {
                let len = if url.path() == "/large" {
                    gosub_ipc::MAX_FRAME_LEN as usize / 2 + 1
                } else {
                    1
                };
                Ok(LoadedResource {
                    status: 200,
                    content_type: None,
                    body: vec![b';'; len].into(),
                    final_url: None,
                    opaque: url.host_str() == Some("other.test"),
                })
            }
        }

        let (ours, theirs) = gosub_ipc::channel::Channel::pair().expect("link pair");
        let broker = std::thread::spawn(move || {
            let mut link = Endpoint::from_channel(ours).expect("endpoint");
            // ends with an error once the loader hangs up
            let _ = drive_render_exchange::<FromForkServer>(&mut link, &Scripts, &TileMemory::default());
        });
        let loader = DirectBrokeredLoader {
            link: Arc::new(Mutex::new(Endpoint::from_channel(theirs).expect("endpoint"))),
        };
        for (url, opaque) in [
            ("https://own.test/small", false),
            ("https://own.test/large", false),
            ("https://other.test/small", true),
            ("https://other.test/large", true),
        ] {
            let loaded = ResourceLoader::load(
                &loader,
                &Url::parse(url).unwrap(),
                ResourceKind::Script { blocking: true },
            )
            .unwrap_or_else(|e| panic!("{url}: {e}"));
            assert_eq!(loaded.opaque, opaque, "{url}");
        }
        drop(loader);
        broker.join().expect("broker");
    }
}
