package com.drn.notes

object DrnNative {
    init {
        System.loadLibrary("drn_core")
    }

    @JvmStatic external fun nativeCreate(): Long
    @JvmStatic external fun nativeDestroy(handle: Long)
    @JvmStatic external fun nativeInitSurface(handle: Long, surface: Any?): Int
    @JvmStatic external fun nativeDestroySurface(handle: Long): Int
    @JvmStatic external fun nativeBeginStroke(handle: Long, color: Int, width: Float): Int
    @JvmStatic external fun nativeAddPoints(handle: Long, coords: FloatArray, timestamps: LongArray): Int
    @JvmStatic external fun nativeEndStroke(handle: Long): Int
    @JvmStatic external fun nativeSetViewport(handle: Long, ox: Float, oy: Float, zoom: Float): Int
    @JvmStatic external fun nativeRender(handle: Long): Int
    @JvmStatic external fun nativeResize(handle: Long, w: Int, h: Int, scale: Float): Int
    @JvmStatic external fun nativeAddText(handle: Long, x: Float, y: Float, size: Float, color: Int, bold: Int, text: String): Int
    @JvmStatic external fun nativeAddImage(handle: Long, x: Float, y: Float, w: Float, h: Float, format: Int, bytes: ByteArray): Int
    @JvmStatic external fun nativeAddFrame(handle: Long, x: Float, y: Float, w: Float, h: Float, title: String): Int
    @JvmStatic external fun nativeFrameAt(handle: Long, x: Float, y: Float): Long
    @JvmStatic external fun nativeFocusFrame(handle: Long, id: Long, viewportW: Float, viewportH: Float): Int
    @JvmStatic external fun nativeExitFocus(handle: Long): Int
    @JvmStatic external fun nativeNew(handle: Long): Int
    @JvmStatic external fun nativeSave(handle: Long, path: String): Int
    @JvmStatic external fun nativeLoad(handle: Long, path: String): Int
    @JvmStatic external fun nativeUndo(handle: Long): Int
    @JvmStatic external fun nativeRedo(handle: Long): Int
    @JvmStatic external fun nativeToggleFrameCollapse(handle: Long, id: Long): Int
    @JvmStatic external fun nativeAddBookmark(handle: Long, title: String, x: Float, y: Float): Int
    @JvmStatic external fun nativeRemoveBookmark(handle: Long, index: Int): Int
    @JvmStatic external fun nativeGotoBookmark(handle: Long, index: Int, viewportW: Float, viewportH: Float): Int
    @JvmStatic external fun nativeBookmarksJson(handle: Long): String?
    @JvmStatic external fun nativeMinimapJson(handle: Long): String?

    /** 与 §7.4 错误码一一对应。 */
    fun describe(code: Int): String = when (code) {
        0 -> "OK"
        1 -> "空指针 / 无效句柄"
        2 -> "无效 .drn"
        3 -> "IO 失败"
        4 -> "GPU / Surface 失败"
        5 -> "未知元素类型"
        6 -> "内存 / panic"
        else -> "未知错误 $code"
    }
}
