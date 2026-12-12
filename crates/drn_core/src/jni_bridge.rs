//! Android JNI 桥：Kotlin SurfaceView 把 MotionEvent 拆成 float[] 喂给 C ABI。
//! 只在 Android target 编译；桌面端完全不受影响。

use crate::ffi;
use jni::objects::{JByteArray, JClass, JFloatArray, JLongArray, JString, ReleaseMode};
use jni::sys::{jbyteArray, jfloat, jfloatArray, jint, jlong, jlongArray, jobject, jstring};
use jni::JNIEnv;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Mutex;

#[link(name = "android")]
extern "C" {
    fn ANativeWindow_fromSurface(env: *mut c_void, surface: jobject) -> *mut c_void;
    fn ANativeWindow_release(window: *mut c_void);
}

/// ANativeWindow* 只在 JNI 线程上增删，用显式 Send 包装让全局表通过静态检查。
struct WindowPtr(*mut c_void);
unsafe impl Send for WindowPtr {}

/// 每个引擎句柄对应的 ANativeWindow 强引用，destroy_surface / destroy 时释放。
static WINDOWS: Mutex<Option<HashMap<i64, WindowPtr>>> = Mutex::new(None);

fn remember_window(handle: jlong, window: *mut c_void) {
    if let Ok(mut map) = WINDOWS.lock() {
        let map = map.get_or_insert_with(HashMap::new);
        if let Some(old) = map.insert(handle, WindowPtr(window)) {
            unsafe { ANativeWindow_release(old.0) };
        }
    }
}

fn release_window(handle: jlong) {
    if let Ok(mut map) = WINDOWS.lock() {
        if let Some(window) = map.as_mut().and_then(|m| m.remove(&handle)) {
            unsafe { ANativeWindow_release(window.0) };
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeCreate(
    _env: JNIEnv,
    _class: JClass,
) -> jlong {
    ffi::drn_create() as jlong
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeDestroy(_env: JNIEnv, _class: JClass, handle: jlong) {
    release_window(handle);
    ffi::drn_destroy(handle as *mut c_void);
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeInitSurface(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
    surface: jobject,
) -> jint {
    if surface.is_null() {
        return ffi::DRN_ERR_HANDLE;
    }
    // ANativeWindow_fromSurface 的第一个参数是 JNIEnv*，不是 JavaVM*。
    // 传错会让 ART 把 JavaVM 当 JNIEnv 解引用，破坏 local reference 表 →
    // "GC tried to mark invalid reference" / SIGABRT（鸿蒙 4.2 上实测）。
    let window = unsafe { ANativeWindow_fromSurface(env.get_raw() as *mut c_void, surface) };
    if window.is_null() {
        return ffi::DRN_ERR_GPU;
    }
    let code = ffi::drn_init_surface(handle as *mut c_void, window, 1);
    if code == ffi::DRN_OK {
        remember_window(handle, window);
    } else {
        unsafe { ANativeWindow_release(window) };
    }
    code
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeDestroySurface(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jint {
    release_window(handle);
    ffi::drn_destroy_surface(handle as *mut c_void)
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeBeginStroke(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    color: jint,
    width: jfloat,
) -> jint {
    ffi::drn_begin_stroke(handle as *mut c_void, color as u32, width)
}

/// coords 三元组 [x, y, pressure]，timestamps 与点一一对应。
#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeAddPoints(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    coords: jfloatArray,
    timestamps: jlongArray,
) -> jint {
    let coords = unsafe { JFloatArray::from_raw(coords) };
    let timestamps = unsafe { JLongArray::from_raw(timestamps) };
    let coords = match unsafe { env.get_array_elements(&coords, ReleaseMode::NoCopyBack) } {
        Ok(v) => v,
        Err(_) => return ffi::DRN_ERR_HANDLE,
    };
    let times = match unsafe { env.get_array_elements(&timestamps, ReleaseMode::NoCopyBack) } {
        Ok(v) => v,
        Err(_) => return ffi::DRN_ERR_HANDLE,
    };
    let floats: &[jfloat] = &coords;
    let stamp_slice: &[jlong] = &times;
    let count = (floats.len() / 3).min(stamp_slice.len());
    if count == 0 {
        return ffi::DRN_OK;
    }
    let points: Vec<ffi::Point> = (0..count)
        .map(|i| ffi::Point {
            x: floats[i * 3],
            y: floats[i * 3 + 1],
            pressure: floats[i * 3 + 2],
            tilt_x: 0.0,
            tilt_y: 0.0,
            timestamp_ms: stamp_slice[i] as u64,
        })
        .collect();
    ffi::drn_add_points(
        handle as *mut c_void,
        points.as_ptr(),
        points.len() as u32,
    )
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeEndStroke(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    ffi::drn_end_stroke(handle as *mut c_void)
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeSetViewport(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    ox: jfloat,
    oy: jfloat,
    zoom: jfloat,
) -> jint {
    ffi::drn_set_viewport(handle as *mut c_void, ox, oy, zoom)
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeRender(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    ffi::drn_render(handle as *mut c_void)
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeResize(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    w: jint,
    h: jint,
    scale: jfloat,
) -> jint {
    ffi::drn_resize(handle as *mut c_void, w as u32, h as u32, scale)
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeAddImage(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    x: jfloat,
    y: jfloat,
    w: jfloat,
    h: jfloat,
    format: jint,
    bytes: jbyteArray,
) -> jint {
    if bytes.is_null() {
        return ffi::DRN_ERR_HANDLE;
    }
    let array = unsafe { JByteArray::from_raw(bytes) };
    let elements = match unsafe { env.get_array_elements(&array, ReleaseMode::NoCopyBack) } {
        Ok(v) => v,
        Err(_) => return ffi::DRN_ERR_HANDLE,
    };
    let data: &[u8] = unsafe { std::slice::from_raw_parts(elements.as_ptr() as *const u8, elements.len()) };
    ffi::drn_add_image(
        handle as *mut c_void,
        x,
        y,
        w,
        h,
        format as u8,
        data.as_ptr(),
        data.len() as u32,
    )
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeAddFrame(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    x: jfloat,
    y: jfloat,
    w: jfloat,
    h: jfloat,
    title: jstring,
) -> jint {
    if title.is_null() {
        return ffi::DRN_ERR_HANDLE;
    }
    let title = match env.get_string(unsafe { &JString::from_raw(title) }) {
        Ok(s) => s.to_string_lossy().to_string(),
        Err(_) => return ffi::DRN_ERR_HANDLE,
    };
    let title = match std::ffi::CString::new(title) {
        Ok(s) => s,
        Err(_) => return ffi::DRN_ERR_HANDLE,
    };
    ffi::drn_add_frame(handle as *mut c_void, x, y, w, h, title.as_ptr())
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeFrameAt(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    x: jfloat,
    y: jfloat,
) -> jlong {
    ffi::drn_frame_at(handle as *mut c_void, x, y) as jlong
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeFocusFrame(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    id: jlong,
    viewport_w: jfloat,
    viewport_h: jfloat,
) -> jint {
    ffi::drn_focus_frame(handle as *mut c_void, id as u64, viewport_w, viewport_h)
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeExitFocus(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jint {
    ffi::drn_exit_focus(handle as *mut c_void)
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeAddText(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    x: jfloat,
    y: jfloat,
    size: jfloat,
    color: jint,
    bold: jint,
    text: jstring,
) -> jint {
    if text.is_null() {
        return ffi::DRN_ERR_HANDLE;
    }
    let content = match env.get_string(unsafe { &JString::from_raw(text) }) {
        Ok(s) => s.to_string_lossy().to_string(),
        Err(_) => return ffi::DRN_ERR_HANDLE,
    };
    let c = match std::ffi::CString::new(content) {
        Ok(c) => c,
        Err(_) => return ffi::DRN_ERR_HANDLE,
    };
    ffi::drn_add_text(handle as *mut c_void, x, y, size, color as u32, bold as u8, c.as_ptr())
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeNew(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    ffi::drn_new(handle as *mut c_void)
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeSave(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    path: jstring,
) -> jint {
    if path.is_null() {
        return ffi::DRN_ERR_HANDLE;
    }
    let path = match env.get_string(unsafe { &JString::from_raw(path) }) {
        Ok(s) => s.to_string_lossy().to_string(),
        Err(_) => return ffi::DRN_ERR_HANDLE,
    };
    let c = match std::ffi::CString::new(path) {
        Ok(c) => c,
        Err(_) => return ffi::DRN_ERR_HANDLE,
    };
    ffi::drn_save(handle as *mut c_void, c.as_ptr())
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeLoad(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    path: jstring,
) -> jint {
    if path.is_null() {
        return ffi::DRN_ERR_HANDLE;
    }
    let path = match env.get_string(unsafe { &JString::from_raw(path) }) {
        Ok(s) => s.to_string_lossy().to_string(),
        Err(_) => return ffi::DRN_ERR_HANDLE,
    };
    let c = match std::ffi::CString::new(path) {
        Ok(c) => c,
        Err(_) => return ffi::DRN_ERR_HANDLE,
    };
    ffi::drn_load(handle as *mut c_void, c.as_ptr())
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeUndo(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    ffi::drn_undo(handle as *mut c_void)
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeRedo(_env: JNIEnv, _class: JClass, handle: jlong) -> jint {
    ffi::drn_redo(handle as *mut c_void)
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeToggleFrameCollapse(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    id: jlong,
) -> jint {
    ffi::drn_toggle_frame_collapse(handle as *mut c_void, id as u64)
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeAddBookmark(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    title: jstring,
    x: jfloat,
    y: jfloat,
) -> jint {
    if title.is_null() {
        return ffi::DRN_ERR_HANDLE;
    }
    let content = match env.get_string(unsafe { &JString::from_raw(title) }) {
        Ok(s) => s.to_string_lossy().to_string(),
        Err(_) => return ffi::DRN_ERR_HANDLE,
    };
    let c = match std::ffi::CString::new(content) {
        Ok(c) => c,
        Err(_) => return ffi::DRN_ERR_HANDLE,
    };
    ffi::drn_add_bookmark(handle as *mut c_void, c.as_ptr(), x, y)
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeRemoveBookmark(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    index: jint,
) -> jint {
    ffi::drn_remove_bookmark(handle as *mut c_void, index as u32)
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeGotoBookmark(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    index: jint,
    viewport_w: jfloat,
    viewport_h: jfloat,
) -> jint {
    ffi::drn_goto_bookmark(handle as *mut c_void, index as u32, viewport_w, viewport_h)
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeMinimapJson(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let ptr = ffi::drn_minimap_json(handle as *mut c_void);
    if ptr.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: 指针来自 CString::into_raw，转成 JString 后立即释放原字符串。
    let text = unsafe { std::ffi::CStr::from_ptr(ptr) }
        .to_string_lossy()
        .to_string();
    ffi::drn_free_string(ptr);
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_drn_notes_DrnNative_nativeBookmarksJson(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let ptr = ffi::drn_bookmarks_json(handle as *mut c_void);
    if ptr.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: 指针来自 CString::into_raw，转成 JString 后立即释放原字符串。
    let text = unsafe { std::ffi::CStr::from_ptr(ptr) }
        .to_string_lossy()
        .to_string();
    ffi::drn_free_string(ptr);
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}
