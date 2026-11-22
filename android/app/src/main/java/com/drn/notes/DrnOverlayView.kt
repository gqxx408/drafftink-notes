package com.drn.notes

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.RectF
import android.util.AttributeSet
import android.view.View

/** 拖拽建 Frame 时的虚线预览；正式边框由 wgpu 绘制。 */
class DrnOverlayView @JvmOverloads constructor(
    context: Context,
    attrs: AttributeSet? = null
) : View(context, attrs) {

    private var draft: RectF? = null
    private val paint = Paint().apply {
        color = Color.parseColor("#7AA2F7")
        style = Paint.Style.STROKE
        strokeWidth = 2f
        isAntiAlias = true
    }

    fun setDraft(x: Float, y: Float, w: Float, h: Float) {
        draft = if (w > 0f && h > 0f) RectF(x, y, x + w, y + h) else null
        invalidate()
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        draft?.let { canvas.drawRect(it, paint) }
    }
}
