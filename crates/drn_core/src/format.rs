//! `.drn` 二进制格式 v1，小端序（设计文档 §5）。
//!
//! 实现约定（三条容易出错的地方，均按定稿执行）：
//! 1. Element 长度字段为 u32，图片 payload 可超过 64 KiB。
//! 2. Stroke 首点显式存绝对世界坐标，后续点存相对偏移。
//! 3. CRC32 覆盖 magic 之后的全部字节，边写边算、末尾追加；读取时流式比对。
//!
//! 相对偏移的 `prev` 使用**解码后的重建坐标**推进，而不是原始浮点坐标，
//! 否则 1/8 量化误差会沿点列累积，导致「写入→读取→写入」字节不一致。

use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use crc32fast::Hasher;
use std::collections::HashMap;
use std::io::{self, Read, Write};

pub const MAGIC: &[u8; 4] = b"DRN\0";
pub const VERSION: u16 = 1;
pub const INDEX_MAGIC: &[u8; 4] = b"IDX\0";
pub const FILE_HEADER_LEN: usize = 16;
pub const ELEMENT_HEADER_LEN: usize = 20;
pub const TILE_SIZE: i32 = 1024;

/// flags.bit0：存在 Index Block。bit1（数据区整体 zstd）在 v1 保留、不启用。
pub const FLAG_HAS_INDEX: u16 = 1 << 0;
/// flags.bit2：存在 Bookmark Block（锚点/书签）。
pub const FLAG_HAS_BOOKMARKS: u16 = 1 << 2;
pub const FLAG_PAYLOAD_COMPRESSED: u8 = 1 << 0;
/// Element flags.bit1：Text 加粗。payload 布局不变，旧解析器可安全忽略。
pub const FLAG_TEXT_BOLD: u8 = 1 << 1;
/// Bookmark Block 的 magic。
pub const BOOKMARK_MAGIC: &[u8; 4] = b"BMK\0";

/// 单个 payload 上限，避免被恶意 length 触发超大分配。
const MAX_PAYLOAD: u32 = 512 * 1024 * 1024;
/// 单点笔画至少 1 点；上限用于读取前校验，避免声明超大 point_count 时分配爆炸。
const MAX_POINTS: usize = 20_000_000;

pub type Result<T> = std::result::Result<T, DrnError>;

#[derive(Debug, thiserror::Error)]
pub enum DrnError {
    #[error("文件 magic 不是 DRN\\0")]
    BadMagic,
    #[error("不支持的文件版本 {0}（本实现支持 {VERSION}）")]
    UnsupportedVersion(u16),
    #[error("未知元素类型 {0}")]
    UnknownElementType(u8),
    #[error("未知图片格式 {0}")]
    UnknownImageFormat(u8),
    #[error("笔画点数为 0；v1 规定 N >= 1")]
    EmptyStroke,
    #[error("压缩 payload 声明原始长度 {expected}，实际解压得到 {actual}")]
    CompressedLengthMismatch { expected: usize, actual: usize },
    #[error("payload 长度 {0} 超过上限")]
    PayloadTooLarge(u32),
    #[error("单段坐标偏移 {0} 世界像素超出 i16 量化范围（±4096）")]
    DeltaOutOfRange(f32),
    #[error("Index Block magic 不是 IDX\\0")]
    BadIndexMagic,
    #[error("Bookmark Block magic 不是 BMK\\0")]
    BadBookmarkMagic,
    #[error("CRC32 校验失败：文件记录 {expected:08x}，实际计算 {actual:08x}")]
    CrcMismatch { expected: u32, actual: u32 },
    #[error("Text 内容不是合法 UTF-8")]
    InvalidUtf8(#[from] std::string::FromUtf8Error),
    #[error("I/O 错误：{0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ElementType {
    Stroke = 0,
    Text = 1,
    Image = 2,
    /// M5 / §6.5：画布内分组，替代 OneNote 的子页面；不产生翻页。
    Frame = 4,
}

impl TryFrom<u8> for ElementType {
    type Error = DrnError;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Stroke),
            1 => Ok(Self::Text),
            2 => Ok(Self::Image),
            4 => Ok(Self::Frame),
            other => Err(DrnError::UnknownElementType(other)),
        }
    }
}

impl ElementType {
    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ImageFormat {
    Png = 0,
    Jpeg = 1,
    Webp = 2,
}

impl TryFrom<u8> for ImageFormat {
    type Error = DrnError;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Png),
            1 => Ok(Self::Jpeg),
            2 => Ok(Self::Webp),
            other => Err(DrnError::UnknownImageFormat(other)),
        }
    }
}

/// 格式层的点：v1 payload 只持久化 x / y / pressure。
/// FFI 层的 tilt 与 timestamp（§3.3）属于采集元数据，v1 不落盘——见文档「待验证项」记录。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
    /// 0.0 ~ 1.0，写入时量化为 u16，读取时反量化，故不保证位级相等。
    pub pressure: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stroke {
    pub color: u32,
    pub base_width: f32,
    pub points: Vec<Point>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Text {
    pub x: f32,
    pub y: f32,
    pub font_size: f32,
    pub color: u32,
    pub content: String,
    /// 加粗存于 Element flags.bit1，不改变 payload（v1 内扩展）。
    pub bold: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// 旋转角（度，顺时针）。v1 不升版本扩展：存在 Element Header 的 reserved u16 中，
    /// 以 0.01° 量化为 i16；payload 布局不变，旧解析器按保留字段忽略。
    pub rotation: f32,
    pub format: ImageFormat,
    /// 原样嵌入的 PNG / JPEG / WEBP 字节，不二次解码。
    pub data: Vec<u8>,
}

/// 画布内分组（§6.5）。children 存元素 id；删除 Frame 不删除子元素。
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub title: String,
    pub children: Vec<u64>,
    /// 折叠状态：收起后该区域内的内容不参与渲染与命中。
    /// v1 向后兼容扩展：存在 payload 末尾的可选标志字节（旧文件没有该字节即 false）。
    pub collapsed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ElementKind {
    Stroke(Stroke),
    Text(Text),
    Image(Image),
    Frame(Frame),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Element {
    pub id: u64,
    pub z: i32,
    /// 该元素 payload 是否用 zstd 压缩（Element Header flags.bit0）。
    pub compressed: bool,
    pub kind: ElementKind,
}

impl Element {
    pub fn element_type(&self) -> ElementType {
        match self.kind {
            ElementKind::Stroke(_) => ElementType::Stroke,
            ElementKind::Text(_) => ElementType::Text,
            ElementKind::Image(_) => ElementType::Image,
            ElementKind::Frame(_) => ElementType::Frame,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TileEntry {
    pub tile_x: i32,
    pub tile_y: i32,
    pub ids: Vec<u64>,
}

/// 锚点/书签：指向画布上的一个世界坐标，用于「一键跳回关键知识点」。
#[derive(Debug, Clone, PartialEq)]
pub struct Bookmark {
    pub title: String,
    pub x: f32,
    pub y: f32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DrnFile {
    pub flags: u16,
    pub elements: Vec<Element>,
    pub index: Option<Vec<TileEntry>>,
    /// 文档级书签；为空时文件里不写 Bookmark Block。
    pub bookmarks: Vec<Bookmark>,
}

// ---------------------------------------------------------------------------
// CRC 流式包装
// ---------------------------------------------------------------------------

struct CrcWriter<W: Write> {
    inner: W,
    hasher: Hasher,
}

impl<W: Write> CrcWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Hasher::new(),
        }
    }

    /// 把计算出的 CRC32 追加到底层 writer，返回底层 writer。
    fn finish(mut self) -> io::Result<W> {
        let crc = self.hasher.finalize();
        self.inner.write_all(&crc.to_le_bytes())?;
        self.inner.flush()?;
        Ok(self.inner)
    }
}

impl<W: Write> Write for CrcWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct CrcReader<R: Read> {
    inner: R,
    hasher: Hasher,
}

impl<R: Read> CrcReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Hasher::new(),
        }
    }

    /// 读到 EOF：最后 4 字节是文件内 CRC，其余字节仍计入校验。
    fn read_tail_and_expected_crc(&mut self) -> io::Result<u32> {
        let mut tail = Vec::new();
        self.inner.read_to_end(&mut tail)?;
        if tail.len() < 4 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "缺少末尾 CRC32 字段",
            ));
        }
        let split = tail.len() - 4;
        self.hasher.update(&tail[..split]);
        let mut buf = [0u8; 4];
        buf.copy_from_slice(&tail[split..]);
        Ok(u32::from_le_bytes(buf))
    }

    fn compare(self, expected: u32) -> Result<()> {
        let actual = self.hasher.finalize();
        if actual != expected {
            return Err(DrnError::CrcMismatch { expected, actual });
        }
        Ok(())
    }
}

impl<R: Read> Read for CrcReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

// ---------------------------------------------------------------------------
// 量化辅助
// ---------------------------------------------------------------------------

fn quant_pressure(p: f32) -> u16 {
    if !p.is_finite() {
        return 0;
    }
    (p.clamp(0.0, 1.0) * 65535.0).round() as u16
}

fn dequant_pressure(q: u16) -> f32 {
    q as f32 / 65535.0
}

fn checked_delta(raw: f32) -> Result<i16> {
    if !(-32768.0..=32767.0).contains(&raw) {
        return Err(DrnError::DeltaOutOfRange(raw / 8.0));
    }
    Ok(raw.round() as i16)
}

// ---------------------------------------------------------------------------
// payload 编解码
// ---------------------------------------------------------------------------

fn encode_stroke(stroke: &Stroke) -> Result<Vec<u8>> {
    let n = stroke.points.len();
    if n == 0 {
        return Err(DrnError::EmptyStroke);
    }

    let mut out = Vec::new();
    out.write_u32::<LittleEndian>(stroke.color)?;
    out.write_f32::<LittleEndian>(stroke.base_width)?;
    out.write_u32::<LittleEndian>(n as u32)?;

    let anchor = stroke.points[0];
    out.write_f32::<LittleEndian>(anchor.x)?;
    out.write_f32::<LittleEndian>(anchor.y)?;
    out.write_u16::<LittleEndian>(quant_pressure(anchor.pressure))?;
    out.write_u16::<LittleEndian>(0)?; // pad

    // prev 用重建坐标推进：dx = round((原始 x - 重建 prev_x) * 8)
    // 这样解码端 prev += dx/8 后与编码端完全一致，往返字节稳定。
    let mut prev = (anchor.x, anchor.y);
    for p in &stroke.points[1..] {
        let dx = checked_delta((p.x - prev.0) * 8.0)?;
        let dy = checked_delta((p.y - prev.1) * 8.0)?;
        out.write_i16::<LittleEndian>(dx)?;
        out.write_i16::<LittleEndian>(dy)?;
        out.write_u16::<LittleEndian>(quant_pressure(p.pressure))?;
        prev = (prev.0 + dx as f32 / 8.0, prev.1 + dy as f32 / 8.0);
    }
    Ok(out)
}

fn decode_stroke(payload: &[u8]) -> Result<Stroke> {
    let mut cur = payload;
    let color = cur.read_u32::<LittleEndian>()?;
    let base_width = cur.read_f32::<LittleEndian>()?;
    let n = cur.read_u32::<LittleEndian>()? as usize;
    if n == 0 {
        return Err(DrnError::EmptyStroke);
    }
    if n > MAX_POINTS {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "point_count 过大").into());
    }
    let rest_bytes = n
        .checked_sub(1)
        .and_then(|m| m.checked_mul(6))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "point_count 溢出"))?;
    // 12B 前导（color + base_width + point_count）+ 12B anchor + 后续点
    let need = 24usize.checked_add(rest_bytes).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "payload 长度溢出")
    })?;
    if payload.len() < need {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Stroke payload 短于 point_count 所需长度",
        )
        .into());
    }

    let ax = cur.read_f32::<LittleEndian>()?;
    let ay = cur.read_f32::<LittleEndian>()?;
    let ap = dequant_pressure(cur.read_u16::<LittleEndian>()?);
    let _pad = cur.read_u16::<LittleEndian>()?;

    let mut points = Vec::with_capacity(n);
    points.push(Point {
        x: ax,
        y: ay,
        pressure: ap,
    });
    let mut x = ax;
    let mut y = ay;
    for _ in 1..n {
        let dx = cur.read_i16::<LittleEndian>()?;
        let dy = cur.read_i16::<LittleEndian>()?;
        let pressure = dequant_pressure(cur.read_u16::<LittleEndian>()?);
        x += dx as f32 / 8.0;
        y += dy as f32 / 8.0;
        points.push(Point { x, y, pressure });
    }
    Ok(Stroke {
        color,
        base_width,
        points,
    })
}

fn encode_text(text: &Text) -> Result<Vec<u8>> {
    let content = text.content.as_bytes();
    let mut out = Vec::with_capacity(20 + content.len());
    out.write_f32::<LittleEndian>(text.x)?;
    out.write_f32::<LittleEndian>(text.y)?;
    out.write_f32::<LittleEndian>(text.font_size)?;
    out.write_u32::<LittleEndian>(text.color)?;
    out.write_u32::<LittleEndian>(content.len() as u32)?;
    out.extend_from_slice(content);
    Ok(out)
}

fn decode_text(payload: &[u8], bold: bool) -> Result<Text> {
    let mut cur = payload;
    let x = cur.read_f32::<LittleEndian>()?;
    let y = cur.read_f32::<LittleEndian>()?;
    let font_size = cur.read_f32::<LittleEndian>()?;
    let color = cur.read_u32::<LittleEndian>()?;
    let len = cur.read_u32::<LittleEndian>()? as usize;
    if cur.len() < len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Text payload 短于 content_len",
        )
        .into());
    }
    let content = String::from_utf8(cur[..len].to_vec())?;
    Ok(Text {
        x,
        y,
        font_size,
        color,
        content,
        bold,
    })
}

fn encode_image(image: &Image) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(28 + image.data.len());
    out.write_f32::<LittleEndian>(image.x)?;
    out.write_f32::<LittleEndian>(image.y)?;
    out.write_f32::<LittleEndian>(image.width)?;
    out.write_f32::<LittleEndian>(image.height)?;
    out.write_u8(image.format as u8)?;
    out.write_all(&[0u8; 3])?; // pad[3]
    out.write_u32::<LittleEndian>(image.data.len() as u32)?;
    out.extend_from_slice(&image.data);
    Ok(out)
}

fn decode_image(payload: &[u8]) -> Result<Image> {
    let mut cur = payload;
    let x = cur.read_f32::<LittleEndian>()?;
    let y = cur.read_f32::<LittleEndian>()?;
    let width = cur.read_f32::<LittleEndian>()?;
    let height = cur.read_f32::<LittleEndian>()?;
    let format = ImageFormat::try_from(cur.read_u8()?)?;
    let mut pad = [0u8; 3];
    cur.read_exact(&mut pad)?;
    let len = cur.read_u32::<LittleEndian>()? as usize;
    if cur.len() < len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Image payload 短于 data_len",
        )
        .into());
    }
    Ok(Image {
        x,
        y,
        width,
        height,
        rotation: 0.0, // 由 Element Header reserved 覆盖，见 read_drn
        format,
        data: cur[..len].to_vec(),
    })
}

fn encode_frame(frame: &Frame) -> Result<Vec<u8>> {
    let title = frame.title.as_bytes();
    let mut out = Vec::with_capacity(24 + title.len() + frame.children.len() * 8);
    out.write_f32::<LittleEndian>(frame.x)?;
    out.write_f32::<LittleEndian>(frame.y)?;
    out.write_f32::<LittleEndian>(frame.width)?;
    out.write_f32::<LittleEndian>(frame.height)?;
    out.write_u32::<LittleEndian>(title.len() as u32)?;
    out.extend_from_slice(title);
    out.write_u32::<LittleEndian>(frame.children.len() as u32)?;
    for id in &frame.children {
        out.write_u64::<LittleEndian>(*id)?;
    }
    // v1 扩展：末尾 1 字节标志（bit0 = collapsed）。旧解析器忽略尾部多余字节。
    out.write_u8(if frame.collapsed { 0x01 } else { 0x00 })?;
    Ok(out)
}

fn decode_frame(payload: &[u8]) -> Result<Frame> {
    let mut cur = payload;
    let x = cur.read_f32::<LittleEndian>()?;
    let y = cur.read_f32::<LittleEndian>()?;
    let width = cur.read_f32::<LittleEndian>()?;
    let height = cur.read_f32::<LittleEndian>()?;
    let title_len = cur.read_u32::<LittleEndian>()? as usize;
    if cur.len() < title_len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Frame payload 短于 title_len",
        )
        .into());
    }
    let title = String::from_utf8(cur[..title_len].to_vec())?;
    cur = &cur[title_len..];
    let child_count = cur.read_u32::<LittleEndian>()? as usize;
    let needed = child_count
        .checked_mul(8)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "child_count 溢出"))?;
    if cur.len() < needed {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Frame payload 短于 children",
        )
        .into());
    }
    let mut children = Vec::new();
    for _ in 0..child_count {
        children.push(cur.read_u64::<LittleEndian>()?);
    }
    // 末尾可选标志字节：旧文件没有这一字节，视为未折叠。
    let collapsed = !cur.is_empty() && cur[0] & 0x01 != 0;
    Ok(Frame {
        x,
        y,
        width,
        height,
        title,
        children,
        collapsed,
    })
}

fn encode_payload(kind: &ElementKind, compressed: bool) -> Result<Vec<u8>> {
    let raw = match kind {
        ElementKind::Stroke(s) => encode_stroke(s)?,
        ElementKind::Text(t) => encode_text(t)?,
        ElementKind::Image(i) => encode_image(i)?,
        ElementKind::Frame(f) => encode_frame(f)?,
    };
    if !compressed {
        return Ok(raw);
    }
    let encoded = zstd::encode_all(raw.as_slice(), 3)?;
    let mut out = Vec::with_capacity(4 + encoded.len());
    out.write_u32::<LittleEndian>(raw.len() as u32)?; // raw_len 计入 length
    out.extend_from_slice(&encoded);
    Ok(out)
}

fn decode_payload(
    payload: &[u8],
    kind: ElementType,
    compressed: bool,
    bold: bool,
) -> Result<ElementKind> {
    let raw = if compressed {
        if payload.len() < 4 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "压缩 payload 缺少 raw_len",
            )
            .into());
        }
        let raw_len = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
        let decoded = zstd::decode_all(&payload[4..])?;
        if decoded.len() != raw_len {
            return Err(DrnError::CompressedLengthMismatch {
                expected: raw_len,
                actual: decoded.len(),
            });
        }
        decoded
    } else {
        payload.to_vec()
    };

    match kind {
        ElementType::Stroke => Ok(ElementKind::Stroke(decode_stroke(&raw)?)),
        ElementType::Text => Ok(ElementKind::Text(decode_text(&raw, bold)?)),
        ElementType::Image => Ok(ElementKind::Image(decode_image(&raw)?)),
        ElementType::Frame => Ok(ElementKind::Frame(decode_frame(&raw)?)),
    }
}

// ---------------------------------------------------------------------------
// 顶层读写
// ---------------------------------------------------------------------------

/// 写入 `.drn`。CRC 覆盖 magic 之后的全部字节，magic 本身不参与校验。
/// 元素编码缓存的最小单元：Header 可变字段 + 已编码 payload。
#[derive(Debug, Clone, PartialEq)]
pub struct EncodedElement {
    pub element_type: u8,
    pub flags: u8,
    /// Header offset 2 的 reserved u16；v1 借给 Image 存量化旋转角。
    pub header_reserved: u16,
    pub id: u64,
    pub z: i32,
    pub payload: Vec<u8>,
}

/// Element Header reserved u16 借存旋转角：0.01° 量化，范围 ±180°。
pub fn quantize_rotation(degrees: f32) -> u16 {
    let q = (degrees * 100.0).round().clamp(-18000.0, 18000.0) as i16;
    q as u16
}

pub fn dequantize_rotation(reserved: u16) -> f32 {
    (reserved as i16) as f32 / 100.0
}

pub fn encode_element(element: &Element) -> Result<EncodedElement> {
    let payload = encode_payload(&element.kind, element.compressed)?;
    let length = u32::try_from(payload.len()).map_err(|_| {
        DrnError::PayloadTooLarge(payload.len().min(u32::MAX as usize) as u32)
    })?;
    if length > MAX_PAYLOAD {
        return Err(DrnError::PayloadTooLarge(length));
    }
    let mut flags = if element.compressed {
        FLAG_PAYLOAD_COMPRESSED
    } else {
        0
    };
    if matches!(&element.kind, ElementKind::Text(text) if text.bold) {
        flags |= FLAG_TEXT_BOLD;
    }
    let header_reserved = match &element.kind {
        ElementKind::Image(image) => quantize_rotation(image.rotation),
        _ => 0,
    };
    Ok(EncodedElement {
        element_type: element.element_type().as_u8(),
        flags,
        header_reserved,
        id: element.id,
        z: element.z,
        payload,
    })
}

/// 元素所属 tile 列表；跨 tile 元素会落到多个 tile。
pub fn element_tiles(element: &Element) -> Vec<(i32, i32)> {
    let Some((min_x, min_y, max_x, max_y)) = element_bounds(element) else {
        return Vec::new();
    };
    if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
        return Vec::new();
    }
    let (x0, y0) = (
        (min_x / TILE_SIZE as f32).floor() as i32,
        (min_y / TILE_SIZE as f32).floor() as i32,
    );
    let (x1, y1) = (
        (max_x / TILE_SIZE as f32).floor() as i32,
        (max_y / TILE_SIZE as f32).floor() as i32,
    );
    let mut out = Vec::new();
    for x in x0..=x1 {
        for y in y0..=y1 {
            out.push((x, y));
        }
    }
    out
}

/// 使用预编码元素写文件；索引可覆盖 `file.index`（增量保存时按脏 tile 重建）。
pub fn write_drn_encoded<W: Write>(
    w: &mut W,
    file: &DrnFile,
    encoded: &[EncodedElement],
    index: Option<&[TileEntry]>,
) -> Result<()> {
    w.write_all(MAGIC)?;
    let mut cw = CrcWriter::new(w);
    cw.write_u16::<LittleEndian>(VERSION)?;
    let mut file_flags = 0u16;
    if index.is_some() {
        file_flags |= FLAG_HAS_INDEX;
    }
    if !file.bookmarks.is_empty() {
        file_flags |= FLAG_HAS_BOOKMARKS;
    }
    cw.write_u16::<LittleEndian>(file_flags)?;
    cw.write_u32::<LittleEndian>(0)?;
    cw.write_u32::<LittleEndian>(encoded.len() as u32)?;
    for block in encoded {
        cw.write_u8(block.element_type)?;
        cw.write_u8(block.flags)?;
        cw.write_u16::<LittleEndian>(block.header_reserved)?;
        cw.write_u64::<LittleEndian>(block.id)?;
        cw.write_i32::<LittleEndian>(block.z)?;
        cw.write_u32::<LittleEndian>(block.payload.len() as u32)?;
        cw.write_all(&block.payload)?;
    }
    if let Some(entries) = index {
        cw.write_all(INDEX_MAGIC)?;
        cw.write_u32::<LittleEndian>(entries.len() as u32)?;
        for entry in entries {
            cw.write_i32::<LittleEndian>(entry.tile_x)?;
            cw.write_i32::<LittleEndian>(entry.tile_y)?;
            cw.write_u32::<LittleEndian>(entry.ids.len() as u32)?;
            for id in &entry.ids {
                cw.write_u64::<LittleEndian>(*id)?;
            }
        }
    }

    if !file.bookmarks.is_empty() {
        cw.write_all(BOOKMARK_MAGIC)?;
        cw.write_u32::<LittleEndian>(file.bookmarks.len() as u32)?;
        for bookmark in &file.bookmarks {
            let title = bookmark.title.as_bytes();
            cw.write_u16::<LittleEndian>(title.len() as u16)?;
            cw.write_all(title)?;
            cw.write_f32::<LittleEndian>(bookmark.x)?;
            cw.write_f32::<LittleEndian>(bookmark.y)?;
        }
    }
    cw.finish()?;
    Ok(())
}

pub fn write_drn<W: Write>(w: &mut W, file: &DrnFile) -> Result<()> {
    let encoded: Vec<EncodedElement> = file
        .elements
        .iter()
        .map(encode_element)
        .collect::<Result<_>>()?;
    write_drn_encoded(w, file, &encoded, file.index.as_deref())
}

/// 读取 `.drn`。流式解析，不要求底层 reader 可 Seek。
pub fn read_drn<R: Read>(r: &mut R) -> Result<DrnFile> {
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)?;
    if magic != *MAGIC {
        return Err(DrnError::BadMagic);
    }

    let mut cr = CrcReader::new(r);
    let version = cr.read_u16::<LittleEndian>()?;
    if version != VERSION {
        return Err(DrnError::UnsupportedVersion(version));
    }
    let flags = cr.read_u16::<LittleEndian>()?;
    let _reserved = cr.read_u32::<LittleEndian>()?;
    let count = cr.read_u32::<LittleEndian>()?;

    // count 来自文件，不可信；不按它直接预分配，避免损坏文件触发巨量分配。
    let mut elements = Vec::new();
    for _ in 0..count {
        let type_byte = cr.read_u8()?;
        let kind_type = ElementType::try_from(type_byte)?;
        let element_flags = cr.read_u8()?;
        let element_reserved = cr.read_u16::<LittleEndian>()?;
        let id = cr.read_u64::<LittleEndian>()?;
        let z = cr.read_i32::<LittleEndian>()?;
        let length = cr.read_u32::<LittleEndian>()?;
        if length > MAX_PAYLOAD {
            return Err(DrnError::PayloadTooLarge(length));
        }
        let mut payload = vec![0u8; length as usize];
        cr.read_exact(&mut payload)?;

        let compressed = element_flags & FLAG_PAYLOAD_COMPRESSED != 0;
        let bold = element_flags & FLAG_TEXT_BOLD != 0;
        let mut kind = decode_payload(&payload, kind_type, compressed, bold)?;
        if let ElementKind::Image(image) = &mut kind {
            image.rotation = dequantize_rotation(element_reserved);
        }
        elements.push(Element {
            id,
            z,
            compressed,
            kind,
        });
    }

    let index = if flags & FLAG_HAS_INDEX != 0 {
        let mut index_magic = [0u8; 4];
        cr.read_exact(&mut index_magic)?;
        if index_magic != *INDEX_MAGIC {
            return Err(DrnError::BadIndexMagic);
        }
        let tile_count = cr.read_u32::<LittleEndian>()?;
        let mut entries = Vec::new();
        for _ in 0..tile_count {
            let tile_x = cr.read_i32::<LittleEndian>()?;
            let tile_y = cr.read_i32::<LittleEndian>()?;
            let id_count = cr.read_u32::<LittleEndian>()?;
            let mut ids = Vec::new();
            for _ in 0..id_count {
                ids.push(cr.read_u64::<LittleEndian>()?);
            }
            entries.push(TileEntry {
                tile_x,
                tile_y,
                ids,
            });
        }
        Some(entries)
    } else {
        None
    };

    let bookmarks = if flags & FLAG_HAS_BOOKMARKS != 0 {
        let mut bookmark_magic = [0u8; 4];
        cr.read_exact(&mut bookmark_magic)?;
        if bookmark_magic != *BOOKMARK_MAGIC {
            return Err(DrnError::BadBookmarkMagic);
        }
        let count = cr.read_u32::<LittleEndian>()?;
        let mut list = Vec::with_capacity((count as usize).min(4096));
        for _ in 0..count {
            let title_len = cr.read_u16::<LittleEndian>()? as usize;
            let mut title = vec![0u8; title_len];
            cr.read_exact(&mut title)?;
            let title = String::from_utf8(title)?;
            let x = cr.read_f32::<LittleEndian>()?;
            let y = cr.read_f32::<LittleEndian>()?;
            list.push(Bookmark { title, x, y });
        }
        list
    } else {
        Vec::new()
    };

    let expected = cr.read_tail_and_expected_crc()?;
    cr.compare(expected)?;

    Ok(DrnFile {
        flags: flags & (FLAG_HAS_INDEX | FLAG_HAS_BOOKMARKS),
        elements,
        index,
        bookmarks,
    })
}

fn element_bounds(element: &Element) -> Option<(f32, f32, f32, f32)> {
    match &element.kind {
        ElementKind::Stroke(stroke) => {
            let first = stroke.points.first()?;
            let mut bounds = (first.x, first.y, first.x, first.y);
            for p in &stroke.points {
                bounds.0 = bounds.0.min(p.x);
                bounds.1 = bounds.1.min(p.y);
                bounds.2 = bounds.2.max(p.x);
                bounds.3 = bounds.3.max(p.y);
            }
            Some(bounds)
        }
        ElementKind::Text(text) => Some((text.x, text.y, text.x, text.y)),
        ElementKind::Image(image) => {
            // 旋转后的保守包围盒（外接圆），保证索引和导出不裁掉边角。
            let cx = image.x + image.width / 2.0;
            let cy = image.y + image.height / 2.0;
            let r = (image.width * image.width + image.height * image.height).sqrt() / 2.0;
            Some((cx - r, cy - r, cx + r, cy + r))
        }
        ElementKind::Frame(frame) => Some((
            frame.x,
            frame.y,
            frame.x + frame.width,
            frame.y + frame.height,
        )),
    }
}

/// 折叠区域：所有标记为 collapsed 的 Frame 的世界矩形。
/// 元素中心落在任一区域内即视为被收起（渲染与命中都跳过）。
pub fn collapsed_regions(file: &DrnFile) -> Vec<(f32, f32, f32, f32)> {
    file.elements
        .iter()
        .filter_map(|element| match &element.kind {
            ElementKind::Frame(frame) if frame.collapsed => {
                Some((frame.x, frame.y, frame.x + frame.width, frame.y + frame.height))
            }
            _ => None,
        })
        .collect()
}

/// 元素中心是否落在折叠区域内。
/// 折叠的 Frame 自身不算被隐藏（它要留着边框/芯片让用户能展开）。
pub fn element_hidden(element: &Element, regions: &[(f32, f32, f32, f32)]) -> bool {
    if regions.is_empty() {
        return false;
    }
    if matches!(&element.kind, ElementKind::Frame(frame) if frame.collapsed) {
        return false;
    }
    let Some((min_x, min_y, max_x, max_y)) = element_bounds(element) else {
        return false;
    };
    let cx = (min_x + max_x) / 2.0;
    let cy = (min_y + max_y) / 2.0;
    regions
        .iter()
        .any(|(x0, y0, x1, y1)| cx >= *x0 && cx <= *x1 && cy >= *y0 && cy <= *y1)
}

/// 文档中全部元素的世界坐标包围盒，供整画布分块导出使用。
pub fn document_bounds(file: &DrnFile) -> Option<(f32, f32, f32, f32)> {
    let mut bounds: Option<(f32, f32, f32, f32)> = None;
    for element in &file.elements {
        let Some((min_x, min_y, max_x, max_y)) = element_bounds(element) else {
            continue;
        };
        if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
            continue;
        }
        bounds = Some(match bounds {
            None => (min_x, min_y, max_x, max_y),
            Some((x0, y0, x1, y1)) => (x0.min(min_x), y0.min(min_y), x1.max(max_x), y1.max(max_y)),
        });
    }
    bounds
}

/// §5.6 / §8：按 1024 世界像素 tile 为元素建索引，坐标越界元素忽略。
pub fn build_index(file: &DrnFile) -> Vec<TileEntry> {
    let mut tiles: HashMap<(i32, i32), Vec<u64>> = HashMap::new();
    for element in &file.elements {
        for tile in element_tiles(element) {
            tiles.entry(tile).or_default().push(element.id);
        }
    }
    let mut entries: Vec<TileEntry> = tiles
        .into_iter()
        .map(|((tile_x, tile_y), mut ids)| {
            ids.sort_unstable();
            TileEntry { tile_x, tile_y, ids }
        })
        .collect();
    entries.sort_by_key(|e| (e.tile_x, e.tile_y));
    entries
}

pub fn to_bytes(file: &DrnFile) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    // §8：元素超过 5000 且未显式提供索引时自动建索引。
    if file.elements.len() > 5000 && file.index.is_none() {
        let mut indexed = file.clone();
        indexed.index = Some(build_index(file));
        write_drn(&mut out, &indexed)?;
    } else {
        write_drn(&mut out, file)?;
    }
    Ok(out)
}

pub fn from_bytes(bytes: &[u8]) -> Result<DrnFile> {
    let mut cur = bytes;
    read_drn(&mut cur)
}
