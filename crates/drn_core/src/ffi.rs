//! C ABI（设计文档 §7）：不透明句柄 + 稳定错误码 + FFI 边界禁止 panic 跨越。
//!
//! 错误码：0 OK / 1 空指针或无效句柄 / 2 无效 .drn / 3 IO / 4 GPU / 5 未知元素 / 6 内存或 panic。
//! 这是给 Android JNI 与 Swift C-interop 的兜底通道；优先仍推荐 uniffi 生成绑定。

// C ABI 入口由 JVM / 平台层调用；每个函数都显式校验句柄与长度。
// clippy 的 not_unsafe_ptr_arg_deref 面向 Rust 直接调用者，这里以 C 边界语义为准。
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use crate::format::{
    read_drn, to_bytes, DrnError, DrnFile, Element, ElementKind, Frame as FFrame, ImageFormat,
    Point as FPoint, Stroke as FStroke, Text as FText,
};
use crate::render::{RenderError, Renderer, Viewport};
use crate::stroke::{InputPoint, StrokeEngine};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::fs::File;
use std::io::Write;
use std::panic::{catch_unwind, AssertUnwindSafe};

pub const DRN_OK: c_int = 0;
pub const DRN_ERR_HANDLE: c_int = 1;
pub const DRN_ERR_FORMAT: c_int = 2;
pub const DRN_ERR_IO: c_int = 3;
pub const DRN_ERR_GPU: c_int = 4;
pub const DRN_ERR_UNKNOWN_TYPE: c_int = 5;
pub const DRN_ERR_MEMORY: c_int = 6;

/// 采集层满结构（§3.3）。tilt / timestamp 在 v1 只参与实时处理，不落盘（ADR-008）。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Point {
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
    pub tilt_x: f32,
    pub tilt_y: f32,
    pub timestamp_ms: u64,
}

struct FfiEngine {
    engine: StrokeEngine,
    doc: DrnFile,
    viewport: Viewport,
    renderer: Option<Renderer>,
    color: u32,
    base_width: f32,
    next_id: u64,
    next_z: i32,
    /// (元素, 是否需要同步撤销 StrokeEngine)
    undo_stack: Vec<(Element, bool)>,
    redo_stack: Vec<(Element, bool)>,
    saved_viewport: Option<Viewport>,
}

impl FfiEngine {
    fn new() -> Self {
        Self {
            engine: StrokeEngine::new(),
            doc: DrnFile::default(),
            viewport: Viewport::default(),
            renderer: None,
            color: 0xff3366ff,
            base_width: 8.0,
            next_id: 1,
            next_z: 0,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            saved_viewport: None,
        }
    }

    fn alloc(&mut self) -> (u64, i32) {
        let id = self.next_id;
        self.next_id += 1;
        let z = self.next_z;
        self.next_z += 1;
        (id, z)
    }

    fn push_element(&mut self, kind: ElementKind, compressed: bool) -> c_int {
        let (id, z) = self.alloc();
        let needs_engine_undo = matches!(kind, ElementKind::Stroke(_));
        let element = Element {
            id,
            z,
            compressed,
            kind,
        };
        self.doc.elements.push(element.clone());
        self.undo_stack.push((element, needs_engine_undo));
        self.redo_stack.clear();
        DRN_OK
    }

    fn load_doc(&mut self, doc: DrnFile) {
        self.engine.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.saved_viewport = None;
        for element in &doc.elements {
            if let ElementKind::Stroke(stroke) = &element.kind {
                self.engine.begin_stroke(stroke.color, stroke.base_width);
                for (i, p) in stroke.points.iter().enumerate() {
                    self.engine.add_point(InputPoint {
                        x: p.x,
                        y: p.y,
                        pressure: p.pressure,
                        timestamp_ms: i as u64 * 16,
                    });
                }
                self.engine.end_stroke();
            }
        }
        self.doc = doc;
        self.next_id = self.doc.elements.iter().map(|e| e.id).max().unwrap_or(0) + 1;
        self.next_z = self.doc.elements.iter().map(|e| e.z).max().unwrap_or(0) + 1;
    }
}

fn map_drn_error(e: &DrnError) -> c_int {
    match e {
        DrnError::Io(_) => DRN_ERR_IO,
        DrnError::UnknownElementType(_) | DrnError::UnknownImageFormat(_) => DRN_ERR_UNKNOWN_TYPE,
        _ => DRN_ERR_FORMAT,
    }
}

fn map_render_error(e: &RenderError) -> c_int {
    match e {
        RenderError::NoSurfaceConfig | RenderError::NoAdapter | RenderError::Surface(_) => {
            DRN_ERR_GPU
        }
        RenderError::CreateSurface(_) | RenderError::RequestDevice(_) | RenderError::Compute(_) => {
            DRN_ERR_GPU
        }
    }
}

unsafe fn as_engine<'a>(ptr: *mut c_void) -> Result<&'a mut FfiEngine, c_int> {
    if ptr.is_null() {
        return Err(DRN_ERR_HANDLE);
    }
    Ok(&mut *(ptr as *mut FfiEngine))
}

unsafe fn read_cstr(ptr: *const c_char) -> Result<String, c_int> {
    if ptr.is_null() {
        return Err(DRN_ERR_HANDLE);
    }
    CStr::from_ptr(ptr)
        .to_str()
        .map(str::to_string)
        .map_err(|_| DRN_ERR_HANDLE)
}

/// 所有导出函数都经过这里：任何 panic 都被截住，转成错误码 6。
macro_rules! ffi {
    ($body:expr) => {
        match catch_unwind(AssertUnwindSafe(|| $body)) {
            Ok(code) => code,
            Err(_) => DRN_ERR_MEMORY as _,
        }
    };
}

#[no_mangle]
pub extern "C" fn drn_create() -> *mut c_void {
    let engine = catch_unwind(FfiEngine::new).unwrap_or_else(|_| FfiEngine::new());
    Box::into_raw(Box::new(engine)) as *mut c_void
}

#[no_mangle]
pub extern "C" fn drn_destroy(engine: *mut c_void) -> c_int {
    ffi!({
        if engine.is_null() {
            DRN_ERR_HANDLE
        } else {
            drop(unsafe { Box::from_raw(engine as *mut FfiEngine) });
            DRN_OK
        }
    })
}

/// platform: 0=Wayland 1=ANativeWindow 2=CAMetalLayer。v1 仅实现 1（Android）。
#[no_mangle]
pub extern "C" fn drn_init_surface(engine: *mut c_void, native_window: *mut c_void, platform: u32) -> c_int {
    ffi!({
        let e = match unsafe { as_engine(engine) } {
            Ok(e) => e,
            Err(code) => return code,
        };
        if platform != 1 {
            return DRN_ERR_GPU;
        }
        match unsafe { Renderer::from_android_native_window(native_window, 1280, 800) } {
            Ok(renderer) => {
                e.renderer = Some(renderer);
                DRN_OK
            }
            Err(err) => map_render_error(&err),
        }
    })
}

#[no_mangle]
pub extern "C" fn drn_destroy_surface(engine: *mut c_void) -> c_int {
    ffi!({
        match unsafe { as_engine(engine) } {
            Ok(e) => {
                e.renderer = None;
                DRN_OK
            }
            Err(code) => code,
        }
    })
}

#[no_mangle]
pub extern "C" fn drn_begin_stroke(engine: *mut c_void, color: u32, base_width: f32) -> c_int {
    ffi!({
        let e = match unsafe { as_engine(engine) } {
            Ok(e) => e,
            Err(code) => return code,
        };
        e.color = color;
        e.base_width = base_width;
        e.engine.begin_stroke(color, base_width);
        DRN_OK
    })
}

fn add_one(e: &mut FfiEngine, p: Point) {
    let (x, y) = e.viewport.screen_to_world(p.x, p.y);
    e.engine.add_point(InputPoint {
        x,
        y,
        pressure: p.pressure,
        timestamp_ms: p.timestamp_ms,
    });
}

#[no_mangle]
pub extern "C" fn drn_add_point(engine: *mut c_void, p: Point) -> c_int {
    ffi!({
        let e = match unsafe { as_engine(engine) } {
            Ok(e) => e,
            Err(code) => return code,
        };
        add_one(e, p);
        DRN_OK
    })
}

#[no_mangle]
pub extern "C" fn drn_add_points(engine: *mut c_void, pts: *const Point, len: u32) -> c_int {
    ffi!({
        let e = match unsafe { as_engine(engine) } {
            Ok(e) => e,
            Err(code) => return code,
        };
        if len > 0 && pts.is_null() {
            return DRN_ERR_HANDLE;
        }
        let slice = unsafe { std::slice::from_raw_parts(pts, len as usize) };
        for p in slice {
            add_one(e, *p);
        }
        DRN_OK
    })
}

#[no_mangle]
pub extern "C" fn drn_end_stroke(engine: *mut c_void) -> c_int {
    ffi!({
        let e = match unsafe { as_engine(engine) } {
            Ok(e) => e,
            Err(code) => return code,
        };
        e.engine.end_stroke();
        let (color, base_width, points) = {
            let Some(stroke) = e.engine.strokes().last() else {
                return DRN_OK;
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
            return DRN_OK;
        }
        e.push_element(
            ElementKind::Stroke(FStroke {
                color,
                base_width,
                points,
            }),
            true,
        )
    })
}

#[no_mangle]
pub extern "C" fn drn_set_viewport(engine: *mut c_void, ox: f32, oy: f32, zoom: f32) -> c_int {
    ffi!({
        match unsafe { as_engine(engine) } {
            Ok(e) => {
                e.viewport = Viewport::new(ox, oy, zoom);
                DRN_OK
            }
            Err(code) => code,
        }
    })
}

/// M5：在当前视口坐标 (x,y,w,h) 处建 Frame，内部元素按中心点归属。
#[no_mangle]
pub extern "C" fn drn_add_frame(
    engine: *mut c_void,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    title: *const c_char,
) -> c_int {
    ffi!({
        let e = match unsafe { as_engine(engine) } {
            Ok(e) => e,
            Err(code) => return code,
        };
        let title = match unsafe { read_cstr(title) } {
            Ok(s) => s,
            Err(code) => return code,
        };
        let (wx, wy) = e.viewport.screen_to_world(x, y);
        let world_w = width / e.viewport.zoom;
        let world_h = height / e.viewport.zoom;
        let children: Vec<u64> = e
            .doc
            .elements
            .iter()
            .filter(|el| !matches!(el.kind, ElementKind::Frame(_)))
            .filter(|el| {
                let (cx, cy) = match &el.kind {
                    ElementKind::Stroke(s) => match s.points.first() {
                        Some(p) => (p.x, p.y),
                        None => return false,
                    },
                    ElementKind::Text(t) => (t.x, t.y),
                    ElementKind::Image(i) => {
                        (i.x + i.width * 0.5, i.y + i.height * 0.5)
                    }
                    ElementKind::Frame(_) => unreachable!(),
                };
                cx >= wx && cx <= wx + world_w && cy >= wy && cy <= wy + world_h
            })
            .map(|el| el.id)
            .collect();
        e.push_element(
            ElementKind::Frame(FFrame {
                x: wx,
                y: wy,
                width: world_w,
                height: world_h,
                title,
                children,
            }),
            false,
        )
    })
}

/// 返回屏幕点落在哪个 Frame 内；0 表示空白。
#[no_mangle]
pub extern "C" fn drn_frame_at(engine: *mut c_void, x: f32, y: f32) -> u64 {
    ffi!({
        let e = match unsafe { as_engine(engine) } {
            Ok(e) => e,
            Err(_) => return 0,
        };
        let (wx, wy) = e.viewport.screen_to_world(x, y);
        e.doc
            .elements
            .iter()
            .filter(|el| matches!(el.kind, ElementKind::Frame(_)))
            .find(|el| {
                if let ElementKind::Frame(f) = &el.kind {
                    wx >= f.x && wx <= f.x + f.width && wy >= f.y && wy <= f.y + f.height
                } else {
                    false
                }
            })
            .map(|el| el.id)
            .unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn drn_focus_frame(
    engine: *mut c_void,
    id: u64,
    viewport_w: f32,
    viewport_h: f32,
) -> c_int {
    ffi!({
        let e = match unsafe { as_engine(engine) } {
            Ok(e) => e,
            Err(code) => return code,
        };
        let rect = e.doc.elements.iter().find_map(|el| match &el.kind {
            ElementKind::Frame(f) if el.id == id => Some((f.x, f.y, f.width, f.height)),
            _ => None,
        });
        let Some((fx, fy, fw, fh)) = rect else {
            return DRN_ERR_FORMAT;
        };
        if e.saved_viewport.is_none() {
            e.saved_viewport = Some(e.viewport);
        }
        let zoom = (viewport_w / (fw * 1.16).max(1.0))
            .min(viewport_h / (fh * 1.16).max(1.0))
            .clamp(0.1, 8.0);
        e.viewport = Viewport::new(fx - fw * 0.08, fy - fh * 0.08, zoom);
        DRN_OK
    })
}

#[no_mangle]
pub extern "C" fn drn_exit_focus(engine: *mut c_void) -> c_int {
    ffi!({
        match unsafe { as_engine(engine) } {
            Ok(e) => {
                if let Some(saved) = e.saved_viewport.take() {
                    e.viewport = saved;
                }
                DRN_OK
            }
            Err(code) => code,
        }
    })
}

#[no_mangle]
pub extern "C" fn drn_add_text(
    engine: *mut c_void,
    x: f32,
    y: f32,
    size: f32,
    color: u32,
    bold: u8,
    utf8: *const c_char,
) -> c_int {
    ffi!({
        let e = match unsafe { as_engine(engine) } {
            Ok(e) => e,
            Err(code) => return code,
        };
        let content = match unsafe { read_cstr(utf8) } {
            Ok(s) => s,
            Err(code) => return code,
        };
        let (wx, wy) = e.viewport.screen_to_world(x, y);
        e.push_element(
            ElementKind::Text(FText {
                x: wx,
                y: wy,
                font_size: size,
                color,
                content,
                bold: bold != 0,
            }),
            false,
        )
    })
}

#[no_mangle]
pub extern "C" fn drn_add_image(
    engine: *mut c_void,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    format: u8,
    data: *const u8,
    len: u32,
) -> c_int {
    ffi!({
        let e = match unsafe { as_engine(engine) } {
            Ok(e) => e,
            Err(code) => return code,
        };
        if len > 0 && data.is_null() {
            return DRN_ERR_HANDLE;
        }
        let format = match ImageFormat::try_from(format) {
            Ok(f) => f,
            Err(_) => return DRN_ERR_UNKNOWN_TYPE,
        };
        let bytes = if len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(data, len as usize) }.to_vec()
        };
        let (wx, wy) = e.viewport.screen_to_world(x, y);
        e.push_element(
            ElementKind::Image(crate::format::Image {
                x: wx,
                y: wy,
                width: w,
                height: h,
                format,
                data: bytes,
            }),
            false,
        )
    })
}

#[no_mangle]
pub extern "C" fn drn_render(engine: *mut c_void) -> c_int {
    ffi!({
        let e = match unsafe { as_engine(engine) } {
            Ok(e) => e,
            Err(code) => return code,
        };
        let Some(renderer) = e.renderer.as_mut() else {
            return DRN_ERR_GPU;
        };
        let geometry = e.engine.build_geometry();
        let frames = crate::render::decode_frame_layers(&e.doc);
        match renderer.render_with_images(&geometry, &[], &frames, e.viewport) {
            Ok(()) => DRN_OK,
            Err(err) => map_render_error(&err),
        }
    })
}

#[no_mangle]
pub extern "C" fn drn_resize(engine: *mut c_void, w: u32, h: u32, _scale: f32) -> c_int {
    ffi!({
        match unsafe { as_engine(engine) } {
            Ok(e) => {
                if let Some(renderer) = e.renderer.as_mut() {
                    renderer.resize(w, h);
                }
                DRN_OK
            }
            Err(code) => code,
        }
    })
}

#[no_mangle]
pub extern "C" fn drn_new(engine: *mut c_void) -> c_int {
    ffi!({
        match unsafe { as_engine(engine) } {
            Ok(e) => {
                // Surface 与窗口绑定，不能随文档一起丢弃。
                let renderer = e.renderer.take();
                *e = FfiEngine::new();
                e.renderer = renderer;
                DRN_OK
            }
            Err(code) => code,
        }
    })
}

#[no_mangle]
pub extern "C" fn drn_save(engine: *mut c_void, path: *const c_char) -> c_int {
    ffi!({
        let e = match unsafe { as_engine(engine) } {
            Ok(e) => e,
            Err(code) => return code,
        };
        let path = match unsafe { read_cstr(path) } {
            Ok(p) => p,
            Err(code) => return code,
        };
        let bytes = match to_bytes(&e.doc) {
            Ok(b) => b,
            Err(err) => return map_drn_error(&err),
        };
        let tmp = format!("{path}.tmp");
        let write = (|| -> std::io::Result<()> {
            let mut file = File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, &path)
        })();
        match write {
            Ok(()) => DRN_OK,
            Err(_) => DRN_ERR_IO,
        }
    })
}

#[no_mangle]
pub extern "C" fn drn_load(engine: *mut c_void, path: *const c_char) -> c_int {
    ffi!({
        let e = match unsafe { as_engine(engine) } {
            Ok(e) => e,
            Err(code) => return code,
        };
        let path = match unsafe { read_cstr(path) } {
            Ok(p) => p,
            Err(code) => return code,
        };
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(_) => return DRN_ERR_IO,
        };
        match read_drn(&mut bytes.as_slice()) {
            Ok(doc) => {
                e.load_doc(doc);
                DRN_OK
            }
            Err(err) => map_drn_error(&err),
        }
    })
}

/// 视口 PNG 导出安排在 M6；此处明确返回「未知操作」，不伪造成功。
#[no_mangle]
pub extern "C" fn drn_export_png(_engine: *mut c_void, _path: *const c_char) -> c_int {
    DRN_ERR_UNKNOWN_TYPE
}

#[no_mangle]
pub extern "C" fn drn_undo(engine: *mut c_void) -> c_int {
    ffi!({
        match unsafe { as_engine(engine) } {
            Ok(e) => match e.undo_stack.pop() {
                Some((element, needs_engine_undo)) => {
                    e.doc.elements.retain(|el| el.id != element.id);
                    if needs_engine_undo {
                        e.engine.undo();
                    }
                    e.redo_stack.push((element, needs_engine_undo));
                    DRN_OK
                }
                None => DRN_ERR_FORMAT,
            },
            Err(code) => code,
        }
    })
}

#[no_mangle]
pub extern "C" fn drn_redo(engine: *mut c_void) -> c_int {
    ffi!({
        match unsafe { as_engine(engine) } {
            Ok(e) => match e.redo_stack.pop() {
                Some((element, needs_engine_undo)) => {
                    if needs_engine_undo {
                        e.engine.redo();
                    }
                    e.doc.elements.push(element.clone());
                    e.undo_stack.push((element, needs_engine_undo));
                    DRN_OK
                }
                None => DRN_ERR_FORMAT,
            },
            Err(code) => code,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::ptr;

    #[test]
    fn null_handles_return_stable_errors() {
        assert_eq!(drn_destroy(ptr::null_mut()), DRN_ERR_HANDLE);
        assert_eq!(drn_begin_stroke(ptr::null_mut(), 0, 1.0), DRN_ERR_HANDLE);
        assert_eq!(drn_render(ptr::null_mut()), DRN_ERR_HANDLE);
        assert_eq!(drn_add_points(ptr::null_mut(), ptr::null(), 1), DRN_ERR_HANDLE);
    }

    #[test]
    fn stroke_lifecycle_and_roundtrip_via_c_abi() {
        let engine = drn_create();
        assert!(!engine.is_null());
        assert_eq!(drn_begin_stroke(engine, 0xff3366ff, 8.0), DRN_OK);
        let points = [
            Point { x: 0.0, y: 0.0, pressure: 0.5, tilt_x: 0.0, tilt_y: 0.0, timestamp_ms: 0 },
            Point { x: 1.0, y: 0.0, pressure: 0.8, tilt_x: 0.0, tilt_y: 0.0, timestamp_ms: 16 },
        ];
        assert_eq!(drn_add_points(engine, points.as_ptr(), points.len() as u32), DRN_OK);
        assert_eq!(drn_end_stroke(engine), DRN_OK);

        let path = std::env::temp_dir().join("drn_ffi_roundtrip.drn");
        let c_path = CString::new(path.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(drn_save(engine, c_path.as_ptr()), DRN_OK);
        assert_eq!(drn_undo(engine), DRN_OK);
        assert_eq!(drn_load(engine, c_path.as_ptr()), DRN_OK);
        assert_eq!(drn_destroy(engine), DRN_OK);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn point_layout_matches_spec() {
        assert_eq!(std::mem::size_of::<Point>(), 32); // 5*f32 + 4B padding + u64
    }
}
