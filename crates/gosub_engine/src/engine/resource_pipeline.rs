//! Resource pipeline modules for processing different asset types.
//!
//! Each module defines a trait for parsing streams and byte slices of the respective asset type.

use crate::engine::resource_pipeline::css::{CssPipeline, CssPipelineImpl};
use crate::engine::resource_pipeline::font::{FontPipeline, FontPipelineImpl};
use crate::engine::resource_pipeline::html::{HtmlPipeline, HtmlPipelineImpl};
use crate::engine::resource_pipeline::js::{JsPipeline, JsPipelineImpl};
use crate::engine::types::IoChannel;
use crate::html::RenderConfiguration;
use crate::tab::TabId;
use crate::zone::ZoneId;
use parking_lot::Mutex;
use std::sync::Arc;

// async_trait expands each method with a bare #[must_use], which nightly clippy
// rejects (double_must_use) on Result-returning fns.
#[allow(clippy::double_must_use)]
pub mod css;
#[allow(clippy::double_must_use)]
pub mod font;
#[allow(clippy::double_must_use)]
pub mod html;
#[allow(clippy::double_must_use)]
pub mod js;
/// `@font-face` web fonts, loaded as a stage of the document parse.
pub mod webfonts;

/// Resource pipeline entry points used by the router for each resource type.
pub struct ResourcePipelines<C: RenderConfiguration> {
    pub html: Box<dyn HtmlPipeline<C> + Send>,
    pub css: Box<dyn CssPipeline + Send>,
    pub js: Box<dyn JsPipeline + Send>,
    pub fonts: Box<dyn FontPipeline + Send>,
    /// How much a download body may spool before the embedder accepts it: one body
    /// (`net.download.max_spool_bytes`), and every tab's together
    /// (`net.download.max_total_spool_bytes`).
    pub(crate) download_spool: crate::net::SpoolLimits,
    /// The most of a navigation's body that is read (`net.document.max_bytes`): the HTML
    /// parser truncates there, and so does the text view.
    pub(crate) max_document_bytes: usize,
    // pub viewer: &'a mut dyn ViewerPipeline,
    // pub download: &'a mut dyn DownloadManager,
    // pub external: &'a mut dyn ExternalOpener,
}

impl<C: RenderConfiguration> ResourcePipelines<C> {
    #[allow(clippy::too_many_arguments)] // one per pipeline setting, all set per navigation
    pub(crate) fn new(
        zone_id: ZoneId,
        tab_id: TabId,
        io_tx: IoChannel,
        accept_language: Option<String>,
        max_document_bytes: usize,
        download_spool: crate::net::SpoolLimits,
        font_system: Arc<Mutex<C::FontSystem>>,
        media_environment: gosub_css3::media_query::MediaEnvironment,
        capture_source: bool,
        source_only: bool,
        scripting: bool,
        scripts: Option<Arc<dyn crate::html::ScriptHostSource>>,
        image_decoder: Option<Arc<dyn gosub_interface::media_decoder::ImageDecoder>>,
    ) -> Self {
        // A renderer process that will re-parse the document is also the only
        // process that should parse it: keep just the source here. Not for the
        // engine's own pages (`source_only` false), which may still render
        // in-process when the renderer cannot, and need a document for that.
        Self {
            download_spool,
            max_document_bytes,
            html: Box::new(
                HtmlPipelineImpl::new(
                    zone_id,
                    tab_id,
                    io_tx,
                    accept_language,
                    max_document_bytes,
                    font_system,
                    capture_source,
                )
                .source_only(source_only)
                .scripting(scripting)
                .scripts(scripts)
                .image_decoder(image_decoder)
                .media_environment(media_environment),
            ),
            css: Box::new(CssPipelineImpl {}),
            js: Box::new(JsPipelineImpl {}),
            fonts: Box::new(FontPipelineImpl {}),
        }
    }
}
