#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod assets;
pub mod charts;
pub mod connectors;
pub mod critique;
pub(crate) mod draw_common;
#[cfg(feature = "pdf")]
pub mod export_pdf;
pub mod export_pptx;
pub mod export_svg;
pub mod ir;
pub mod layout;
pub mod mcp;
pub mod measure;
pub mod ooxml_edit;
pub(crate) mod ooxml_geom;
pub mod ooxml_ops;
pub mod ooxml_read;
pub(crate) mod ooxml_table_styles;
pub mod patch;
pub mod pipeline;
pub mod render_png;
pub mod security;
pub mod templates;
