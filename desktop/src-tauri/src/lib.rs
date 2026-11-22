//! Tauri 2 桌面壳（M3，设计文档 v0.2 §6）。
//!
//! 单一真源：`DrnFile` 保存全部元素；Stroke 的平滑/几何交给 `StrokeEngine`，
//! Text / Image 以 DOM 覆盖层呈现在 Vue 里，避免 M3 引入文字排版与图片采样的复杂度。
//! wgpu Surface 直接建在 Tauri 原生窗口上，WebView 透明区露出画布（§11 待验证项在此验证）。

use drn_core::format::{
    read_drn, to_bytes, DrnFile, Element, ElementKind, Frame as FFrame, Image as FImage,
    ImageFormat, Point as FPoint, Stroke as FStroke, Text as FText,
};
use drn_core::render::{decode_image_layers, ImageLayer, Renderer, Viewport};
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
}

impl Action {
    fn element(&self) -> &Element {
        match self {
            Action::Stroke(e) | Action::Text(e) | Action::Image(e) | Action::Frame(e) => e,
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
}

#[derive(Serialize)]
struct DocumentDto {
    overlays: Vec<OverlayDto>,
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
        if let Some(renderer) = self.renderer.as_mut() {
            let geometry = self.engine.build_geometry();
            let layers = self.image_layers.clone();
            renderer
                .render_with_images(&geometry, &layers, &[], self.viewport)
                .map_err(|e| e.to_string())?;
        }
        self.render_dirty = false;
        Ok(())
    }

    fn document_dto(&self) -> DocumentDto {
        let mut overlays = Vec::new();
        for element in &self.doc.elements {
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
                    },
                ),
                ElementKind::Stroke(_) => continue,
            };
            let _ = kind;
            overlays.push(dto);
        }
        DocumentDto {
            overlays,
            offset_x: self.viewport.offset_x,
            offset_y: self.viewport.offset_y,
            zoom: self.viewport.zoom,
            dpr: self.dpr,
            path: self.path.as_ref().and_then(|p| p.to_str()).map(str::to_string),
            dirty: self.dirty,
            stroke_count: self.doc.elements.iter().filter(|e| matches!(e.kind, ElementKind::Stroke(_))).count(),
        }
    }

    fn reset(&mut self) {
        self.engine.clear();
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
    }
}

struct AppState {
    inner: Mutex<Session>,
}

// --- 命令 -----------------------------------------------------------------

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
        .then(|| s.renderer.as_ref().and_then(|r| r.preprocess(&points, 0.5).ok()))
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
    let id = action.element().id;
    s.doc.elements.retain(|e| e.id != id);
    if matches!(action, Action::Stroke(_)) {
        s.engine.undo();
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
    if matches!(action, Action::Stroke(_)) {
        s.engine.redo();
    }
    s.doc.elements.push(action.element().clone());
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
fn drn_set_compute_preprocess(
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<(), String> {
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
            name: path.file_stem().and_then(|s| s.to_str()).unwrap_or("未命名").to_string(),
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
    Ok(rfd::FileDialog::new().pick_folder().map(|p| p.to_string_lossy().to_string()))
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
        None => match rfd::FileDialog::new().add_filter("DRN 画布", &["drn"]).save_file() {
            Some(p) => p,
            None => return Ok(None),
        },
    };
    let bytes = to_bytes(&s.doc).map_err(|e| e.to_string())?;
    atomic_write(&path, &bytes)?;
    s.path = Some(path.clone());
    s.dirty = false;
    let _ = app.emit("drn-doc-changed", ());
    Ok(path.to_str().map(str::to_string))
}

/// 自动保存：已有路径直接覆盖，无路径时返回 None 让前端弹出首次保存对话框。
#[tauri::command]
fn drn_save_current(state: State<'_, AppState>, app: tauri::AppHandle) -> Result<Option<String>, String> {
    let path = {
        let s = state.inner.lock().map_err(|e| e.to_string())?;
        match s.path.clone() {
            Some(p) => p,
            None => return Ok(None),
        }
    };
    let mut s = state.inner.lock().map_err(|e| e.to_string())?;
    let bytes = to_bytes(&s.doc).map_err(|e| e.to_string())?;
    atomic_write(&path, &bytes)?;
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
    s.path = Some(path);
    s.dirty = false;
    let _ = app.emit("drn-doc-changed", ());
    Ok(())
}

#[tauri::command]
fn drn_open(state: State<'_, AppState>, app: tauri::AppHandle) -> Result<Option<String>, String> {
    let path = match rfd::FileDialog::new().add_filter("DRN 画布", &["drn"]).pick_file() {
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
    tauri::Builder::default()
        .setup(|app| {
            let window = app
                .get_webview_window("main")
                .ok_or("主窗口不存在")?;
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
                if let tauri::WindowEvent::Resized(size) = event {
                    let state = handle.state::<AppState>();
                    if let Ok(mut session) = state.inner.lock() {
                        if let Some(renderer) = session.renderer.as_mut() {
                            renderer.resize(size.width, size.height);
                        }
                        session.render_dirty = true;
                    };
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            drn_set_metrics,
            drn_begin_stroke,
            drn_add_points,
            drn_end_stroke,
            drn_add_text,
            drn_add_image,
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
        ])
        .run(tauri::generate_context!())
        .expect("DRN 桌面壳启动失败");
}
