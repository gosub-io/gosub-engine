//! Functionality shared across the gosub engine crates.

extern crate core;

pub mod animation;
pub mod async_executor;
pub mod attributes;
pub mod byte_stream;
pub mod config;
pub mod css_colors;
pub mod dom_string;
pub mod errors;
pub mod font;
pub mod geo;
pub mod memory;
pub mod microsyntax;
pub mod node;
pub mod position_index;
#[cfg(target_os = "macos")]
pub mod proxy_settings;
pub mod subresource;
pub mod svg_limits;
pub mod tab_id;
pub mod timing;
pub mod types;

pub const ROBOTO_FONT: &[u8] = include_bytes!("../resources/fonts/Roboto-Regular.ttf");
