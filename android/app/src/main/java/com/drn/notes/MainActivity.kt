package com.drn.notes

import android.app.Activity
import android.app.AlertDialog
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.res.ColorStateList
import android.graphics.BitmapFactory
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.net.Uri
import android.os.Bundle
import android.view.Gravity
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.AdapterView
import android.widget.ArrayAdapter
import android.widget.Button
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.ListView
import android.widget.SeekBar
import android.widget.TextView
import android.widget.Toast
import java.io.File

/** 与桌面壳同款：左侧库栏 + 中间画布 + 顶部悬浮工具栏 + 底部状态栏。 */
class MainActivity : Activity() {
    companion object {
        private const val BG = 0xff17181c.toInt()
        private const val PANEL_BG = 0xff1e1e22.toInt()
        private const val PANEL_SOFT = 0xff26262b.toInt()
        private const val LINE = 0x33ffffff.toInt()
        private const val TEXT = 0xffe9e9ed.toInt()
        private const val MUTED = 0xffa9a9b2.toInt()
        private const val ACCENT = 0xff7aa2f7.toInt()
    }

    private lateinit var canvas: DrnSurfaceView
    private lateinit var overlay: DrnOverlayView
    private lateinit var minimap: DrnMinimapView
    private lateinit var sidebar: LinearLayout
    private lateinit var stage: FrameLayout
    private lateinit var toolsBar: LinearLayout
    private lateinit var toolsScroll: HorizontalScrollView
    private lateinit var status: TextView
    private lateinit var immersionHint: TextView
    private lateinit var fileList: ListView
    private lateinit var searchBox: EditText
    private lateinit var adapter: ArrayAdapter<String>
    private val toolButtons = HashMap<String, Button>()
    private val swatchButtons = ArrayList<Button>()
    private lateinit var boldButton: Button
    private var currentFile: File? = null
    private var immersive = false
    private var pendingImagePoint = Pair(0f, 0f)
    private var lastMinimapRefresh = 0L
    /** 节流后的兜底刷新：确保最后一笔也能落进小地图。 */
    private val minimapRefreshRunnable = Runnable { refreshMinimap() }
    private val colors = intArrayOf(
        0xff3366ff.toInt(), 0x202020ff.toInt(), 0x2e7d32ff.toInt(),
        0x1565c0ff.toInt(), 0xf9a825ff.toInt(), 0xc62828ff.toInt()
    )

    private fun dp(v: Int): Int = (v * resources.displayMetrics.density).toInt()

    private fun rounded(bg: Int, stroke: Int = LINE, radius: Int = 10): GradientDrawable =
        GradientDrawable().apply {
            setColor(bg)
            cornerRadius = dp(radius).toFloat()
            setStroke(1, stroke)
        }

    private fun label(text: String, size: Float = 12f, color: Int = MUTED): TextView =
        TextView(this).apply {
            this.text = text
            textSize = size
            setTextColor(color)
        }

    private fun pcButton(text: String, action: () -> Unit): Button =
        Button(this).apply {
            this.text = text
            textSize = 11f
            setTextColor(TEXT)
            minHeight = 0
            minimumWidth = 0
            layoutParams = LinearLayout.LayoutParams(WRAP_CONTENT, dp(30))
            setPadding(dp(4), dp(2), dp(4), dp(2))
            background = rounded(PANEL_SOFT, LINE, 7)
            setOnClickListener { action() }
        }

    private fun iconButton(text: String, width: Int = 32, action: () -> Unit): Button =
        pcButton(text, action).apply {
            layoutParams = LinearLayout.LayoutParams(dp(width), dp(30))
        }

    private fun divider(): View = View(this).apply {
        layoutParams = LinearLayout.LayoutParams(1, dp(20)).apply { setMargins(dp(2), 0, dp(2), 0) }
        setBackgroundColor(LINE)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // 平板绘图场景固定横屏：与 PC 的左栏 + 画布布局一致，避免竖屏挤爆工具栏。
        requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_LANDSCAPE

        canvas = DrnSurfaceView(this)
        overlay = DrnOverlayView(this)
        minimap = DrnMinimapView(this)
        adapter = ArrayAdapter<String>(this, android.R.layout.simple_list_item_1)

        fileList = ListView(this).apply {
            this.adapter = this@MainActivity.adapter
            dividerHeight = 1
            divider = GradientDrawable().apply { setColor(LINE) }
            onItemClickListener = AdapterView.OnItemClickListener { _, _, pos, _ ->
                val files = drnFiles()
                if (pos < files.size) openFile(files[pos])
            }
        }
        searchBox = EditText(this).apply {
            hint = "搜索画布文件"
            setTextColor(TEXT)
            setHintTextColor(MUTED)
            background = rounded(0xff141417.toInt(), LINE, 8)
            setPadding(dp(10), dp(7), dp(10), dp(7))
            textSize = 13f
            addTextChangedListener(object : android.text.TextWatcher {
                override fun beforeTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) = Unit
                override fun onTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) = Unit
                override fun afterTextChanged(s: android.text.Editable?) = refreshFiles()
            })
        }

        sidebar = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = LinearLayout.LayoutParams(dp(200), MATCH_PARENT)
            setBackgroundColor(PANEL_BG)
            setPadding(dp(12), dp(12), dp(12), dp(12))
            addView(label("库", 16f, TEXT).apply { setPadding(0, 0, 0, dp(8)) })
            addView(LinearLayout(this@MainActivity).apply {
                orientation = LinearLayout.HORIZONTAL
                addView(pcButton("新建") { newFile() })
                addView(pcButton("保存") { saveFile() })
                addView(pcButton("刷新") { refreshFiles() })
            })
            addView(searchBox.apply { layoutParams = LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply { topMargin = dp(8) } })
            addView(label("最近使用").apply { setPadding(0, dp(12), 0, dp(4)) })
            addView(fileList, LinearLayout.LayoutParams(MATCH_PARENT, 0, 1f))
            addView(label("库 = 应用文件目录；一个 .drn = 一块无限画布", 11f, MUTED).apply { setPadding(0, dp(6), 0, 0) })
        }

        toolsBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            background = rounded(0xee1e1e22.toInt(), LINE, 12)
            setPadding(dp(5), dp(3), dp(5), dp(3))
        }
        buildToolbar()

        status = TextView(this).apply {
            text = "DRN Board"
            textSize = 11f
            setTextColor(MUTED)
            setPadding(dp(12), dp(4), dp(12), dp(4))
            background = rounded(0xcc1e1e22.toInt(), LINE, 8)
        }
        immersionHint = TextView(this).apply {
            text = "沉浸模式 · 点击退出"
            textSize = 12f
            setTextColor(MUTED)
            background = rounded(0xcc1e1e22.toInt(), LINE, 999)
            setPadding(dp(12), dp(5), dp(12), dp(5))
            visibility = View.GONE
            setOnClickListener { toggleImmersion() }
        }

        toolsScroll = HorizontalScrollView(this).apply {
            isHorizontalScrollBarEnabled = false
            addView(toolsBar, FrameLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT))
        }
        stage = FrameLayout(this).apply {
            setBackgroundColor(0xff1c1d22.toInt())
            addView(canvas, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
            addView(this@MainActivity.overlay, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
            addView(toolsScroll, FrameLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT, Gravity.TOP).apply { topMargin = dp(4) })
            addView(status, FrameLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT, Gravity.BOTTOM or Gravity.START).apply {
                bottomMargin = dp(8); leftMargin = dp(8)
            })
            addView(immersionHint, FrameLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT, Gravity.TOP or Gravity.CENTER_HORIZONTAL).apply { topMargin = dp(8) })
            addView(minimap, FrameLayout.LayoutParams(dp(196), dp(132), Gravity.BOTTOM or Gravity.END).apply {
                bottomMargin = dp(8); rightMargin = dp(8)
            })
        }

        setContentView(LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            setBackgroundColor(BG)
            addView(sidebar)
            addView(stage, LinearLayout.LayoutParams(0, MATCH_PARENT, 1f))
        })

        canvas.onStatus = { msg -> runOnUiThread { status.text = msg } }
        // 小地图点击/拖动 → 主画布跳转；渲染后节流刷新。
        minimap.onJump = { wx, wy ->
            canvas.jumpToWorld(wx, wy)
            refreshMinimap()
        }
        canvas.onRendered = {
            refreshMinimap(throttled = true)
            minimap.removeCallbacks(minimapRefreshRunnable)
            minimap.postDelayed(minimapRefreshRunnable, 200)
        }
        canvas.onFrameDraft = { x, y, w, h -> overlay.setDraft(x, y, w, h) }
        canvas.onFrameRequest = { x, y, w, h ->
            prompt("分组标题", "新分组") { title -> canvas.insertFrame(x, y, w, h, title) }
        }
        canvas.onTextRequest = { x, y -> prompt("插入文字", "") { text -> canvas.insertText(x, y, text) } }
        canvas.onImageRequest = { x, y -> pickImage(x, y) }

        selectTool(DrnSurfaceView.TOOL_PEN)
        refreshFiles()
    }

    private fun buildToolbar() {
        fun tool(label: String, id: String) {
            val btn = iconButton(label, 30) { selectTool(id) }
            toolButtons[id] = btn
            toolsBar.addView(btn)
        }
        tool("✎", DrnSurfaceView.TOOL_PEN)
        tool("T", DrnSurfaceView.TOOL_TEXT)

        val fontSize = EditText(this).apply {
            setText("20")
            inputType = android.text.InputType.TYPE_CLASS_NUMBER
            setTextColor(TEXT)
            background = rounded(0xff141417.toInt(), LINE, 8)
            setPadding(dp(2), dp(2), dp(2), dp(2))
            layoutParams = LinearLayout.LayoutParams(dp(36), dp(30))
            addTextChangedListener(object : android.text.TextWatcher {
                override fun beforeTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) = Unit
                override fun onTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) = Unit
                override fun afterTextChanged(s: android.text.Editable?) {
                    canvas.textFontSize = (s?.toString()?.toFloatOrNull() ?: 20f).coerceIn(8f, 120f)
                }
            })
        }
        toolsBar.addView(fontSize)
        boldButton = iconButton("B", 30) {
            canvas.textBold = !canvas.textBold
            boldButton.background = rounded(if (canvas.textBold) 0x447aa2f7.toInt() else PANEL_SOFT, LINE, 7)
        }
        toolsBar.addView(boldButton)

        tool("▧", DrnSurfaceView.TOOL_IMAGE)
        tool("▣", DrnSurfaceView.TOOL_FRAME)
        toolsBar.addView(divider())

        colors.forEachIndexed { index, color ->
            val sw = Button(this).apply {
                text = ""
                minimumWidth = 0
                minHeight = 0
                layoutParams = LinearLayout.LayoutParams(dp(16), dp(16)).apply { setMargins(dp(1), 0, dp(1), 0) }
                background = GradientDrawable().apply {
                    shape = GradientDrawable.OVAL
                    setColor(color)
                    setStroke(if (index == 0) 2 else 1, if (index == 0) ACCENT else LINE)
                }
                setOnClickListener {
                    canvas.penColor = color
                    swatchButtons.forEachIndexed { i, b ->
                        b.background = GradientDrawable().apply {
                            shape = GradientDrawable.OVAL
                            setColor(this@MainActivity.colors[i])
                            setStroke(
                                if (this@MainActivity.colors[i] == canvas.penColor) 2 else 1,
                                if (this@MainActivity.colors[i] == canvas.penColor) ACCENT else LINE
                            )
                        }
                    }
                }
            }
            swatchButtons.add(sw)
            toolsBar.addView(sw)
        }
        if (colors.isNotEmpty()) canvas.penColor = colors[0]

        val widthBar = SeekBar(this).apply {
            max = 30
            progress = 8
            layoutParams = LinearLayout.LayoutParams(dp(48), dp(30))
            progressTintList = ColorStateList.valueOf(ACCENT)
            thumbTintList = ColorStateList.valueOf(ACCENT)
            setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
                override fun onProgressChanged(s: SeekBar?, p: Int, fromUser: Boolean) {
                    canvas.penWidth = (p + 2).toFloat()
                }
                override fun onStartTrackingTouch(s: SeekBar?) = Unit
                override fun onStopTrackingTouch(s: SeekBar?) = Unit
            })
        }
        toolsBar.addView(widthBar)
        toolsBar.addView(divider())

        toolsBar.addView(iconButton("↶", 28) { report(DrnNative.nativeUndo(canvas.engine)) })
        toolsBar.addView(iconButton("↷", 28) { report(DrnNative.nativeRedo(canvas.engine)) })
        toolsBar.addView(iconButton("⚑", 28) { showBookmarks() })
        toolsBar.addView(iconButton("☰", 28) {
            sidebar.visibility = if (sidebar.visibility == View.VISIBLE) View.GONE else View.VISIBLE
        })
        toolsBar.addView(iconButton("⛶", 28) { toggleImmersion() })
    }

    /** 书签面板：新增锚点 + 一键跳回。长按 Frame 可折叠区域。 */
    private fun showBookmarks() {
        val items = mutableListOf<CharSequence>()
        val json = DrnNative.nativeBookmarksJson(canvas.engine) ?: "[]"
        val titles = Regex("\"title\":\"(.*?)\"").findAll(json).map { it.groupValues[1] }.toList()
        items.add("＋ 在当前视图中心加书签")
        titles.forEach { items.add("⚑ $it") }
        AlertDialog.Builder(this)
            .setTitle("书签")
            .setItems(items.toTypedArray()) { _, which ->
                if (which == 0) {
                    prompt("书签标题", "关键知识点") { title ->
                        if (title.isNotBlank()) {
                            val (cx, cy) = canvas.viewportCenterWorld()
                            val code = DrnNative.nativeAddBookmark(canvas.engine, title, cx, cy)
                            if (code != 0) report(code)
                            status.text = "已加书签「$title」"
                        }
                    }
                } else {
                    canvas.gotoBookmark(which - 1)
                    status.text = "已跳转：${titles[which - 1]}"
                }
            }
            .setNegativeButton("关闭", null)
            .show()
    }

    private fun selectTool(tool: String) {
        canvas.tool = tool
        toolButtons.forEach { (id, btn) ->
            btn.background = rounded(if (id == tool) 0x447aa2f7.toInt() else PANEL_SOFT)
        }
        status.text = when (tool) {
            DrnSurfaceView.TOOL_PEN -> "笔：直接书写"
            DrnSurfaceView.TOOL_TEXT -> "字：轻触画布输入"
            DrnSurfaceView.TOOL_IMAGE -> "图：轻触画布选图"
            else -> "组：拖拽画框，双击聚焦"
        }
    }

    private fun toggleImmersion() {
        immersive = !immersive
        val visibility = if (immersive) View.GONE else View.VISIBLE
        sidebar.visibility = visibility
        toolsScroll.visibility = visibility
        status.visibility = visibility
        immersionHint.visibility = if (immersive) View.VISIBLE else View.GONE
        minimap.visibility = visibility
    }

    /** 从核心读取小地图快照；默认节流，避免书写时每帧都解析大 JSON。 */
    private fun refreshMinimap(throttled: Boolean = false) {
        if (canvas.engine == 0L) return
        val now = System.currentTimeMillis()
        if (throttled && now - lastMinimapRefresh < 180) return
        lastMinimapRefresh = now
        minimap.setJson(DrnNative.nativeMinimapJson(canvas.engine))
    }

    private fun drnFiles(): List<File> =
        (filesDir.listFiles { f -> f.isFile && f.extension.equals("drn", true) } ?: emptyArray())
            .sortedByDescending { it.lastModified() }

    private fun refreshFiles() {
        val q = searchBox.text?.toString()?.trim().orEmpty()
        val files = drnFiles().filter { q.isEmpty() || it.name.contains(q, true) }
        adapter.clear()
        adapter.addAll(files.map { it.name })
        adapter.notifyDataSetChanged()
    }

    private fun newFile() {
        currentFile = File(filesDir, "board-${System.currentTimeMillis()}.drn")
        report(DrnNative.nativeNew(canvas.engine))
        refreshFiles()
    }

    private fun saveFile() {
        val file = currentFile ?: File(filesDir, "board.drn").also { currentFile = it }
        report(DrnNative.nativeSave(canvas.engine, file.absolutePath))
        refreshFiles()
    }

    private fun openFile(file: File) {
        currentFile = file
        report(DrnNative.nativeLoad(canvas.engine, file.absolutePath))
        canvas.renderNow()
    }

    private fun report(code: Int) {
        val msg = DrnNative.describe(code)
        status.text = msg
        Toast.makeText(this, msg, Toast.LENGTH_SHORT).show()
    }

    private fun prompt(title: String, hint: String, onOk: (String) -> Unit) {
        val input = EditText(this).apply {
            this.hint = hint
            setTextColor(TEXT)
            setHintTextColor(MUTED)
        }
        AlertDialog.Builder(this)
            .setTitle(title)
            .setView(input)
            .setPositiveButton("确定") { _, _ -> onOk(input.text.toString()) }
            .setNegativeButton("取消", null)
            .show()
    }

    private fun pickImage(x: Float, y: Float) {
        pendingImagePoint = Pair(x, y)
        val intent = Intent(Intent.ACTION_GET_CONTENT).apply { type = "image/*" }
        @Suppress("DEPRECATION")
        startActivityForResult(intent, 42)
    }

    @Deprecated("Deprecated but sufficient for minSdk 26 without androidx.activity")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != 42 || resultCode != RESULT_OK) return
        val uri: Uri = data?.data ?: return
        val bytes = contentResolver.openInputStream(uri)?.use { it.readBytes() }
        if (bytes == null) {
            status.text = "读取图片失败"
            return
        }
        val options = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        contentResolver.openInputStream(uri)?.use { BitmapFactory.decodeStream(it, null, options) }
        val scale = (640f / maxOf(options.outWidth, options.outHeight).toFloat()).coerceAtMost(1f)
        val format = when (contentResolver.getType(uri)) {
            "image/jpeg" -> 1
            "image/webp" -> 2
            else -> 0
        }
        canvas.insertImage(
            pendingImagePoint.first, pendingImagePoint.second,
            options.outWidth * scale, options.outHeight * scale, format, bytes
        )
    }

    override fun onDestroy() {
        canvas.destroy()
        super.onDestroy()
    }
}
