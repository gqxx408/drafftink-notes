//! Tauri 2 桌面壳（M3，设计文档 v0.2 §6）。
//!
//! 单一真源：`DrnFile` 保存全部元素；Stroke 的平滑/几何交给 `StrokeEngine`，
//! Text / Image 以 DOM 覆盖层呈现在 Vue 里，避免 M3 引入文字排版与图片采样的复杂度。
//! wgpu Surface 直接建在 Tauri 原生窗口上，WebView 透明区露出画布（§11 待验证项在此验证）。

/// 展台拍照 handoff 导入（追加模块，见 src/handoff.rs）。
mod handoff;

use drn_core::format::{
    document_bounds, read_drn, DrnFile, Element, ElementKind, Frame as FFrame, Image as FImage,
    ImageFormat, Point as FPoint, Stroke as FStroke, Text as FText,
};
use drn_core::incremental::IncrementalSaver;
use drn_core::render::{decode_frame_layers, decode_image_layers, ImageLayer, Renderer, Viewport};
use drn_core::stroke::{InputPoint, StrokeEngine};
use serde::Serialize;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::{Emitter, Manager, State};

#[derive(Clone, Copy, serde::Deserialize)]
struct PointDto {
    x: f32,
    y: f32,
    pressure: f32,
    timestamp_ms: u64,
}

#[derive(Clone)]
enum Action {
    Stroke(Element),
    Text(Element),
    Image(Element),
    Frame(Element),
    /// 图片拖拽/缩放/旋转：一次事务只压一条，撤销时用 old 替换。
    Update(Element, Element),
}

impl Action {
    fn element(&self) -> &Element {
        match self {
            Action::Stroke(e) | Action::Text(e) | Action::Image(e) | Action::Frame(e) => e,
            Action::Update(_, new) => new,
        }
    }
}

#[derive(Serialize)]
struct OverlayDto {
    id: u64,
    z: i32,
    kind: &'static str,
    x: f32,
    y: f32,
    font_size: f32,
    color: u32,
    bold: bool,
    content: String,
    width: f32,
    height: f32,
    data_b64: String,
    mime: String,
    /// Frame 被折叠时为 true，DOM 用紧凑芯片代替整块虚线框。
    collapsed: bool,
}

#[derive(Serialize)]
pub struct ImageDto {
    id: u64,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    rotation: f32,
}

/// 小地图用的一条内容块（图片 / Frame / 文本）。
#[derive(Serialize)]
pub struct MiniBlock {
    kind: &'static str,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

/// 小地图数据：内容总包围盒 + 各内容块 + 笔迹密度网格 + 当前视口。
#[derive(Serialize)]
pub struct MinimapDto {
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
    blocks: Vec<MiniBlock>,
    /// 笔迹密度网格：grid_w × grid_h 个格子，值为该格内的采样点数量（0 表示空）。
    grid_w: u32,
    grid_h: u32,
    grid: Vec<u8>,
    view_x: f32,
    view_y: f32,
    view_w: f32,
    view_h: f32,
}

#[derive(Serialize)]
pub struct BookmarkDto {
    title: String,
    x: f32,
    y: f32,
}

#[derive(Serialize)]
struct DocumentDto {
    overlays: Vec<OverlayDto>,
    images: Vec<ImageDto>,
    bookmarks: Vec<BookmarkDto>,
    minimap: MinimapDto,
    offset_x: f32,
    offset_y: f32,
    zoom: f32,
    dpr: f32,
    path: Option<String>,
    dirty: bool,
    stroke_count: usize,
}

struct Session {
    engine: StrokeEngine,
    doc: DrnFile,
    undo_stack: Vec<Action>,
    redo_stack: Vec<Action>,
    next_id: u64,
    next_z: i32,
    viewport: Viewport,
    dpr: f32,
    renderer: Option<Renderer>,
    pending: Vec<InputPoint>,
    path: Option<PathBuf>,
    dirty: bool,
    /// 画布是否需要重绘；空闲时 drn_render 直接返回，避免每帧上传顶点。
    render_dirty: bool,
    /// M4：抬笔后是否走 compute 平滑 + DP 简化。基准显示当前硬件上更慢，默认关闭。
    compute_preprocess: bool,
    /// 双击 Frame 聚焦前的视口，供退出聚焦时恢复。
    saved_viewport: Option<Viewport>,
    /// 已解码的图片层；由 doc 变化驱动重解码，渲染时直接复用。
    image_layers: Vec<ImageLayer>,
    images_dirty: bool,
    /// §8：按元素 diff / 脏 tile 复用已编码 payload 的增量保存器。
    saver: IncrementalSaver,
    /// 图片变换事务开始前的快照。
    image_edit_old: Option<Element>,
}

impl Session {
    fn new(renderer: Option<Renderer>) -> Self {
        Self {
            engine: StrokeEngine::new(),
            doc: DrnFile::default(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            next_id: 1,
            next_z: 0,
            viewport: Viewport::default(),
            dpr: 1.0,
            renderer,
            pending: Vec::new(),
            path: None,
            dirty: false,
            render_dirty: true,
            compute_preprocess: false,
            saved_viewport: None,
            image_layers: Vec::new(),
            images_dirty: true,
            saver: IncrementalSaver::new(),
            image_edit_old: None,
        }
    }

    fn alloc(&mut self) -> (u64, i32) {
        let id = self.next_id;
        self.next_id += 1;
        let z = self.next_z;
        self.next_z += 1;
        (id, z)
    }

    fn flush_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let points = std::mem::take(&mut self.pending);
        for p in points {
            self.engine.add_point(p);
        }
    }

    fn render(&mut self) -> Result<(), String> {
        self.flush_pending();
        if !self.render_dirty {
            return Ok(());
        }
        if self.images_dirty {
            self.image_layers = decode_image_layers(&self.doc);
            self.images_dirty = false;
        }
        let (surface_w, surface_h) = self.renderer.as_ref().map(|r| r.size()).unwrap_or((1, 1));
        let bounds = drn_core::viewport_bounds(self.viewport, surface_w, surface_h);
        let geometry = self
            .engine
            .build_geometry_in_bounds(bounds.0, bounds.1, bounds.2, bounds.3);
        let hidden = drn_core::format::collapsed_regions(&self.doc);
        let layers: Vec<ImageLayer> = drn_core::cull_images(self.image_layers.clone(), bounds)
            .into_iter()
            .filter(|layer| {
                // 图片中心落在折叠区域内则不绘制。
                let cx = layer.x + layer.width / 2.0;
                let cy = layer.y + layer.height / 2.0;
                !hidden
                    .iter()
                    .any(|(x0, y0, x1, y1)| cx >= *x0 && cx <= *x1 && cy >= *y0 && cy <= *y1)
            })
            .collect();
        if let Some(renderer) = self.renderer.as_mut() {
            renderer
                .render_with_images(&geometry, &layers, &[], self.viewport)
                .map_err(|e| e.to_string())?;
        }
        self.render_dirty = false;
        Ok(())
    }

    /// 小地图数据：整体内容包围盒 + 图片/Frame/文本块 + 当前视口矩形。
    fn minimap_dto(&self, hidden: &[(f32, f32, f32, f32)]) -> MinimapDto {
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let mut blocks = Vec::new();
        for element in &self.doc.elements {
            let collapsed_frame = matches!(&element.kind, ElementKind::Frame(f) if f.collapsed);
            if !collapsed_frame && drn_core::format::element_hidden(element, hidden) {
                continue;
            }
            match &element.kind {
                ElementKind::Stroke(stroke) => {
                    for p in &stroke.points {
                        min_x = min_x.min(p.x);
                        min_y = min_y.min(p.y);
                        max_x = max_x.max(p.x);
                        max_y = max_y.max(p.y);
                    }
                }
                ElementKind::Text(text) => {
                    min_x = min_x.min(text.x);
                    min_y = min_y.min(text.y);
                    max_x = max_x.max(text.x);
                    max_y = max_y.max(text.y);
                    blocks.push(MiniBlock {
                        kind: "text",
                        x: text.x,
                        y: text.y,
                        w: 0.0,
                        h: 0.0,
                    });
                }
                ElementKind::Image(image) => {
                    min_x = min_x.min(image.x);
                    min_y = min_y.min(image.y);
                    max_x = max_x.max(image.x + image.width);
                    max_y = max_y.max(image.y + image.height);
                    blocks.push(MiniBlock {
                        kind: "image",
                        x: image.x,
                        y: image.y,
                        w: image.width,
                        h: image.height,
                    });
                }
                ElementKind::Frame(frame) => {
                    min_x = min_x.min(frame.x);
                    min_y = min_y.min(frame.y);
                    max_x = max_x.max(frame.x + frame.width);
                    max_y = max_y.max(frame.y + frame.height);
                    blocks.push(MiniBlock {
                        kind: if frame.collapsed { "folded" } else { "frame" },
                        x: frame.x,
                        y: frame.y,
                        w: frame.width,
                        h: frame.height,
                    });
                }
            }
        }
        if !min_x.is_finite() {
            min_x = 0.0;
            min_y = 0.0;
            max_x = 1.0;
            max_y = 1.0;
        }
        let (view_w, view_h) = self.renderer.as_ref().map(|r| r.size()).unwrap_or((1, 1));
        let zoom = self.viewport.zoom.max(0.0001);
        // 笔迹密度网格：把笔画采样点铺进粗网格，小地图直接画成热力。
        const GRID: u32 = 72;
        let span_x = (max_x - min_x).max(1.0);
        let span_y = (max_y - min_y).max(1.0);
        let mut grid = vec![0u8; (GRID * GRID) as usize];
        for element in &self.doc.elements {
            let ElementKind::Stroke(stroke) = &element.kind else {
                continue;
            };
            if drn_core::format::element_hidden(element, hidden) {
                continue;
            }
            for p in &stroke.points {
                let gx = (((p.x - min_x) / span_x) * (GRID - 1) as f32).round() as u32;
                let gy = (((p.y - min_y) / span_y) * (GRID - 1) as f32).round() as u32;
                let gx = gx.min(GRID - 1);
                let gy = gy.min(GRID - 1);
                let cell = &mut grid[(gy * GRID + gx) as usize];
                *cell = cell.saturating_add(1);
            }
        }
        MinimapDto {
            min_x,
            min_y,
            max_x,
            max_y,
            blocks,
            grid_w: GRID,
            grid_h: GRID,
            grid,
            view_x: self.viewport.offset_x,
            view_y: self.viewport.offset_y,
            view_w: view_w as f32 / zoom,
            view_h: view_h as f32 / zoom,
        }
    }

    fn document_dto(&self) -> DocumentDto {
        let mut overlays = Vec::new();
        let mut images = Vec::new();
        let hidden = drn_core::format::collapsed_regions(&self.doc);
        for element in &self.doc.elements {
            // 折叠区域内的元素不出现在 DOM 覆盖层里（笔迹由引擎的 hidden_regions 处理）。
            if !matches!(&element.kind, ElementKind::Frame(f) if f.collapsed)
                && drn_core::format::element_hidden(element, &hidden)
            {
                continue;
            }
            if let ElementKind::Image(image) = &element.kind {
                images.push(ImageDto {
                    id: element.id,
                    x: image.x,
                    y: image.y,
                    width: image.width,
                    height: image.height,
                    rotation: image.rotation,
                });
            }
            let (kind, dto) = match &element.kind {
                ElementKind::Text(text) => (
                    "text",
                    OverlayDto {
                        id: element.id,
                        z: element.z,
                        kind: "text",
                        x: text.x,
                        y: text.y,
                        font_size: text.font_size,
                        color: text.color,
                        bold: text.bold,
                        content: text.content.clone(),
                        width: 0.0,
                        height: 0.0,
                        data_b64: String::new(),
                        mime: String::new(),
                        collapsed: false,
                    },
                ),
                // 图片改由 wgpu 纹理绘制，不能再生成 DOM 覆盖层，否则会挡住笔迹批注。
                ElementKind::Image(_) => continue,
                ElementKind::Frame(frame) => (
                    "frame",
                    OverlayDto {
                        id: element.id,
                        z: element.z,
                        kind: "frame",
                        x: frame.x,
                        y: frame.y,
                        font_size: 14.0,
                        color: 0x7aa2f7ff,
                        bold: false,
                        content: frame.title.clone(),
                        width: frame.width,
                        height: frame.height,
                        data_b64: String::new(),
                        mime: String::new(),
                        collapsed: frame.collapsed,
                    },
                ),
                ElementKind::Stroke(_) => continue,
            };
            let _ = kind;
            overlays.push(dto);
        }
        DocumentDto {
            overlays,
            images,
            bookmarks: self
                .doc
                .bookmarks
                .iter()
                .map(|b| BookmarkDto {
                    title: b.title.clone(),
                    x: b.x,
                    y: b.y,
                })
                .collect(),
            minimap: self.minimap_dto(&hidden),
            offset_x: self.viewport.offset_x,
            offset_y: self.viewport.offset_y,
            zoom: self.viewport.zoom,
            dpr: self.dpr,
            path: self
                .path
                .as_ref()
                .and_then(|p| p.to_str())
                .map(str::to_string),
            dirty: self.dirty,
            stroke_count: self
                .doc
                .elements
                .iter()
                .filter(|e| matches!(e.kind, ElementKind::Stroke(_)))
                .count(),
        }
    }

    fn reset(&mut self) {
        self.engine.clear();
        self.engine.set_hidden_regions(Vec::new());
        self.doc = DrnFile::default();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.next_id = 1;
        self.next_z = 0;
        self.pending.clear();
        self.path = None;
        self.dirty = false;
        self.render_dirty = true;
        self.saved_viewport = None;
        self.image_layers.clear();
        self.images_dirty = true;
        self.saver.reset();
        self.image_edit_old = None;
    }
}

struct AppState {
    inner: Mutex<Session>,
}

// --- 命令 -----------------------------------------------------------------

/// 自管全屏切换：切完立刻重建 swapchain，避免 Windows 下画布变透明。
#[tauri::command]
fn drn_toggle_fullscreen(
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let fullscreen = !window.is_fullscreen().map_err(|e| e.to_string())?;
    window
        .set_fullscreen(fullscreen)
        .map_err(|e| e.to_string())?;
    let size = window.inner_size().map_err(|e| e.to_string())?;
    if let Ok(mut s) = state.inner.lock() {
        if let Some(renderer) = s.renderer.as_mut() {
            renderer.resize(size.width, size.height);
            renderer.reconfigure();
        }
        s.render_dirty = true;
    }
    Ok(fullscreen)
}

#[tauri::command]
fn drn_set_metrics(state: State<'_, AppState>, dpr: f32) -> Result<(), String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    s.dpr = dpr.max(1.0);
    Ok(())
}

#[tauri::command]
fn drn_begin_stroke(state: State<'_, AppState>, color: u32, width: f32) -> Result<(), String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    s.flush_pending();
    s.engine.begin_stroke(color, width);
    Ok(())
}

#[tauri::command]
fn drn_add_points(state: State<'_, AppState>, points: Vec<PointDto>) -> Result<(), String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    for p in points {
        let (wx, wy) = s.viewport.screen_to_world(p.x, p.y);
        s.pending.push(InputPoint {
            x: wx,
            y: wy,
            pressure: p.pressure,
            timestamp_ms: p.timestamp_ms,
        });
    }
    s.render_dirty = true;
    Ok(())
}

#[tauri::command]
fn drn_end_stroke(state: State<'_, AppState>, app: tauri::AppHandle) -> Result<(), String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    s.flush_pending();
    s.engine.end_stroke();
    // 先把需要的字段复制出来，避免持有 engine 的不可变借用时再可变借用 Session。
    let (color, base_width, points) = {
        let Some(stroke) = s.engine.strokes().last() else {
            return Ok(());
        };
        let points: Vec<FPoint> = stroke
            .points
            .iter()
            .map(|p| FPoint {
                x: p.x,
                y: p.y,
                pressure: p.pressure,
            })
            .collect();
        (stroke.color, stroke.base_width, points)
    };
    if points.is_empty() {
        return Ok(());
    }

    // M4：可选 GPU 预处理（默认关，见 drn_bench 的 CPU/GPU 对比）；
    // 失败时保留 M2 的 CPU 路径结果，不让 GPU 问题毁掉用户这一笔。
    let points = match s
        .compute_preprocess
        .then(|| {
            s.renderer
                .as_ref()
                .and_then(|r| r.preprocess(&points, 0.5).ok())
        })
        .flatten()
    {
        Some(processed) if !processed.is_empty() => {
            let _ = s.engine.replace_last_points(processed.clone());
            processed
        }
        _ => points,
    };

    let (id, z) = s.alloc();
    let element = Element {
        id,
        z,
        compressed: true,
        kind: ElementKind::Stroke(FStroke {
            color,
            base_width,
            points,
        }),
    };
    s.doc.elements.push(element.clone());
    s.undo_stack.push(Action::Stroke(element));
    s.redo_stack.clear();
    s.dirty = true;
    s.render_dirty = true;
    s.images_dirty = true;
    let _ = app.emit("drn-doc-changed", ());
    Ok(())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn drn_add_text(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    x: f32,
    y: f32,
    size: f32,
    color: u32,
    bold: bool,
    content: String,
) -> Result<u64, String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let (wx, wy) = s.viewport.screen_to_world(x, y);
    let (id, z) = s.alloc();
    let element = Element {
        id,
        z,
        compressed: false,
        kind: ElementKind::Text(FText {
            x: wx,
            y: wy,
            font_size: size,
            color,
            content,
            bold,
        }),
    };
    s.doc.elements.push(element.clone());
    s.undo_stack.push(Action::Text(element));
    s.redo_stack.clear();
    s.dirty = true;
    let _ = app.emit("drn-doc-changed", ());
    Ok(id)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn drn_add_image(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    format: u8,
    data: Vec<u8>,
) -> Result<u64, String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let (wx, wy) = s.viewport.screen_to_world(x, y);
    let (id, z) = s.alloc();
    let element = Element {
        id,
        z,
        compressed: false,
        kind: ElementKind::Image(FImage {
            x: wx,
            y: wy,
            width,
            height,
            rotation: 0.0,
            format: ImageFormat::try_from(format).map_err(|e| e.to_string())?,
            data,
        }),
    };
    s.doc.elements.push(element.clone());
    s.undo_stack.push(Action::Image(element));
    s.redo_stack.clear();
    s.dirty = true;
    s.render_dirty = true;
    s.images_dirty = true;
    let _ = app.emit("drn-doc-changed", ());
    Ok(id)
}

/// 图片自由变换事务：begin → set* → end，一次拖拽只压一条撤销记录。
#[tauri::command]
fn drn_begin_image_edit(state: State<'_, AppState>, id: u64) -> Result<(), String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let element = s
        .doc
        .elements
        .iter()
        .find(|el| el.id == id)
        .ok_or("图片不存在")?;
    if !matches!(element.kind, ElementKind::Image(_)) {
        return Err("元素不是图片".to_string());
    }
    s.image_edit_old = Some(element.clone());
    Ok(())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn drn_set_image_transform(
    state: State<'_, AppState>,
    id: u64,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    rotation: f32,
) -> Result<(), String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    if s.image_edit_old.as_ref().map(|el| el.id) != Some(id) {
        return Err("未开始的图片变换事务".to_string());
    }
    let element = s
        .doc
        .elements
        .iter_mut()
        .find(|el| el.id == id)
        .ok_or("图片不存在")?;
    let ElementKind::Image(image) = &mut element.kind else {
        return Err("元素不是图片".to_string());
    };
    image.x = x;
    image.y = y;
    image.width = width.max(1.0);
    image.height = height.max(1.0);
    image.rotation = rotation.clamp(-180.0, 180.0);
    s.dirty = true;
    s.render_dirty = true;
    s.images_dirty = true;
    Ok(())
}

#[tauri::command]
fn drn_end_image_edit(state: State<'_, AppState>, app: tauri::AppHandle) -> Result<(), String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let old = s.image_edit_old.take().ok_or("未开始的图片变换事务")?;
    let current = s
        .doc
        .elements
        .iter()
        .find(|el| el.id == old.id)
        .cloned()
        .ok_or("图片不存在")?;
    if current != old {
        s.undo_stack.push(Action::Update(old, current));
        s.redo_stack.clear();
        let _ = app.emit("drn-doc-changed", ());
    }
    Ok(())
}

/// 区域折叠：切换 Frame 的 collapsed 状态，收起后其内部元素不渲染、不参与命中。
#[tauri::command]
fn drn_toggle_frame_collapse(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    id: u64,
) -> Result<bool, String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let Some(element) = s.doc.elements.iter_mut().find(|el| el.id == id) else {
        return Err("Frame 不存在".to_string());
    };
    let ElementKind::Frame(frame) = &mut element.kind else {
        return Err("元素不是 Frame".to_string());
    };
    frame.collapsed = !frame.collapsed;
    let collapsed = frame.collapsed;
    // 笔迹引擎按折叠区域隐藏；图片层同步过滤。
    let regions = drn_core::format::collapsed_regions(&s.doc);
    s.engine.set_hidden_regions(regions);
    s.dirty = true;
    s.render_dirty = true;
    s.images_dirty = true;
    let _ = app.emit("drn-doc-changed", ());
    Ok(collapsed)
}

/// 新增书签（锚点）：记录标题与世界坐标。
#[tauri::command]
fn drn_add_bookmark(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    title: String,
    x: f32,
    y: f32,
) -> Result<usize, String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let title = title.trim().to_string();
    if title.is_empty() {
        return Err("书签标题不能为空".to_string());
    }
    s.doc
        .bookmarks
        .push(drn_core::format::Bookmark { title, x, y });
    let index = s.doc.bookmarks.len() - 1;
    s.dirty = true;
    let _ = app.emit("drn-doc-changed", ());
    Ok(index)
}

#[tauri::command]
fn drn_remove_bookmark(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    index: usize,
) -> Result<(), String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    if index >= s.doc.bookmarks.len() {
        return Err("书签不存在".to_string());
    }
    s.doc.bookmarks.remove(index);
    s.dirty = true;
    let _ = app.emit("drn-doc-changed", ());
    Ok(())
}

/// 跳转到书签：把视口中心对准该锚点。
#[tauri::command]
fn drn_goto_bookmark(
    state: State<'_, AppState>,
    index: usize,
    viewport_w: f32,
    viewport_h: f32,
) -> Result<(), String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let Some(bookmark) = s.doc.bookmarks.get(index).cloned() else {
        return Err("书签不存在".to_string());
    };
    let zoom = s.viewport.zoom;
    s.viewport.offset_x = bookmark.x - viewport_w / (2.0 * zoom);
    s.viewport.offset_y = bookmark.y - viewport_h / (2.0 * zoom);
    s.render_dirty = true;
    Ok(())
}

/// M5 §6.5：在当前拖出的矩形内建 Frame，内部元素按中心点归属。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn drn_add_frame(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    title: String,
) -> Result<u64, String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let (wx, wy) = s.viewport.screen_to_world(x, y);
    let world_w = width / s.viewport.zoom;
    let world_h = height / s.viewport.zoom;
    let children: Vec<u64> = s
        .doc
        .elements
        .iter()
        .filter(|e| !matches!(e.kind, ElementKind::Frame(_)))
        .filter(|e| {
            let (cx, cy) = match &e.kind {
                ElementKind::Stroke(stroke) => match stroke.points.first() {
                    Some(p) => (p.x, p.y),
                    None => return false,
                },
                ElementKind::Text(text) => (text.x, text.y),
                ElementKind::Image(image) => {
                    (image.x + image.width * 0.5, image.y + image.height * 0.5)
                }
                ElementKind::Frame(_) => unreachable!(),
            };
            cx >= wx && cx <= wx + world_w && cy >= wy && cy <= wy + world_h
        })
        .map(|e| e.id)
        .collect();

    let (id, z) = s.alloc();
    let element = Element {
        id,
        z,
        compressed: false,
        kind: ElementKind::Frame(FFrame {
            x: wx,
            y: wy,
            width: world_w,
            height: world_h,
            title,
            children,
            collapsed: false,
        }),
    };
    s.doc.elements.push(element.clone());
    s.undo_stack.push(Action::Frame(element));
    s.redo_stack.clear();
    s.dirty = true;
    let _ = app.emit("drn-doc-changed", ());
    Ok(id)
}

#[tauri::command]
fn drn_focus_frame(
    state: State<'_, AppState>,
    id: u64,
    viewport_w: f32,
    viewport_h: f32,
) -> Result<bool, String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    // 先复制出矩形数值，避免持有 doc 的不可变借用时再改 viewport。
    let frame = s.doc.elements.iter().find_map(|e| match &e.kind {
        ElementKind::Frame(f) if e.id == id => Some((f.x, f.y, f.width, f.height)),
        _ => None,
    });
    let Some((fx, fy, fw, fh)) = frame else {
        return Ok(false);
    };
    if s.saved_viewport.is_none() {
        s.saved_viewport = Some(s.viewport);
    }
    let zoom = (viewport_w / (fw * 1.16).max(1.0))
        .min(viewport_h / (fh * 1.16).max(1.0))
        .clamp(0.1, 8.0);
    s.viewport = Viewport::new(fx - fw * 0.08, fy - fh * 0.08, zoom);
    s.render_dirty = true;
    Ok(true)
}

#[tauri::command]
fn drn_exit_focus(state: State<'_, AppState>) -> Result<(), String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    if let Some(saved) = s.saved_viewport.take() {
        s.viewport = saved;
        s.render_dirty = true;
    }
    Ok(())
}

#[tauri::command]
fn drn_undo(state: State<'_, AppState>, app: tauri::AppHandle) -> Result<bool, String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let Some(action) = s.undo_stack.pop() else {
        return Ok(false);
    };
    if let Action::Update(old, new) = &action {
        if let Some(current) = s.doc.elements.iter_mut().find(|el| el.id == old.id) {
            *current = old.clone();
        }
        let _ = new;
    } else {
        let id = action.element().id;
        s.doc.elements.retain(|e| e.id != id);
        if matches!(action, Action::Stroke(_)) {
            s.engine.undo();
        }
    }
    s.redo_stack.push(action);
    s.dirty = true;
    s.render_dirty = true;
    s.images_dirty = true;
    let _ = app.emit("drn-doc-changed", ());
    Ok(true)
}

#[tauri::command]
fn drn_redo(state: State<'_, AppState>, app: tauri::AppHandle) -> Result<bool, String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let Some(action) = s.redo_stack.pop() else {
        return Ok(false);
    };
    if let Action::Update(old, new) = &action {
        if let Some(current) = s.doc.elements.iter_mut().find(|el| el.id == new.id) {
            *current = new.clone();
        }
        let _ = old;
    } else {
        if matches!(action, Action::Stroke(_)) {
            s.engine.redo();
        }
        s.doc.elements.push(action.element().clone());
    }
    s.undo_stack.push(action);
    s.dirty = true;
    s.render_dirty = true;
    s.images_dirty = true;
    let _ = app.emit("drn-doc-changed", ());
    Ok(true)
}

#[tauri::command]
fn drn_render(state: State<'_, AppState>) -> Result<(), String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    s.render()
}

#[tauri::command]
fn drn_set_compute_preprocess(state: State<'_, AppState>, enabled: bool) -> Result<(), String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    s.compute_preprocess = enabled;
    Ok(())
}

#[tauri::command]
fn drn_set_viewport(
    state: State<'_, AppState>,
    offset_x: f32,
    offset_y: f32,
    zoom: f32,
) -> Result<(), String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    s.viewport = Viewport::new(offset_x, offset_y, zoom);
    s.render_dirty = true;
    Ok(())
}

#[tauri::command]
fn drn_document(state: State<'_, AppState>) -> Result<DocumentDto, String> {
    let s = state.inner.lock().map_err(|e| e.to_string())?;
    Ok(s.document_dto())
}

#[derive(Serialize)]
struct FileEntryDto {
    name: String,
    path: String,
    modified: u64,
    size: u64,
}

/// M4 中栏：列出库文件夹里的 .drn，按修改时间倒序。
#[tauri::command]
fn drn_library_files(folder: String) -> Result<Vec<FileEntryDto>, String> {
    let mut entries = Vec::new();
    for item in std::fs::read_dir(&folder).map_err(|e| e.to_string())? {
        let item = item.map_err(|e| e.to_string())?;
        let path = item.path();
        if !path.is_file()
            || path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| !e.eq_ignore_ascii_case("drn"))
                .unwrap_or(true)
        {
            continue;
        }
        let meta = item.metadata().map_err(|e| e.to_string())?;
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        entries.push(FileEntryDto {
            name: path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("未命名")
                .to_string(),
            path: path.to_string_lossy().to_string(),
            modified,
            size: meta.len(),
        });
    }
    entries.sort_by_key(|e| std::cmp::Reverse(e.modified));
    entries.truncate(200);
    Ok(entries)
}

#[tauri::command]
fn drn_pick_folder() -> Result<Option<String>, String> {
    Ok(rfd::FileDialog::new()
        .pick_folder()
        .map(|p| p.to_string_lossy().to_string()))
}

/// 把若干 PNG 页写成尺寸统一的多页 PDF。
fn write_png_pages_pdf(pages: &[Vec<u8>], path: &std::path::Path) -> Result<(), String> {
    use image::codecs::png::PngDecoder;
    use printpdf::{Image, ImageTransform, Mm, PdfDocument};
    if pages.is_empty() {
        return Err("没有可导出的页面".to_string());
    }
    let first = image::load_from_memory(&pages[0]).map_err(|e| e.to_string())?;
    let (iw, ih) = (first.width() as f32, first.height() as f32);
    let landscape = iw >= ih;
    let (page_w, page_h) = if landscape {
        (297.0, 210.0)
    } else {
        (210.0, 297.0)
    };
    let (doc, first_page, first_layer) =
        PdfDocument::new("DRN Board", Mm(page_w), Mm(page_h), "Canvas");
    let mut page_layers = vec![(first_page, first_layer)];
    for _ in pages.iter().skip(1) {
        let (page, layer) = doc.add_page(Mm(page_w), Mm(page_h), "Canvas");
        page_layers.push((page, layer));
    }
    let (avail_w, avail_h) = (page_w - 20.0, page_h - 20.0);
    for (png, (page, layer)) in pages.iter().zip(page_layers) {
        let decoder = PngDecoder::new(&png[..]).map_err(|e| e.to_string())?;
        let image = Image::try_from(decoder).map_err(|e| e.to_string())?;
        let (w, h) = (image.image.width.0 as f32, image.image.height.0 as f32);
        let dpi = (w * 25.4 / avail_w).max(h * 25.4 / avail_h).max(72.0);
        let (printed_w, printed_h) = (w * 25.4 / dpi, h * 25.4 / dpi);
        image.add_to_layer(
            doc.get_page(page).get_layer(layer),
            ImageTransform {
                translate_x: Some(Mm((page_w - printed_w) / 2.0)),
                translate_y: Some(Mm((page_h - printed_h) / 2.0)),
                dpi: Some(dpi),
                ..Default::default()
            },
        );
    }
    let mut file = std::io::BufWriter::new(std::fs::File::create(path).map_err(|e| e.to_string())?);
    doc.save(&mut file).map_err(|e| e.to_string())
}

/// §6.6 策略 1/2 的基础：当前视口离屏导出 PNG，不写回 `.drn`。
#[tauri::command]
fn drn_export_png(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let Some(path) = rfd::FileDialog::new()
        .add_filter("PNG", &["png"])
        .save_file()
    else {
        return Ok(None);
    };
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let geometry = s.engine.build_geometry();
    let images = decode_image_layers(&s.doc);
    let frames = decode_frame_layers(&s.doc);
    let viewport = s.viewport;
    let renderer = s.renderer.as_mut().ok_or("渲染器未初始化")?;
    let (w, h) = renderer.size();
    let png = renderer
        .render_to_png(&geometry, &images, &frames, viewport, w, h)
        .map_err(|e| e.to_string())?;
    std::fs::write(&path, png).map_err(|e| e.to_string())?;
    Ok(Some(path.to_string_lossy().to_string()))
}

/// §6.6：当前视口导出单页 PDF（只作导出，不回读编辑）。
#[tauri::command]
fn drn_export_pdf(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let Some(path) = rfd::FileDialog::new()
        .add_filter("PDF", &["pdf"])
        .save_file()
    else {
        return Ok(None);
    };
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let geometry = s.engine.build_geometry();
    let images = decode_image_layers(&s.doc);
    let frames = decode_frame_layers(&s.doc);
    let viewport = s.viewport;
    let renderer = s.renderer.as_mut().ok_or("渲染器未初始化")?;
    let (w, h) = renderer.size();
    let png = renderer
        .render_to_png(&geometry, &images, &frames, viewport, w, h)
        .map_err(|e| e.to_string())?;
    drop(s);

    write_png_pages_pdf(&[png], &path)?;
    Ok(Some(path.to_string_lossy().to_string()))
}

/// §6.6 策略 3 / M7：整画布按世界坐标切块，逐块离屏渲染并合成多页 PDF。
#[tauri::command]
fn drn_export_pdf_all(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let Some(path) = rfd::FileDialog::new()
        .add_filter("PDF", &["pdf"])
        .save_file()
    else {
        return Ok(None);
    };
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let Session {
        engine,
        doc,
        renderer,
        ..
    } = &mut *s;
    let bounds = document_bounds(doc).ok_or("空画布，没有可导出的内容")?;
    const TILE_WORLD: f32 = 2048.0;
    const TILE_PX: u32 = 1600;
    let zoom = TILE_PX as f32 / TILE_WORLD;
    let images = decode_image_layers(doc);
    let frames = decode_frame_layers(doc);
    let renderer = renderer.as_mut().ok_or("渲染器未初始化")?;
    let (x0, y0) = (
        (bounds.0 / TILE_WORLD).floor() as i32,
        (bounds.1 / TILE_WORLD).floor() as i32,
    );
    let (x1, y1) = (
        (bounds.2 / TILE_WORLD).floor() as i32,
        (bounds.3 / TILE_WORLD).floor() as i32,
    );
    let mut pages = Vec::with_capacity(((x1 - x0 + 1) * (y1 - y0 + 1)) as usize);
    for tx in x0..=x1 {
        for ty in y0..=y1 {
            let tile = (
                tx as f32 * TILE_WORLD,
                ty as f32 * TILE_WORLD,
                (tx + 1) as f32 * TILE_WORLD,
                (ty + 1) as f32 * TILE_WORLD,
            );
            let geometry = engine.build_geometry_in_bounds(tile.0, tile.1, tile.2, tile.3);
            let visible_images = drn_core::cull_images(images.clone(), tile);
            let visible_frames = drn_core::cull_frames(frames.clone(), tile);
            let viewport = Viewport {
                offset_x: tile.0,
                offset_y: tile.1,
                zoom,
            };
            pages.push(
                renderer
                    .render_to_png(
                        &geometry,
                        &visible_images,
                        &visible_frames,
                        viewport,
                        TILE_PX,
                        TILE_PX,
                    )
                    .map_err(|e| e.to_string())?,
            );
        }
    }
    drop(s);
    write_png_pages_pdf(&pages, &path)?;
    Ok(Some(path.to_string_lossy().to_string()))
}

/// 取走一个展台拍照交接包并插入当前画布（前端启动时与手动刷新时调用）。
/// 图片数据由 Rust 从共享目录读取并校验，WebView 不接触路径。
#[tauri::command]
fn drn_take_pending_handoff(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<Option<ImageDto>, String> {
    let pending = handoff::take_pending_capture()?;
    let Some(pending) = pending else {
        return Ok(None);
    };
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    // 默认窗口 1280×800；用其中心作为落点（screen_to_world 会按 zoom/offset 换算）。
    let (wx, wy) = s.viewport.screen_to_world(640.0, 400.0);
    let scale = (1600.0 / pending.width.max(pending.height) as f32).min(1.0);
    let w = pending.width as f32 * scale;
    let h = pending.height as f32 * scale;
    let (id, z) = s.alloc();
    let element = Element {
        id,
        z,
        compressed: false,
        kind: ElementKind::Image(FImage {
            x: wx - w / 2.0,
            y: wy - h / 2.0,
            width: w,
            height: h,
            rotation: 0.0,
            format: ImageFormat::try_from(pending.format).map_err(|e| e.to_string())?,
            data: pending.data,
        }),
    };
    s.doc.elements.push(element.clone());
    s.undo_stack.push(Action::Image(element));
    s.redo_stack.clear();
    s.dirty = true;
    s.render_dirty = true;
    s.images_dirty = true;
    let _ = app.emit("drn-doc-changed", ());
    Ok(Some(ImageDto {
        id,
        x: wx - w / 2.0,
        y: wy - h / 2.0,
        width: w,
        height: h,
        rotation: 0.0,
    }))
}

#[tauri::command]
fn drn_new(state: State<'_, AppState>, app: tauri::AppHandle) -> Result<(), String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    s.reset();
    let _ = app.emit("drn-doc-changed", ());
    Ok(())
}

fn atomic_write(path: &PathBuf, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("drn.tmp");
    let mut file = File::create(&tmp).map_err(|e| e.to_string())?;
    file.write_all(bytes).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[tauri::command]
fn drn_save(state: State<'_, AppState>, app: tauri::AppHandle) -> Result<Option<String>, String> {
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let path = match &s.path {
        Some(p) => p.clone(),
        None => match rfd::FileDialog::new()
            .add_filter("DRN 画布", &["drn"])
            .save_file()
        {
            Some(p) => p,
            None => return Ok(None),
        },
    };
    let Session { saver, doc, .. } = &mut *s;
    let bytes = saver.encode(doc).map_err(|e| e.to_string())?;
    atomic_write(&path, &bytes)?;
    saver.commit();
    s.path = Some(path.clone());
    s.dirty = false;
    let _ = app.emit("drn-doc-changed", ());
    Ok(path.to_str().map(str::to_string))
}

/// 自动保存：已有路径直接覆盖，无路径时返回 None 让前端弹出首次保存对话框。
#[tauri::command]
fn drn_save_current(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<Option<String>, String> {
    let path = {
        let s = state.inner.lock().map_err(|e| e.to_string())?;
        match s.path.clone() {
            Some(p) => p,
            None => return Ok(None),
        }
    };
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let Session { saver, doc, .. } = &mut *s;
    let bytes = saver.encode(doc).map_err(|e| e.to_string())?;
    atomic_write(&path, &bytes)?;
    saver.commit();
    s.path = Some(path.clone());
    s.dirty = false;
    let _ = app.emit("drn-doc-changed", ());
    Ok(path.to_str().map(str::to_string))
}

#[tauri::command]
fn drn_open_path(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    path: String,
) -> Result<(), String> {
    let path = PathBuf::from(path);
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    let doc = read_drn(&mut bytes.as_slice()).map_err(|e| e.to_string())?;
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    s.reset();
    for element in &doc.elements {
        if let ElementKind::Stroke(stroke) = &element.kind {
            s.engine.begin_stroke(stroke.color, stroke.base_width);
            for (i, point) in stroke.points.iter().enumerate() {
                s.engine.add_point(InputPoint {
                    x: point.x,
                    y: point.y,
                    pressure: point.pressure,
                    timestamp_ms: i as u64 * 16,
                });
            }
            s.engine.end_stroke();
        }
    }
    s.doc = doc;
    s.next_id = s.doc.elements.iter().map(|e| e.id).max().unwrap_or(0) + 1;
    s.next_z = s.doc.elements.iter().map(|e| e.z).max().unwrap_or(0) + 1;
    // 打开文档时按已折叠的 Frame 设置隐藏区域。
    let regions = drn_core::format::collapsed_regions(&s.doc);
    s.engine.set_hidden_regions(regions);
    s.path = Some(path);
    s.dirty = false;
    let _ = app.emit("drn-doc-changed", ());
    Ok(())
}

#[tauri::command]
fn drn_open(state: State<'_, AppState>, app: tauri::AppHandle) -> Result<Option<String>, String> {
    let path = match rfd::FileDialog::new()
        .add_filter("DRN 画布", &["drn"])
        .pick_file()
    {
        Some(p) => p,
        None => return Ok(None),
    };
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    let doc = read_drn(&mut bytes.as_slice()).map_err(|e| e.to_string())?;

    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    s.reset();
    for element in &doc.elements {
        if let ElementKind::Stroke(stroke) = &element.kind {
            s.engine.begin_stroke(stroke.color, stroke.base_width);
            for (i, point) in stroke.points.iter().enumerate() {
                s.engine.add_point(InputPoint {
                    x: point.x,
                    y: point.y,
                    pressure: point.pressure,
                    timestamp_ms: i as u64 * 16,
                });
            }
            s.engine.end_stroke();
        }
    }
    s.doc = doc;
    s.next_id = s.doc.elements.iter().map(|e| e.id).max().unwrap_or(0) + 1;
    s.next_z = s.doc.elements.iter().map(|e| e.z).max().unwrap_or(0) + 1;
    s.path = Some(path.clone());
    s.dirty = false;
    let _ = app.emit("drn-doc-changed", ());
    Ok(path.to_str().map(str::to_string))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mut builder = tauri::Builder::default();

    // 深链：single-instance 必须是第一个注册的插件；deep-link 事件由前端监听。
    #[cfg(desktop)]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|_app, _argv, _cwd| {
            // argv 里可能带 drafftink://...；deep-link 插件已触发同名事件，无需重复处理。
        }));
    }
    builder = builder.plugin(tauri_plugin_deep_link::init());

    builder
        .setup(|app| {
            let window = app.get_webview_window("main").ok_or("主窗口不存在")?;
            let size = window.inner_size().map_err(|e| e.to_string())?;
            let renderer =
                pollster::block_on(Renderer::new(window.clone(), size.width, size.height)).ok();
            if renderer.is_none() {
                eprintln!("wgpu 初始化失败：画布将不可用，UI 与持久化仍可使用");
            }
            app.manage(AppState {
                inner: Mutex::new(Session::new(renderer)),
            });

            let handle = app.handle().clone();
            window.on_window_event(move |event| {
                let resize = match event {
                    tauri::WindowEvent::Resized(size) => Some((size.width, size.height)),
                    // Windows 全屏/最大化切换时可能只变 DPI，不一定走 Resized。
                    tauri::WindowEvent::ScaleFactorChanged { new_inner_size, .. } => {
                        Some((new_inner_size.width, new_inner_size.height))
                    }
                    _ => None,
                };
                if let Some((width, height)) = resize {
                    let state = handle.state::<AppState>();
                    if let Ok(mut session) = state.inner.lock() {
                        if let Some(renderer) = session.renderer.as_mut() {
                            renderer.resize(width, height);
                            renderer.reconfigure();
                        }
                        session.render_dirty = true;
                    };
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            drn_set_metrics,
            drn_toggle_fullscreen,
            drn_begin_stroke,
            drn_add_points,
            drn_end_stroke,
            drn_add_text,
            drn_add_image,
            drn_take_pending_handoff,
            drn_begin_image_edit,
            drn_set_image_transform,
            drn_end_image_edit,
            drn_toggle_frame_collapse,
            drn_add_bookmark,
            drn_remove_bookmark,
            drn_goto_bookmark,
            drn_add_frame,
            drn_focus_frame,
            drn_exit_focus,
            drn_undo,
            drn_redo,
            drn_render,
            drn_set_viewport,
            drn_set_compute_preprocess,
            drn_document,
            drn_library_files,
            drn_pick_folder,
            drn_new,
            drn_save,
            drn_save_current,
            drn_open,
            drn_open_path,
            drn_export_png,
            drn_export_pdf,
            drn_export_pdf_all,
        ])
        .run(tauri::generate_context!())
        .expect("DRN 桌面壳启动失败");
}
