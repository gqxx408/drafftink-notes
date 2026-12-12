package com.drn.notes

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.RectF
import android.util.AttributeSet
import android.view.MotionEvent
import android.view.View
import org.json.JSONObject
import kotlin.math.ln
import kotlin.math.max
import kotlin.math.min

/**
 * Android 小地图：笔迹热力 + Frame/图片轮廓 + 书签锚点 + 当前视口框。
 * 点击或拖动即把主画布视口跳到对应世界坐标，避免无限画布里迷路。
 */
class DrnMinimapView @JvmOverloads constructor(
    context: Context,
    attrs: AttributeSet? = null
) : View(context, attrs) {

    var onJump: ((Float, Float) -> Unit)? = null

    private data class Block(val kind: String, val x: Float, val y: Float, val w: Float, val h: Float)
    private data class Mark(val title: String, val x: Float, val y: Float)
    private data class Snapshot(
        val minX: Float, val minY: Float, val maxX: Float, val maxY: Float,
        val viewX: Float, val viewY: Float, val viewW: Float, val viewH: Float,
        val gridW: Int, val gridH: Int, val grid: IntArray,
        val blocks: List<Block>, val bookmarks: List<Mark>
    )

    private data class Transform(
        val minX: Float, val minY: Float, val scale: Float, val offX: Float, val offY: Float
    )

    private var snapshot: Snapshot? = null
    private var dragging = false

    private val bgPaint = Paint().apply { color = Color.parseColor("#F2121318"); style = Paint.Style.FILL }
    private val borderPaint = Paint().apply {
        color = Color.parseColor("#66FFFFFF"); style = Paint.Style.STROKE; strokeWidth = 1f; isAntiAlias = true
    }
    private val heatPaint = Paint().apply { style = Paint.Style.FILL }
    private val blockPaint = Paint().apply {
        color = Color.parseColor("#D97AA2F7"); style = Paint.Style.STROKE; strokeWidth = 1f; isAntiAlias = true
    }
    private val foldedPaint = Paint().apply {
        color = Color.parseColor("#EFF9A825"); style = Paint.Style.STROKE; strokeWidth = 1f; isAntiAlias = true
    }
    private val bookmarkPaint = Paint().apply { color = Color.parseColor("#EFF9A825"); style = Paint.Style.FILL; isAntiAlias = true }
    private val viewportPaint = Paint().apply {
        color = Color.WHITE; style = Paint.Style.STROKE; strokeWidth = 1.4f; isAntiAlias = true
    }
    private val contentPaint = Paint().apply {
        color = Color.parseColor("#55FFFFFF"); style = Paint.Style.STROKE; strokeWidth = 1f; isAntiAlias = true
    }

    init {
        setWillNotDraw(false)
    }

    fun setJson(json: String?) {
        if (json.isNullOrEmpty()) {
            snapshot = null
            invalidate()
            return
        }
        snapshot = try {
            val o = JSONObject(json)
            val gridArray = o.getJSONArray("grid")
            val grid = IntArray(gridArray.length()) { gridArray.getInt(it) }
            val blocksArray = o.getJSONArray("blocks")
            val blocks = (0 until blocksArray.length()).map { i ->
                val b = blocksArray.getJSONObject(i)
                Block(
                    b.getString("kind"),
                    b.getDouble("x").toFloat(), b.getDouble("y").toFloat(),
                    b.getDouble("w").toFloat(), b.getDouble("h").toFloat()
                )
            }
            val marksArray = o.getJSONArray("bookmarks")
            val marks = (0 until marksArray.length()).map { i ->
                val m = marksArray.getJSONObject(i)
                Mark(m.getString("title"), m.getDouble("x").toFloat(), m.getDouble("y").toFloat())
            }
            Snapshot(
                o.getDouble("min_x").toFloat(), o.getDouble("min_y").toFloat(),
                o.getDouble("max_x").toFloat(), o.getDouble("max_y").toFloat(),
                o.getDouble("view_x").toFloat(), o.getDouble("view_y").toFloat(),
                o.getDouble("view_w").toFloat(), o.getDouble("view_h").toFloat(),
                o.getInt("grid_w"), o.getInt("grid_h"), grid, blocks, marks
            )
        } catch (_: Exception) {
            null
        }
        invalidate()
    }

    private fun transform(): Transform? {
        val s = snapshot ?: return null
        val pad = 10f
        val minX = min(s.minX, s.viewX)
        val minY = min(s.minY, s.viewY)
        val maxX = max(s.maxX, s.viewX + s.viewW)
        val maxY = max(s.maxY, s.viewY + s.viewH)
        val spanX = max(maxX - minX, 1f)
        val spanY = max(maxY - minY, 1f)
        val scale = min((width - pad * 2) / spanX, (height - pad * 2) / spanY)
        if (!scale.isFinite() || scale <= 0f) return null
        return Transform(minX, minY, scale, (width - spanX * scale) / 2f, (height - spanY * scale) / 2f)
    }

    private fun toMap(t: Transform, wx: Float, wy: Float): Pair<Float, Float> =
        Pair(t.offX + (wx - t.minX) * t.scale, t.offY + (wy - t.minY) * t.scale)

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        val s = snapshot ?: return
        val t = transform() ?: return
        canvas.drawRect(0f, 0f, width.toFloat(), height.toFloat(), bgPaint)
        canvas.drawRect(0.5f, 0.5f, width - 0.5f, height - 0.5f, borderPaint)

        // 笔迹热力：格子按世界包围盒归一化，与轮廓共用同一变换。
        val worldW = max(s.maxX - s.minX, 1f)
        val worldH = max(s.maxY - s.minY, 1f)
        val cw = (worldW / s.gridW) * t.scale
        val ch = (worldH / s.gridH) * t.scale
        val (ox, oy) = toMap(t, s.minX, s.minY)
        var peak = 1
        for (v in s.grid) peak = max(peak, v)
        for (gy in 0 until s.gridH) {
            for (gx in 0 until s.gridW) {
                val v = s.grid[gy * s.gridW + gx]
                if (v == 0) continue
                val a = min(0.85f, 0.18f + 0.67f * (ln(1f + v.toFloat()) / ln(1f + peak.toFloat())))
                heatPaint.color = Color.argb((a * 255).toInt(), 122, 162, 247)
                canvas.drawRect(ox + gx * cw, oy + gy * ch, ox + (gx + 1) * cw + 0.6f, oy + (gy + 1) * ch + 0.6f, heatPaint)
            }
        }

        for (b in s.blocks) {
            val (x, y) = toMap(t, b.x, b.y)
            val w = max(b.w * t.scale, 2f)
            val h = max(b.h * t.scale, 2f)
            canvas.drawRect(RectF(x, y, x + w, y + h), if (b.kind == "folded") foldedPaint else blockPaint)
        }
        for (m in s.bookmarks) {
            val (x, y) = toMap(t, m.x, m.y)
            canvas.drawCircle(x, y, 3f, bookmarkPaint)
        }

        val (vx, vy) = toMap(t, s.viewX, s.viewY)
        canvas.drawRect(RectF(vx, vy, vx + max(s.viewW * t.scale, 4f), vy + max(s.viewH * t.scale, 4f)), viewportPaint)
        val (cx, cy) = toMap(t, s.minX, s.minY)
        canvas.drawRect(RectF(cx, cy, cx + worldW * t.scale, cy + worldH * t.scale), contentPaint)
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
        val t = transform() ?: return false
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> dragging = true
            MotionEvent.ACTION_MOVE -> if (!dragging) dragging = true
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> dragging = false
            else -> return false
        }
        val wx = t.minX + (event.x - t.offX) / t.scale
        val wy = t.minY + (event.y - t.offY) / t.scale
        onJump?.invoke(wx, wy)
        return true
    }
}
