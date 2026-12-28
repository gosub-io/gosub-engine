use crate::engine::types::PeekBuf;
use crate::net::types::FetchResultMeta;
use crate::net::{stream_to_bytes, SharedBody};
use async_trait::async_trait;
use gosub_shared::byte_stream::Encoding;
use gosub_shared::stylesheet::decode_stylesheet;
use std::sync::Arc;

pub type DummyStylesheet = String;

#[async_trait]
pub trait CssPipeline {
    async fn parse_stream(
        &mut self,
        meta: FetchResultMeta,
        peek_buf: PeekBuf,
        body: Arc<SharedBody>,
    ) -> anyhow::Result<DummyStylesheet>;

    async fn parse_bytes(&mut self, meta: FetchResultMeta, body: &[u8]) -> anyhow::Result<DummyStylesheet>;
}

pub struct CssPipelineImpl;

/// The sheet as text. No document refers to one that is routed here on its own.
fn text(meta: &FetchResultMeta, body: &[u8]) -> DummyStylesheet {
    decode_stylesheet(body, meta.content_type.as_deref(), Encoding::UTF8)
}

#[async_trait]
impl CssPipeline for CssPipelineImpl {
    async fn parse_stream(
        &mut self,
        meta: FetchResultMeta,
        peek_buf: PeekBuf,
        shared: Arc<SharedBody>,
    ) -> anyhow::Result<DummyStylesheet> {
        // Normally, we send chunks to the CSS parser. Right now, we just collect everything
        match stream_to_bytes(peek_buf, shared).await {
            Ok(buf) => Ok(text(&meta, buf.as_ref())),
            Err(e) => Err(anyhow::anyhow!("Failed to read CSS stream: {}", e)),
        }
    }

    async fn parse_bytes(&mut self, meta: FetchResultMeta, body: &[u8]) -> anyhow::Result<DummyStylesheet> {
        Ok(text(&meta, body))
    }
}
