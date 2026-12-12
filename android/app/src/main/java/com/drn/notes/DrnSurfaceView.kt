package com.drn.notes

import android.content.Context
import android.graphics.PixelFormat
import android.graphics.PointF
import android.util.AttributeSet
import android.view.GestureDetector
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView

/**
 * Android 原生画布：MotionEvent 原始压感 → C ABI；双指平移/捏合；
 * 工具行为与桌面壳对齐（笔 / 字 / 图 / 组）。
 */
class DrnSurfaceView @JvmOverloads constructor(
    context: Context,
    attrs: AttributeSet? = null
) : SurfaceView(context, attrs), SurfaceHolder.Callback {

    companion object {
        const val TOOL_PEN = "pen"
        const val TOOL_TEXT = "text"
        const val TOOL_IMAGE = "image"
        const val TOOL_FRAME = "frame"
    }

    var engine: Long = 0L
        private set
    var tool: String = TOOL_PEN
    var penColor: Int = 0xFF3366FF.toInt()
    var penWidth: Float = 10f
    var textFontSize: Float = 20f
    var textBold: Boolean = false
    var onStatus: ((String) -> Unit)? = null
    var onFrameDraft: ((Float, Float, Float, Float) -> Unit)? = null
    var onFrameRequest: ((Float, Float, Float, Float) -> Unit)? = null
    var onTextRequest: ((Float, Float) -> Unit)? = null
    var onImageRequest: ((Float, Float) -> Unit)? = null
    /** 每次核心渲染完成后回调，供小地图刷新。 */
    var onRendered: (() -> Unit)? = null

    private var viewOx = 0f
    private var viewOy = 0f
    private var viewZoom = 1f
    private var panning = false
    private var lastMid = PointF()
    private var lastDistance = 0f
    private var drawing = false
    private var framing = false
    private var frameStart = PointF()
    private val lastTap = PointF()

    private val detector = GestureDetector(context, object : GestureDetector.SimpleOnGestureListener() {
        override fun onDown(e: MotionEvent): Boolean = true
        override fun onDoubleTap(e: MotionEvent): Boolean {
            val id = DrnNative.nativeFrameAt(engine, e.x, e.y)
            val code = if (id != 0L) {
                DrnNative.nativeFocusFrame(engine, id, width.toFloat(), height.toFloat())
            } else {
                DrnNative.nativeExitFocus(engine)
            }
            if (code != 0) onStatus?.invoke(DrnNative.describe(code))
            render()
            return true
        }

        /** 长按 Frame = 折叠/展开该区域（无限画布的「收起不相关分支」）。 */
        override fun onLongPress(e: MotionEvent) {
            val id = DrnNative.nativeFrameAt(engine, e.x, e.y)
            if (id == 0L) return
            val code = DrnNative.nativeToggleFrameCollapse(engine, id)
            if (code != 0) onStatus?.invoke(DrnNative.describe(code))
            render()
        }
    })

    init {
        holder.addCallback(this)
        holder.setFormat(PixelFormat.TRANSLUCENT)
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        if (engine == 0L) engine = DrnNative.nativeCreate()
        val code = DrnNative.nativeInitSurface(engine, holder.surface)
        if (code != 0) {
            // 不要在 Surface 回调里抛异常：GPU 不可用时至少保留 UI，便于看状态与抓日志。
            onStatus?.invoke("Surface 初始化失败：${DrnNative.describe(code)}（$code）")
            return
        }
        resetViewport()
        onStatus?.invoke("画布就绪 · 双指平移 / 捏合 · 双击 Frame 聚焦")
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        DrnNative.nativeResize(engine, width, height, resources.displayMetrics.density)
        render()
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        if (engine != 0L) DrnNative.nativeDestroySurface(engine)
    }

    /** 供 MainActivity 在文件操作后主动重绘并刷新小地图。 */
    fun renderNow() {
        if (engine != 0L) render()
    }

    private fun render() {
        DrnNative.nativeRender(engine)
        onRendered?.invoke()
    }

    private fun resetViewport() {
        viewOx = 0f
        viewOy = 0f
        viewZoom = 1f
        panning = false
        drawing = false
        DrnNative.nativeSetViewport(engine, viewOx, viewOy, viewZoom)
    }

    fun destroy() {
        if (engine != 0L) {
            DrnNative.nativeDestroy(engine)
            engine = 0L
        }
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (engine == 0L) return false
        detector.onTouchEvent(event)
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                lastTap.set(event.x, event.y)
                panning = false
                when (tool) {
                    TOOL_FRAME -> {
                        framing = true
                        frameStart.set(event.x, event.y)
                        onFrameDraft?.invoke(frameStart.x, frameStart.y, 0f, 0f)
                    }
                    TOOL_PEN -> {
                        drawing = true
                        DrnNative.nativeBeginStroke(engine, penColor, penWidth)
                        sendBatch(event)
                    }
                    else -> Unit
                }
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                if (event.pointerCount >= 2) {
                    if (drawing) {
                        DrnNative.nativeEndStroke(engine)
                        drawing = false
                    }
                    panning = true
                    lastMid = midpoint(event)
                    lastDistance = distance(event)
                }
            }
            MotionEvent.ACTION_MOVE -> when {
                panning && event.pointerCount >= 2 -> panOrZoom(event)
                framing -> onFrameDraft?.invoke(
                    Math.min(frameStart.x, event.x),
                    Math.min(frameStart.y, event.y),
                    Math.abs(event.x - frameStart.x),
                    Math.abs(event.y - frameStart.y)
                )
                drawing -> sendBatch(event)
            }
            MotionEvent.ACTION_POINTER_UP -> {
                if (event.pointerCount <= 2) {
                    panning = false
                    lastDistance = 0f
                }
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                if (framing) {
                    framing = false
                    onFrameDraft?.invoke(0f, 0f, 0f, 0f)
                    val w = Math.abs(event.x - frameStart.x)
                    val h = Math.abs(event.y - frameStart.y)
                    if (w > 8f && h > 8f) {
                        onFrameRequest?.invoke(
                            Math.min(frameStart.x, event.x),
                            Math.min(frameStart.y, event.y), w, h
                        )
                    }
                } else if (drawing) {
                    DrnNative.nativeEndStroke(engine)
                }
                when (tool) {
                    TOOL_TEXT -> onTextRequest?.invoke(lastTap.x, lastTap.y)
                    TOOL_IMAGE -> onImageRequest?.invoke(lastTap.x, lastTap.y)
                    else -> Unit
                }
                drawing = false
                panning = false
                lastDistance = 0f
                render()
            }
            else -> return false
        }
        return true
    }

    private fun midpoint(e: MotionEvent): PointF =
        PointF((e.getX(0) + e.getX(1)) / 2f, (e.getY(0) + e.getY(1)) / 2f)

    private fun distance(e: MotionEvent): Float {
        val dx = e.getX(0) - e.getX(1)
        val dy = e.getY(0) - e.getY(1)
        return kotlin.math.sqrt(dx * dx + dy * dy)
    }

    private fun panOrZoom(e: MotionEvent) {
        val mid = midpoint(e)
        val dist = distance(e)
        val worldX = (lastMid.x - viewOx) / viewZoom
        val worldY = (lastMid.y - viewOy) / viewZoom
        viewZoom = if (lastDistance > 0f) {
            (viewZoom * (dist / lastDistance)).coerceIn(0.1f, 8f)
        } else viewZoom
        viewOx = worldX - mid.x / viewZoom
        viewOy = worldY - mid.y / viewZoom
        lastMid = mid
        lastDistance = dist
        DrnNative.nativeSetViewport(engine, viewOx, viewOy, viewZoom)
        render()
    }

    private fun sendBatch(event: MotionEvent) {
        val coords = ArrayList<Float>()
        val stamps = ArrayList<Long>()
        val history = event.historySize
        for (i in 0..history) {
            val x = if (i < history) event.getHistoricalX(i) else event.x
            val y = if (i < history) event.getHistoricalY(i) else event.y
            val pressure = if (i < history) event.getHistoricalPressure(i) else event.pressure
            val time = if (i < history) event.getHistoricalEventTime(i) else event.eventTime
            coords.add(x)
            coords.add(y)
            coords.add(if (pressure > 0f) pressure else 0.5f)
            stamps.add(time)
        }
        val code = DrnNative.nativeAddPoints(engine, coords.toFloatArray(), stamps.toLongArray())
        if (code != 0) onStatus?.invoke(DrnNative.describe(code))
        render()
    }

    fun insertText(x: Float, y: Float, text: String) {
        check(DrnNative.nativeAddText(engine, x, y, textFontSize, penColor, if (textBold) 1 else 0, text) == 0)
        render()
    }

    fun insertImage(x: Float, y: Float, w: Float, h: Float, format: Int, bytes: ByteArray) {
        val code = DrnNative.nativeAddImage(engine, x, y, w, h, format, bytes)
        if (code != 0) onStatus?.invoke(DrnNative.describe(code))
        render()
    }

    fun insertFrame(x: Float, y: Float, w: Float, h: Float, title: String) {
        val code = DrnNative.nativeAddFrame(engine, x, y, w, h, title)
        if (code != 0) onStatus?.invoke(DrnNative.describe(code))
        render()
    }

    /** 当前视口中心的世界坐标，用作书签锚点。 */
    fun viewportCenterWorld(): Pair<Float, Float> {
        val cx = viewOx + width / (2f * viewZoom)
        val cy = viewOy + height / (2f * viewZoom)
        return Pair(cx, cy)
    }

    /** 跳转到书签并重绘。 */
    fun gotoBookmark(index: Int) {
        val code = DrnNative.nativeGotoBookmark(
            engine, index, width.toFloat(), height.toFloat()
        )
        if (code != 0) onStatus?.invoke(DrnNative.describe(code))
        render()
    }

    /** 小地图点击跳转：把视口中心对准世界坐标。 */
    fun jumpToWorld(wx: Float, wy: Float) {
        viewOx = wx - width / (2f * viewZoom)
        viewOy = wy - height / (2f * viewZoom)
        DrnNative.nativeSetViewport(engine, viewOx, viewOy, viewZoom)
        render()
    }
}
