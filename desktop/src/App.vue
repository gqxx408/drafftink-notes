<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'

interface Overlay {
  id: number
  z: number
  kind: 'text' | 'image' | 'frame'
  x: number
  y: number
  font_size: number
  bold: boolean
  color: number
  content: string
  width: number
  height: number
  data_b64: string
  mime: string
}
interface DocDto {
  overlays: Overlay[]
  offset_x: number
  offset_y: number
  zoom: number
  dpr: number
  path: string | null
  dirty: boolean
  stroke_count: number
}
interface PointDto {
  x: number
  y: number
  pressure: number
  timestamp_ms: number
}
interface FileEntry {
  name: string
  path: string
  modified: number
  size: number
}

const overlays = ref<Overlay[]>([])
const view = ref({ ox: 0, oy: 0, zoom: 1 })
const dpr = ref(1)
const currentPath = ref<string | null>(null)
const dirty = ref(false)
const strokeCount = ref(0)
const tool = ref<'pen' | 'text' | 'image' | 'frame'>('pen')
const penColor = ref(0xff3366ff)
const penWidth = ref(10)
const libraryOpen = ref(true)
const immersion = ref(false)
const search = ref('')
const status = ref('')
const recent = ref<string[]>(JSON.parse(localStorage.getItem('drn-recent') ?? '[]') as string[])
const canvasEl = ref<HTMLDivElement | null>(null)
const searchInput = ref<HTMLInputElement | null>(null)
const imageInput = ref<HTMLInputElement | null>(null)
const textDraft = ref<{ x: number; y: number; value: string; fontSize: number; bold: boolean } | null>(null)
const textFontSize = ref(18)
const textBold = ref(false)
const imageTarget = ref<{ x: number; y: number } | null>(null)
const middleOpen = ref(true)
const libraryFolder = ref(localStorage.getItem('drn-folder') ?? '')
const files = ref<FileEntry[]>([])
const fileSearch = ref('')
const computePreprocess = ref(false)
const frameDraft = ref<{ x: number; y: number; w: number; h: number } | null>(null)

let drawing = false
let framing = false
let frameStart = { x: 0, y: 0 }
let panning = false
let lastPan = { x: 0, y: 0 }
let pending: PointDto[] = []
let needsRender = true
let rafId = 0
let saveTimer: number | undefined
let unlisten: (() => void) | undefined

// .drn 约定 0xRRGGBBAA：高字节 RGB，低字节 alpha。
// 之前写成 0xAARRGGBB，导致浅黄/橙色以及深色半透明。
const colors = [0xff3366ff, 0x202020ff, 0x2e7d32ff, 0x1565c0ff, 0xf9a825ff, 0xc62828ff]

// .drn v1 的 RGBA8888 按高字节存 RGB（0xRRGGBBAA），与 drn_core::stroke::color_f32 一致；
// 低字节是 alpha，这里只取 RGB 做 CSS 预览，避免色块与笔迹颜色错位。
function colorCss(color: number): string {
  return `#${((color >>> 24) & 0xff).toString(16).padStart(2, '0')}${((color >>> 16) & 0xff)
    .toString(16)
    .padStart(2, '0')}${((color >>> 8) & 0xff).toString(16).padStart(2, '0')}`
}

const filename = (p: string) => p.split(/[\\/]/).pop() ?? p
const filteredRecent = computed(() =>
  recent.value.filter((p) => p.toLowerCase().includes(search.value.toLowerCase())),
)
const filteredFiles = computed(() =>
  files.value.filter((f) => f.name.toLowerCase().includes(fileSearch.value.toLowerCase())),
)

function fmtTime(ts: number): string {
  return ts
    ? new Date(ts * 1000).toLocaleString('zh-CN', {
        month: '2-digit',
        day: '2-digit',
        hour: '2-digit',
        minute: '2-digit',
      })
    : ''
}

function fmtSize(n: number): string {
  return n > 1048576 ? `${(n / 1048576).toFixed(1)} MB` : `${Math.max(1, Math.round(n / 1024))} KB`
}

function rememberFolder(p: string) {
  const parts = p.split(/[\\/]/)
  parts.pop()
  const folder = parts.join('/')
  if (!folder) return
  libraryFolder.value = folder
  localStorage.setItem('drn-folder', folder)
  void refreshFiles()
}

async function refreshFiles() {
  if (!libraryFolder.value) return
  try {
    files.value = await invoke<FileEntry[]>('drn_library_files', { folder: libraryFolder.value })
  } catch (e) {
    status.value = String(e)
  }
}

async function pickFolder() {
  const folder = await invoke<string | null>('drn_pick_folder')
  if (!folder) return
  libraryFolder.value = folder
  localStorage.setItem('drn-folder', folder)
  await refreshFiles()
}

async function toggleCompute(enabled: boolean) {
  computePreprocess.value = enabled
  await invoke('drn_set_compute_preprocess', { enabled })
}

function pushRecent(p: string) {
  recent.value = [p, ...recent.value.filter((x) => x !== p)].slice(0, 12)
  localStorage.setItem('drn-recent', JSON.stringify(recent.value))
}

async function refreshDoc() {
  try {
    const doc = await invoke<DocDto>('drn_document')
    overlays.value = doc.overlays.slice().sort((a, b) => a.z - b.z)
    view.value = { ox: doc.offset_x, oy: doc.offset_y, zoom: doc.zoom }
    dpr.value = doc.dpr
    currentPath.value = doc.path
    dirty.value = doc.dirty
    strokeCount.value = doc.stroke_count
    needsRender = true
  } catch (e) {
    status.value = `读取文档失败：${String(e)}`
  }
}

function localCss(e: PointerEvent | MouseEvent | WheelEvent) {
  const rect = canvasEl.value?.getBoundingClientRect()
  return {
    x: rect ? e.clientX - rect.left : e.clientX,
    y: rect ? e.clientY - rect.top : e.clientY,
  }
}

function toPoint(e: PointerEvent): PointDto {
  const p = localCss(e)
  return {
    x: p.x * dpr.value,
    y: p.y * dpr.value,
    pressure: e.pressure > 0 ? e.pressure : 0.5,
    // serde 的 u64 不接受浮点：performance.now() 必须取整，否则每批点都会反序列化失败。
    timestamp_ms: Math.round(performance.now()),
  }
}

async function flushPending() {
  if (pending.length === 0) return
  const points = pending
  pending = []
  try {
    await invoke('drn_add_points', { points })
  } catch (e) {
    status.value = String(e)
  }
}

function scheduleSave() {
  if (saveTimer !== undefined) window.clearTimeout(saveTimer)
  saveTimer = window.setTimeout(() => {
    void invoke<string | null>('drn_save_current').catch((e) => (status.value = String(e)))
  }, 1500)
}

function onPointerDown(e: PointerEvent) {
  // Frame 覆盖层允许命中以便双击聚焦，但不阻挡在其内部继续书写。
  if ((e.target as HTMLElement).closest('.panel, .toolbar, .statusbar, .draft')) return
  const p = localCss(e)
  canvasEl.value?.setPointerCapture(e.pointerId)

  if (e.button === 1) {
    panning = true
    lastPan = { x: e.clientX, y: e.clientY }
    return
  }

  if (tool.value === 'frame') {
    framing = true
    frameStart = p
    frameDraft.value = { x: p.x, y: p.y, w: 0, h: 0 }
    return
  }

  if (tool.value === 'text') {
    textDraft.value = {
      x: p.x,
      y: p.y,
      value: '',
      fontSize: textFontSize.value,
      bold: textBold.value,
    }
    return
  }
  if (tool.value === 'image') {
    imageTarget.value = p
    imageInput.value?.click()
    return
  }

  drawing = true
  pending.push(toPoint(e))
  void invoke('drn_begin_stroke', { color: penColor.value, width: penWidth.value }).catch(
    (err) => (status.value = String(err)),
  )
}

function onPointerMove(e: PointerEvent) {
  if (panning) {
    const dx = (e.clientX - lastPan.x) * dpr.value
    const dy = (e.clientY - lastPan.y) * dpr.value
    lastPan = { x: e.clientX, y: e.clientY }
    view.value.ox -= dx / view.value.zoom
    view.value.oy -= dy / view.value.zoom
    void invoke('drn_set_viewport', {
      offsetX: view.value.ox,
      offsetY: view.value.oy,
      zoom: view.value.zoom,
    })
    needsRender = true
    return
  }
  if (framing) {
    const p = localCss(e)
    frameDraft.value = {
      x: Math.min(frameStart.x, p.x),
      y: Math.min(frameStart.y, p.y),
      w: Math.abs(p.x - frameStart.x),
      h: Math.abs(p.y - frameStart.y),
    }
    return
  }
  if (!drawing) return
  const events = e.getCoalescedEvents?.() ?? [e]
  pending.push(...events.map(toPoint))
  needsRender = true
}

async function onPointerUp(e: PointerEvent) {
  if (framing) {
    framing = false
    const d = frameDraft.value
    frameDraft.value = null
    if (d && d.w > 8 && d.h > 8) {
      const title = window.prompt('分组标题', '新分组') ?? '新分组'
      await invoke('drn_add_frame', {
        x: d.x * dpr.value,
        y: d.y * dpr.value,
        width: d.w * dpr.value,
        height: d.h * dpr.value,
        title,
      })
      await refreshDoc()
      scheduleSave()
    }
    return
  }
  if (panning) {
    panning = false
    return
  }
  if (!drawing) return
  drawing = false
  canvasEl.value?.releasePointerCapture(e.pointerId)
  await flushPending()
  await invoke('drn_end_stroke').catch((err) => (status.value = String(err)))
  await refreshDoc()
  scheduleSave()
}

function zoomAt(cssX: number, cssY: number, factor: number) {
  const sx = cssX * dpr.value
  const sy = cssY * dpr.value
  const zoom = Math.min(8, Math.max(0.1, view.value.zoom * factor))
  const wx = sx / view.value.zoom + view.value.ox
  const wy = sy / view.value.zoom + view.value.oy
  view.value = { ox: wx - sx / zoom, oy: wy - sy / zoom, zoom }
  void invoke('drn_set_viewport', {
    offsetX: view.value.ox,
    offsetY: view.value.oy,
    zoom: view.value.zoom,
  })
  needsRender = true
}

function onWheel(e: WheelEvent) {
  const p = localCss(e)
  e.preventDefault()
  if (e.ctrlKey || e.metaKey) {
    zoomAt(p.x, p.y, e.deltaY < 0 ? 1.15 : 1 / 1.15)
  } else {
    // 触控板 deltaX 横向滚动；Shift+滚轮也让纵向滚轮变成横向。
    const panX = (e.shiftKey ? e.deltaY : e.deltaX) * dpr.value / view.value.zoom
    const panY = (e.shiftKey ? 0 : e.deltaY) * dpr.value / view.value.zoom
    view.value.ox += panX
    view.value.oy += panY
    void invoke('drn_set_viewport', {
      offsetX: view.value.ox,
      offsetY: view.value.oy,
      zoom: view.value.zoom,
    })
    needsRender = true
  }
}

async function commitText() {
  const draft = textDraft.value
  if (!draft) return
  if (!draft.value.trim()) {
    textDraft.value = null
    return
  }
  await invoke('drn_add_text', {
    x: draft.x * dpr.value,
    y: draft.y * dpr.value,
    size: draft.fontSize,
    color: penColor.value,
    bold: draft.bold,
    content: draft.value,
  })
  textDraft.value = null
  await refreshDoc()
  scheduleSave()
}

async function onImagePicked(e: Event) {
  const input = e.target as HTMLInputElement
  const file = input.files?.[0]
  const target = imageTarget.value
  if (!file || !target) return
  const bytes = new Uint8Array(await file.arrayBuffer())
  const format = file.type.includes('jpeg') ? 1 : file.type.includes('webp') ? 2 : 0
  const dims = await new Promise<{ w: number; h: number }>((resolve) => {
    const img = new Image()
    img.onload = () => resolve({ w: img.naturalWidth, h: img.naturalHeight })
    img.onerror = () => resolve({ w: 320, h: 240 })
    img.src = URL.createObjectURL(file)
  })
  const scale = Math.min(1, 640 / Math.max(dims.w, dims.h))
  await invoke('drn_add_image', {
    x: target.x * dpr.value,
    y: target.y * dpr.value,
    width: dims.w * scale,
    height: dims.h * scale,
    format,
    data: Array.from(bytes),
  })
  imageTarget.value = null
  input.value = ''
  await refreshDoc()
  scheduleSave()
}

async function undo() {
  await invoke('drn_undo')
  await refreshDoc()
  scheduleSave()
}
async function redo() {
  await invoke('drn_redo')
  await refreshDoc()
  scheduleSave()
}
async function newDoc() {
  await invoke('drn_new')
  await refreshDoc()
}
async function saveDoc() {
  const p = await invoke<string | null>('drn_save')
  if (p) {
    pushRecent(p)
    rememberFolder(p)
    await refreshDoc()
  }
}
async function openDoc() {
  const p = await invoke<string | null>('drn_open')
  if (p) {
    pushRecent(p)
    rememberFolder(p)
    await refreshDoc()
  }
}
async function openRecentFile(p: string) {
  await invoke('drn_open_path', { path: p })
  rememberFolder(p)
  await refreshDoc()
}

async function onFrameDblClick(e: MouseEvent, id: number) {
  e.stopPropagation()
  const rect = canvasEl.value?.getBoundingClientRect()
  await invoke('drn_focus_frame', {
    id,
    viewportW: (rect?.width ?? 1280) * dpr.value,
    viewportH: (rect?.height ?? 800) * dpr.value,
  })
  await refreshDoc()
}

async function onCanvasDblClick() {
  await invoke('drn_exit_focus')
  await refreshDoc()
}

function overlayStyle(o: Overlay) {
  const scale = view.value.zoom / dpr.value
  return {
    left: `${(o.x - view.value.ox) * scale}px`,
    top: `${(o.y - view.value.oy) * scale}px`,
    zIndex: String(10 + o.z),
    fontSize: `${o.font_size * scale}px`,
    fontWeight: o.bold ? 700 : 400,
    color: colorCss(o.color),
    width: `${o.width * scale}px`,
    height: `${o.height * scale}px`,
  }
}

function onKey(e: KeyboardEvent) {
  const key = e.key.toLowerCase()
  if ((e.ctrlKey || e.metaKey) && key === 'z') {
    e.preventDefault()
    void (e.shiftKey ? redo() : undo())
    return
  }
  // Linux 的 Super = Meta；Windows 上 WebView 常收不到 Win 键，Alt 作等价兜底。
  if ((e.metaKey || e.altKey) && key === 'e') {
    e.preventDefault()
    immersion.value = !immersion.value
  } else if ((e.metaKey || e.altKey) && key === 'l') {
    e.preventDefault()
    libraryOpen.value = !libraryOpen.value
  } else if ((e.metaKey || e.altKey) && key === 'f') {
    e.preventDefault()
    libraryOpen.value = true
    searchInput.value?.focus()
  }
}

function onResize() {
  needsRender = true
}

function loop() {
  if (pending.length) void flushPending()
  if (needsRender) {
    needsRender = false
    void invoke('drn_render').catch((e) => (status.value = String(e)))
  }
  rafId = requestAnimationFrame(loop)
}

onMounted(async () => {
  await invoke('drn_set_metrics', { dpr: window.devicePixelRatio || 1 })
  await refreshDoc()
  await refreshFiles()
  unlisten = await listen('drn-doc-changed', () => void refreshDoc())
  window.addEventListener('keydown', onKey)
  window.addEventListener('resize', onResize)
  rafId = requestAnimationFrame(loop)
})

onBeforeUnmount(() => {
  cancelAnimationFrame(rafId)
  if (saveTimer !== undefined) window.clearTimeout(saveTimer)
  unlisten?.()
  window.removeEventListener('keydown', onKey)
  window.removeEventListener('resize', onResize)
})
</script>

<template>
  <div class="app" :class="{ immersive: immersion, 'no-library': !libraryOpen }">
    <div
      ref="canvasEl"
      class="canvas"
      @pointerdown="onPointerDown"
      @pointermove="onPointerMove"
      @pointerup="onPointerUp"
      @pointercancel="onPointerUp"
      @wheel="onWheel"
      @dblclick="onCanvasDblClick"
      @contextmenu.prevent
    >
      <div
        v-for="o in overlays"
        :key="o.id"
        class="overlay"
        :class="o.kind"
        :style="overlayStyle(o)"
        @dblclick.stop="o.kind === 'frame' && onFrameDblClick($event, o.id)"
      >
        <span v-if="o.kind === 'text'">{{ o.content }}</span>
        <img v-else-if="o.kind === 'image'" :src="`data:${o.mime};base64,${o.data_b64}`" alt="画布图片" />
        <span v-else class="frame-title">{{ o.content }}</span>
      </div>

      <div
        v-if="frameDraft"
        class="frame-draft"
        :style="{
          left: `${frameDraft.x}px`,
          top: `${frameDraft.y}px`,
          width: `${frameDraft.w}px`,
          height: `${frameDraft.h}px`,
        }"
      />
    </div>

    <aside v-if="!immersion && libraryOpen" class="panel library">
      <div class="panel-title">库</div>
      <div class="library-actions">
        <button @click="newDoc">新建</button>
        <button @click="openDoc">打开</button>
        <button @click="saveDoc">保存</button>
      </div>
      <input ref="searchInput" v-model="search" class="search" placeholder="搜索（Super+F）" />
      <div class="section-label">最近使用</div>
      <ul class="recent">
        <li v-for="p in filteredRecent" :key="p">
          <button class="recent-item" :title="p" @click="openRecentFile(p)">
            {{ filename(p) }}
          </button>
        </li>
        <li v-if="filteredRecent.length === 0" class="empty">暂无记录</li>
      </ul>
      <div class="panel-foot">库 = 文件夹；一个 .drn = 一块无限画布</div>
    </aside>

    <aside
      v-if="!immersion && middleOpen"
      class="panel files"
      :style="{ left: libraryOpen ? '266px' : '10px' }"
    >
      <div class="panel-title">
        文件
        <button class="tiny" title="选择库文件夹" @click="pickFolder">库文件夹</button>
      </div>
      <input v-model="fileSearch" class="search" placeholder="搜索画布文件" />
      <div v-if="!libraryFolder" class="empty">先选择一个库文件夹</div>
      <ul class="recent">
        <li v-for="f in filteredFiles" :key="f.path">
          <button class="recent-item" :title="f.path" @click="openRecentFile(f.path)">
            <span class="file-name">{{ f.name }}</span>
            <span class="file-meta">{{ fmtTime(f.modified) }} · {{ fmtSize(f.size) }}</span>
          </button>
        </li>
        <li v-if="libraryFolder && filteredFiles.length === 0" class="empty">该文件夹没有 .drn</li>
      </ul>
      <button class="tiny" @click="refreshFiles">刷新列表</button>
    </aside>

    <div v-if="!immersion" class="toolbar panel">
      <div class="group">
        <button :class="{ active: tool === 'pen' }" title="手写" @click="tool = 'pen'">✎ 笔</button>
        <button :class="{ active: tool === 'text' }" title="打字" @click="tool = 'text'">T 字</button>
        <input
          v-model.number="textFontSize"
          class="font-size"
          type="number"
          min="8"
          max="120"
          title="字号"
        />
        <button :class="{ active: textBold }" title="加粗" @click="textBold = !textBold">
          <b>B</b>
        </button>
        <button :class="{ active: tool === 'image' }" title="图片" @click="tool = 'image'">▧ 图</button>
        <button :class="{ active: tool === 'frame' }" title="分组框" @click="tool = 'frame'">▣ 组</button>
      </div>
      <div class="group colors">
        <button
          v-for="c in colors"
          :key="c"
          class="swatch"
          :style="{ background: colorCss(c) }"
          :class="{ active: penColor === c }"
          @click="penColor = c"
        />
        <input v-model.number="penWidth" type="range" min="2" max="32" title="笔宽" />
      </div>
      <div class="group">
        <button title="撤销 Ctrl+Z" @click="undo">↶</button>
        <button title="重做 Ctrl+Shift+Z" @click="redo">↷</button>
        <button title="沉浸模式 Super+E" @click="immersion = !immersion">⛶</button>
        <button title="库栏 Super+L" @click="libraryOpen = !libraryOpen">☰</button>
        <button :class="{ active: middleOpen }" title="文件栏" @click="middleOpen = !middleOpen">
          ▤
        </button>
        <button
          :class="{ active: computePreprocess }"
          title="GPU 预处理（基准较慢，默认关）"
          @click="toggleCompute(!computePreprocess)"
        >
          ⚡
        </button>
      </div>
    </div>

    <div v-if="immersion" class="immersion-hint panel" @click="immersion = false">
      沉浸模式 · 点击退出（Super+E）
    </div>

    <div
      v-if="textDraft"
      class="draft panel"
      :style="{
        left: `${textDraft.x}px`,
        top: `${textDraft.y}px`,
        fontSize: `${textDraft.fontSize}px`,
        fontWeight: textDraft.bold ? 700 : 400,
      }"
    >
      <input
        v-model="textDraft.value"
        autofocus
        placeholder="输入文字，回车提交"
        @keydown.enter.prevent="commitText"
        @keydown.esc.prevent="textDraft = null"
      />
    </div>

    <input ref="imageInput" type="file" accept="image/*" hidden @change="onImagePicked" />

    <div class="statusbar panel">
      <span>{{ currentPath ? filename(currentPath) : '未保存画布' }}</span>
      <span>{{ dirty ? '● 有改动' : '已保存' }}</span>
      <span>{{ strokeCount }} 笔迹</span>
      <span v-if="status" class="error">{{ status }}</span>
      <span class="spacer" />
      <span>滚轮/中键拖动平移 · Ctrl+滚轮缩放 · Super+E 沉浸</span>
    </div>
  </div>
</template>
