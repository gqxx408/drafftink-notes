//! DRN 核心库的 M1 阶段：只提供 `.drn` 二进制格式的读写。
//!
//! 设计依据：`drn_无限画布笔记设计文档.md` §5（格式规范 v1）与 §11 M1。
//! 渲染（wgpu）、笔迹引擎、FFI 均不在本阶段编译范围内。

pub mod compute;
pub mod ffi;
#[cfg(target_os = "android")]
pub mod jni_bridge;
pub mod format;
pub mod incremental;
pub mod render;
pub mod stroke;

pub use compute::{simplify, ComputeError, ComputeSmoothing};
pub use format::{
    build_index, collapsed_regions, document_bounds, element_hidden, element_tiles, encode_element,
    from_bytes, read_drn, to_bytes, write_drn, write_drn_encoded, Bookmark, DrnError, DrnFile,
    Element, ElementKind,
    ElementType, EncodedElement, Frame, Image, ImageFormat, Point, Result, Stroke, Text, TileEntry,
    ELEMENT_HEADER_LEN,
    FILE_HEADER_LEN, FLAG_HAS_INDEX, FLAG_PAYLOAD_COMPRESSED, FLAG_TEXT_BOLD, MAGIC, TILE_SIZE,
    VERSION,
};
pub use incremental::IncrementalSaver;
pub use render::{
    cull_frames, cull_images, decode_frame_layers, decode_image_layers, viewport_bounds, FrameLayer,
    ImageLayer, ImageVertex, RenderError, Renderer, Vertex, Viewport,
};
pub use stroke::{Geometry, InputPoint, OneEuroFilter, RenderStroke, StrokeEngine};
