<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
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
  collapsed: boolean
}
interface ImageObj {
  id: number
  x: number
  y: number
  width: number
  height: number
  rotation: number
}
interface MiniBlock {
  kind: string
  x: number
  y: number
  w: number
  h: number
}
interface MinimapDto {
  min_x: number
  min_y: number
  max_x: number
  max_y: number
  blocks: MiniBlock[]
  grid_w: number
  grid_h: number
  grid: number[]
  view_x: number
  view_y: number
  view_w: number
  view_h: number
}
interface BookmarkDto {
  title: string
  x: number
  y: number
}
interface DocDto {
  overlays: Overlay[]
  images: ImageObj[]
  bookmarks: BookmarkDto[]
  minimap: MinimapDto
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
const images = ref<ImageObj[]>([])
const bookmarks = ref<BookmarkDto[]>([])
const minimap = ref<MinimapDto | null>(null)
const selectedImage = ref<number | null>(null)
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
// §6.4/§8：自动保存默认 30s，可在库栏调整。
const autoSaveSeconds = ref(
  Math.max(1, Number(localStorage.getItem('drn-autosave-seconds') ?? '30') || 30),
)
watch(autoSaveSeconds, (v) => localStorage.setItem('drn-autosave-seconds', String(v)))

let drawing = false
// 鼠标单击空白 = 直接打字；拖动才起笔。笔/触摸仍即时起笔（§6.4）。
let mouseDown: { p: { x: number; y: number }; point: PointDto; moved: boolean } | null = null
type ImageGesture = {
  kind: 'move' | 'resize' | 'rotate'
  id: number
  startWorld: { x: number; y: number }
  original: ImageObj
}
let imageGesture: ImageGesture | null = null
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
    images.value = doc.images ?? []
    bookmarks.value = doc.bookmarks ?? []
    minimap.value = doc.minimap ?? null
    view.value = { ox: doc.offset_x, oy: doc.offset_y, zoom: doc.zoom }
    dpr.value = doc.dpr
    currentPath.value = doc.path
    dirty.value = doc.dirty
    strokeCount.value = doc.stroke_count
    needsRender = true
    void nextTick(() => drawMinimap())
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

const selectedImageObj = computed(() => images.value.find((i) => i.id === selectedImage.value) ?? null)

// ---- 小地图 ----
const mapEl = ref<HTMLCanvasElement | null>(null)
const mapSize = { w: 196, h: 132 }

function mapTransform() {
  const m = minimap.value
  if (!m) return null
  const pad = 40
  const minX = Math.min(m.min_x, m.view_x)
  const minY = Math.min(m.min_y, m.view_y)
  const maxX = Math.max(m.max_x, m.view_x + m.view_w)
  const maxY = Math.max(m.max_y, m.view_y + m.view_h)
  const spanX = Math.max(maxX - minX, 1)
  const spanY = Math.max(maxY - minY, 1)
  const scale = Math.min((mapSize.w - pad) / spanX, (mapSize.h - pad) / spanY)
  const offX = (mapSize.w - spanX * scale) / 2
  const offY = (mapSize.h - spanY * scale) / 2
  return { minX, minY, scale, offX, offY }
}

function drawMinimap() {
  const canvas = mapEl.value
  const m = minimap.value
  if (!canvas || !m) return
  const ctx = canvas.getContext('2d')
  if (!ctx) return
  const t = mapTransform()
  if (!t) return
  const dpr = window.devicePixelRatio || 1
  if (canvas.width !== mapSize.w * dpr || canvas.height !== mapSize.h * dpr) {
    canvas.width = mapSize.w * dpr
    canvas.height = mapSize.h * dpr
    canvas.style.width = `${mapSize.w}px`
    canvas.style.height = `${mapSize.h}px`
  }
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0)
  ctx.clearRect(0, 0, mapSize.w, mapSize.h)
  ctx.fillStyle = 'rgba(18,19,24,0.92)'
  ctx.fillRect(0, 0, mapSize.w, mapSize.h)

  // 笔迹热力：格子按世界包围盒归一化，必须走和轮廓相同的世界→小地图变换。
  const worldW = Math.max(m.max_x - m.min_x, 1)
  const worldH = Math.max(m.max_y - m.min_y, 1)
  const cw = (worldW / m.grid_w) * t.scale
  const ch = (worldH / m.grid_h) * t.scale
  const originX = t.offX + (m.min_x - t.minX) * t.scale
  const originY = t.offY + (m.min_y - t.minY) * t.scale
  let peak = 1
  for (const v of m.grid) peak = Math.max(peak, v)
  for (let gy = 0; gy < m.grid_h; gy++) {
    for (let gx = 0; gx < m.grid_w; gx++) {
      const v = m.grid[gy * m.grid_w + gx]
      if (!v) continue
      const a = Math.min(0.85, 0.18 + 0.67 * Math.log1p(v) / Math.log1p(peak))
      ctx.fillStyle = `rgba(122,162,247,${a.toFixed(3)})`
      ctx.fillRect(originX + gx * cw, originY + gy * ch, cw + 0.6, ch + 0.6)
    }
  }
  // Frame / 图片轮廓
  for (const b of m.blocks) {
    const x = t.offX + (b.x - t.minX) * t.scale
    const y = t.offY + (b.y - t.minY) * t.scale
    const w = Math.max(b.w * t.scale, 2)
    const h = Math.max(b.h * t.scale, 2)
    ctx.strokeStyle = b.kind === 'folded' ? 'rgba(249,168,37,0.9)' : 'rgba(122,162,247,0.85)'
    ctx.lineWidth = 1
    ctx.strokeRect(x, y, w, h)
  }
  // 当前视口
  const vx = t.offX + (m.view_x - t.minX) * t.scale
  const vy = t.offY + (m.view_y - t.minY) * t.scale
  const vw = Math.max(m.view_w * t.scale, 4)
  const vh = Math.max(m.view_h * t.scale, 4)
  ctx.strokeStyle = 'rgba(255,255,255,0.95)'
  ctx.lineWidth = 1.5
  ctx.strokeRect(vx, vy, vw, vh)
  ctx.strokeStyle = 'rgba(255,255,255,0.35)'
  ctx.lineWidth = 1
  ctx.strokeRect(t.offX, t.offY, (m.max_x - m.min_x) * t.scale, (m.max_y - m.min_y) * t.scale)
}

/** 视口变化后本地同步小地图的视口框，避免每次平移都回后端拉全量文档。 */
function syncMinimapViewport() {
  const m = minimap.value
  if (!m) return
  const rect = canvasEl.value?.getBoundingClientRect()
  const vw = (rect?.width ?? 1280) * dpr.value
  const vh = (rect?.height ?? 800) * dpr.value
  const zoom = Math.max(view.value.zoom, 0.0001)
  m.view_x = view.value.ox
  m.view_y = view.value.oy
  m.view_w = vw / zoom
  m.view_h = vh / zoom
  drawMinimap()
}

async function jumpToWorld(wx: number, wy: number) {
  const rect = canvasEl.value?.getBoundingClientRect()
  const vw = (rect?.width ?? 1280) * dpr.value
  const vh = (rect?.height ?? 800) * dpr.value
  const zoom = view.value.zoom
  const ox = wx - vw / (2 * zoom)
  const oy = wy - vh / (2 * zoom)
  view.value = { ox, oy, zoom }
  await invoke('drn_set_viewport', { offsetX: ox, offsetY: oy, zoom })
  needsRender = true
  syncMinimapViewport()
}

let mapDragging = false

function onMinimapPointerDown(e: PointerEvent) {
  mapDragging = true
  mapEl.value?.setPointerCapture(e.pointerId)
  onMinimapPointer(e)
}

function onMinimapPointerMove(e: PointerEvent) {
  if (!mapDragging) return
  onMinimapPointer(e)
}

function onMinimapPointer(e: PointerEvent) {
  const t = mapTransform()
  if (!t) return
  const rect = mapEl.value?.getBoundingClientRect()
  if (!rect) return
  const px = e.clientX - rect.left
  const py = e.clientY - rect.top
  const wx = t.minX + (px - t.offX) / t.scale
  const wy = t.minY + (py - t.offY) / t.scale
  void jumpToWorld(wx, wy)
}

// ---- 书签 ----
const bookmarkTitle = ref('')

async function addBookmark() {
  const title = bookmarkTitle.value.trim()
  if (!title) {
    status.value = '先给书签起个名字'
    return
  }
  const rect = canvasEl.value?.getBoundingClientRect()
  const vw = (rect?.width ?? 1280) * dpr.value
  const vh = (rect?.height ?? 800) * dpr.value
  const cx = view.value.ox + vw / (2 * view.value.zoom)
  const cy = view.value.oy + vh / (2 * view.value.zoom)
  await invoke('drn_add_bookmark', { title, x: cx, y: cy })
  bookmarkTitle.value = ''
  status.value = `已加书签「${title}」`
}

async function gotoBookmark(i: number) {
  const rect = canvasEl.value?.getBoundingClientRect()
  await invoke('drn_goto_bookmark', {
    index: i,
    viewportW: (rect?.width ?? 1280) * dpr.value,
    viewportH: (rect?.height ?? 800) * dpr.value,
  })
  await refreshDoc()
  needsRender = true
}

async function removeBookmark(i: number) {
  await invoke('drn_remove_bookmark', { index: i })
  await refreshDoc()
}

async function toggleCollapse(id: number) {
  await invoke('drn_toggle_frame_collapse', { id })
  await refreshDoc()
  needsRender = true
}

function toWorld(p: { x: number; y: number }) {
  return { x: p.x * dpr.value + view.value.ox, y: p.y * dpr.value + view.value.oy }
}

/** 逆旋转后落在图片本地矩形内即命中；从后往前找，命中栈顶图片。 */
function hitImage(wx: number, wy: number): ImageObj | null {
  for (let i = images.value.length - 1; i >= 0; i--) {
    const img = images.value[i]
    const cx = img.x + img.width / 2
    const cy = img.y + img.height / 2
    const a = (-img.rotation * Math.PI) / 180
    const dx = wx - cx
    const dy = wy - cy
    const lx = dx * Math.cos(a) - dy * Math.sin(a)
    const ly = dx * Math.sin(a) + dy * Math.cos(a)
    if (Math.abs(lx) <= img.width / 2 && Math.abs(ly) <= img.height / 2) return img
  }
  return null
}

function normalizeAngle(deg: number) {
  let d = deg
  while (d > 180) d -= 360
  while (d < -180) d += 360
  return d
}

async function startImageGesture(kind: ImageGesture['kind'], e: PointerEvent, img: ImageObj) {
  selectedImage.value = img.id
  const p = toWorld(localCss(e))
  imageGesture = { kind, id: img.id, startWorld: p, original: { ...img } }
  await invoke('drn_begin_image_edit', { id: img.id })
  canvasEl.value?.setPointerCapture(e.pointerId)
}

async function applyImageGesture(e: PointerEvent) {
  if (!imageGesture) return
  const w = toWorld(localCss(e))
  const { original, kind, id } = imageGesture
  let next = { ...original }
  if (kind === 'move') {
    next.x = original.x + (w.x - imageGesture.startWorld.x)
    next.y = original.y + (w.y - imageGesture.startWorld.y)
  } else if (kind === 'resize') {
    const cx = original.x + original.width / 2
    const cy = original.y + original.height / 2
    const a = (-original.rotation * Math.PI) / 180
    const dx = w.x - cx
    const dy = w.y - cy
    const lx = dx * Math.cos(a) - dy * Math.sin(a)
    const ly = dx * Math.sin(a) + dy * Math.cos(a)
    next.width = Math.max(16, lx * 2)
    next.height = Math.max(16, ly * 2)
  } else {
    const cx = original.x + original.width / 2
    const cy = original.y + original.height / 2
    next.rotation = normalizeAngle((Math.atan2(w.y - cy, w.x - cx) * 180) / Math.PI + 90)
  }
  const idx = images.value.findIndex((i) => i.id === id)
  if (idx >= 0) images.value[idx] = next
  dirty.value = true
  needsRender = true
  await invoke('drn_set_image_transform', {
    id,
    x: next.x,
    y: next.y,
    width: next.width,
    height: next.height,
    rotation: next.rotation,
  }).catch((err) => (status.value = String(err)))
}

async function finishImageGesture(e: PointerEvent) {
  if (!imageGesture) return
  const id = imageGesture.id
  imageGesture = null
  canvasEl.value?.releasePointerCapture(e.pointerId)
  await invoke('drn_end_image_edit').catch((err) => (status.value = String(err)))
  await refreshDoc()
  scheduleSave()
  status.value = `图片 ${id} 已调整`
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
  }, Math.max(1, autoSaveSeconds.value) * 1000)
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

  // 笔工具下点中图片 = 选中并拖动；点空白才落字/书写。
  if (tool.value === 'pen' && e.button === 0) {
    const w = toWorld(p)
    const img = hitImage(w.x, w.y)
    if (img) {
      void startImageGesture('move', e, img)
      return
    }
    selectedImage.value = null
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

  // 鼠标左键：先等一下，松手没拖动就是「点哪打哪」；拖动才起笔。
  if (e.pointerType === 'mouse' && e.button === 0) {
    mouseDown = { p, point: toPoint(e), moved: false }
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
    syncMinimapViewport()
    return
  }
  if (imageGesture) {
    void applyImageGesture(e)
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
  if (mouseDown && !drawing) {
    const dx = localCss(e).x - mouseDown.p.x
    const dy = localCss(e).y - mouseDown.p.y
    if (dx * dx + dy * dy > 9) {
      mouseDown.moved = true
      drawing = true
      pending.push(mouseDown.point)
      void invoke('drn_begin_stroke', { color: penColor.value, width: penWidth.value }).catch(
        (err) => (status.value = String(err)),
      )
    } else {
      return
    }
  }
  if (!drawing) return
  const events = e.getCoalescedEvents?.() ?? [e]
  pending.push(...events.map(toPoint))
  needsRender = true
}

async function onPointerUp(e: PointerEvent) {
  if (imageGesture) {
    await finishImageGesture(e)
    return
  }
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
  if (mouseDown && !drawing) {
    const p = mouseDown.p
    mouseDown = null
    canvasEl.value?.releasePointerCapture(e.pointerId)
    // 单击空白直接落文字光标，不切模式。
    textDraft.value = {
      x: p.x,
      y: p.y,
      value: '',
      fontSize: textFontSize.value,
      bold: textBold.value,
    }
    return
  }
  mouseDown = null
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
  syncMinimapViewport()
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
    syncMinimapViewport()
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

async function insertImageFile(file: File, target: { x: number; y: number }) {
  const bytes = new Uint8Array(await file.arrayBuffer())
  const format = file.type.includes('jpeg') ? 1 : file.type.includes('webp') ? 2 : 0
  const dims = await new Promise<{ w: number; h: number }>((resolve) => {
    const img = new Image()
    const url = URL.createObjectURL(file)
    const done = (w: number, h: number) => {
      URL.revokeObjectURL(url)
      resolve({ w, h })
    }
    img.onload = () => done(img.naturalWidth, img.naturalHeight)
    img.onerror = () => done(320, 240)
    img.src = url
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
  await refreshDoc()
  scheduleSave()
}

async function onImagePicked(e: Event) {
  const input = e.target as HTMLInputElement
  const file = input.files?.[0]
  const target = imageTarget.value
  imageTarget.value = null
  input.value = ''
  if (!file || !target) return
  await insertImageFile(file, target)
}

function onDrop(e: DragEvent) {
  const file = e.dataTransfer?.files?.[0]
  if (!file || !file.type.startsWith('image/')) return
  const rect = canvasEl.value?.getBoundingClientRect()
  if (!rect) return
  void insertImageFile(file, { x: e.clientX - rect.left, y: e.clientY - rect.top })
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
async function exportPng() {
  const p = await invoke<string | null>('drn_export_png')
  if (p) status.value = `已导出 ${p}`
}

async function exportPdf() {
  const p = await invoke<string | null>('drn_export_pdf')
  if (p) status.value = `已导出 ${p}`
}

async function exportPdfAll() {
  const p = await invoke<string | null>('drn_export_pdf_all')
  if (p) status.value = `已导出整画布 ${p}`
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
  const style: Record<string, string> = {
    left: `${(o.x - view.value.ox) * scale}px`,
    top: `${(o.y - view.value.oy) * scale}px`,
    zIndex: String(10 + o.z),
    fontSize: `${o.font_size * scale}px`,
    fontWeight: String(o.bold ? 700 : 400),
    color: colorCss(o.color),
  }
  if (o.kind === 'frame' && o.collapsed) {
    // 折叠后只显示一个小芯片，不再占整块虚线框。
    style.width = 'auto'
    style.height = 'auto'
  } else {
    style.width = `${o.width * scale}px`
    style.height = `${o.height * scale}px`
  }
  return style
}

function startSelectedGesture(kind: ImageGesture['kind'], e: PointerEvent) {
  const img = selectedImageObj.value
  if (img) void startImageGesture(kind, e, img)
}

function imageSelectionStyle(img: ImageObj) {
  const scale = view.value.zoom / dpr.value
  return {
    left: `${(img.x - view.value.ox) * scale}px`,
    top: `${(img.y - view.value.oy) * scale}px`,
    width: `${img.width * scale}px`,
    height: `${img.height * scale}px`,
    transform: `rotate(${img.rotation}deg)`,
  }
}

function onKey(e: KeyboardEvent) {
  const key = e.key.toLowerCase()
  if (key === 'f11') {
    // 交给 Rust 切全屏：切完会重建 wgpu swapchain，否则 Windows 下画布会透明。
    e.preventDefault()
    void invoke('drn_toggle_fullscreen').catch((err) => (status.value = String(err)))
    return
  }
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
  syncMinimapViewport()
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
  // 展台 handoff：冷启动时应 deep link 取包（无深链则扫描共享目录兜底）；
  // 运行中由 onOpenUrl 事件触发，focus 作为多实例/系统未投递事件的兜底。
  void (async () => {
    const { getCurrent, onOpenUrl } = await import('@tauri-apps/plugin-deep-link')
    const startUrls = await getCurrent()
    if (startUrls?.some(isHandoffUrl)) {
      await consumeHandoff()
    } else {
      void consumeHandoff()
    }
    await onOpenUrl((urls) => void onDeepLinkUrls(urls))
  })()
  window.addEventListener('focus', consumeHandoff)
})

/**
 * 处理 drafftink://notes/import?ticket=<uuid> 深链。
 * 深链只作为唤醒信号；实际图片从共享 handoff 目录按 ticket 校验读取。
 * 拒绝其它 URL，避免把任意链接当成导入命令。
 */
function isHandoffUrl(url: string): boolean {
  try {
    const parsed = new URL(url)
    return (
      parsed.protocol === 'drafftink:' &&
      parsed.hostname === 'notes' &&
      parsed.pathname === '/import' &&
      /^[0-9a-fA-F-]{36}$/.test(parsed.searchParams.get('ticket') ?? '')
    )
  } catch {
    return false
  }
}

async function onDeepLinkUrls(urls: string[]): Promise<void> {
  if (!urls.some(isHandoffUrl)) return
  await consumeHandoff()
}

/** 取走展台交接包并刷新画布；无待处理包时静默返回。 */
async function consumeHandoff(): Promise<void> {
  try {
    const inserted = await invoke<unknown | null>('drn_take_pending_handoff')
    if (inserted) {
      await refreshDoc()
      scheduleSave()
      status.value = '已接收展台拍照'
    }
  } catch (e) {
    status.value = `展台交接失败：${String(e)}`
  }
}

onBeforeUnmount(() => {
  cancelAnimationFrame(rafId)
  if (saveTimer !== undefined) window.clearTimeout(saveTimer)
  unlisten?.()
  window.removeEventListener('keydown', onKey)
  window.removeEventListener('resize', onResize)
  window.removeEventListener('focus', consumeHandoff)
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
      @dragover.prevent
      @drop.prevent="onDrop"
      @dblclick="onCanvasDblClick"
      @contextmenu.prevent
    >
      <div
        v-for="o in overlays"
        :key="o.id"
        class="overlay"
        :class="[o.kind, { collapsed: o.collapsed }]"
        :style="overlayStyle(o)"
        @dblclick.stop="o.kind === 'frame' && onFrameDblClick($event, o.id)"
      >
        <span v-if="o.kind === 'text'">{{ o.content }}</span>
        <img v-else-if="o.kind === 'image'" :src="`data:${o.mime};base64,${o.data_b64}`" alt="画布图片" />
        <span v-else class="frame-title">
          {{ o.content }}
          <button
            class="fold-btn"
            :title="o.collapsed ? '展开' : '折叠'"
            @pointerdown.stop
            @click.stop="toggleCollapse(o.id)"
            @dblclick.stop
          >
            {{ o.collapsed ? '▸' : '▾' }}
          </button>
        </span>
      </div>

      <!-- 小地图：点击/拖动即跳转，避免在无限画布里迷路 -->
      <div
        v-if="!immersion"
        class="minimap"
        title="小地图：点击或拖动跳转"
        @pointerdown.stop
        @pointermove.stop
        @pointerup.stop
      >
        <canvas
          ref="mapEl"
          @pointerdown="onMinimapPointerDown"
          @pointermove="onMinimapPointerMove"
          @pointerup="mapDragging = false"
          @pointercancel="mapDragging = false"
        />
      </div>

      <div
        v-if="selectedImageObj"
        class="image-selection"
        :style="imageSelectionStyle(selectedImageObj)"
      >
        <div
          class="image-handle rotate"
          title="拖动旋转"
          @pointerdown.stop="startSelectedGesture('rotate', $event)"
        />
        <div
          class="image-handle resize"
          title="拖动缩放"
          @pointerdown.stop="startSelectedGesture('resize', $event)"
        />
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
        <button @click="exportPng">导出PNG</button>
        <button @click="exportPdf">导出PDF</button>
        <button @click="exportPdfAll">整册PDF</button>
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
      <div class="section-label">书签（锚点）</div>
      <div class="bookmark-add">
        <input
          v-model="bookmarkTitle"
          class="search"
          placeholder="书签名，回车添加到当前视图中心"
          @keydown.enter="addBookmark"
        />
        <button class="tiny" @click="addBookmark">+</button>
      </div>
      <ul class="recent">
        <li v-for="(b, i) in bookmarks" :key="`${b.title}-${i}`">
          <div class="bookmark-row">
            <button class="recent-item" :title="`跳转 ${b.title}`" @click="gotoBookmark(i)">
              <span class="file-name">{{ b.title }}</span>
              <span class="file-meta">{{ Math.round(b.x) }}, {{ Math.round(b.y) }}</span>
            </button>
            <button class="tiny" title="删除书签" @click="removeBookmark(i)">✕</button>
          </div>
        </li>
        <li v-if="bookmarks.length === 0" class="empty">还没有书签</li>
      </ul>
      <div class="panel-foot">
        库 = 文件夹；一个 .drn = 一块无限画布<br />
        自动保存 <input v-model.number="autoSaveSeconds" class="tiny" type="number" min="1" max="300" /> 秒
      </div>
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
      <span>单击图片拖动 · 角点缩放 · 圆点旋转 · 单击空白打字 · 拖动书写 · 拖入图片 · 中键平移 · Ctrl+滚轮缩放</span>
    </div>
  </div>
</template>
