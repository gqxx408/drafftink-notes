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
use std::io::{self, Read, Write};

pub const MAGIC: &[u8; 4] = b"DRN\0";
pub const VERSION: u16 = 1;
pub const INDEX_MAGIC: &[u8; 4] = b"IDX\0";
pub const FILE_HEADER_LEN: usize = 16;
pub const ELEMENT_HEADER_LEN: usize = 20;
pub const TILE_SIZE: i32 = 1024;

/// flags.bit0：存在 Index Block。bit1（数据区整体 zstd）在 v1 保留、不启用。
pub const FLAG_HAS_INDEX: u16 = 1 << 0;
pub const FLAG_PAYLOAD_COMPRESSED: u8 = 1 << 0;
/// Element flags.bit1：Text 加粗。payload 布局不变，旧解析器可安全忽略。
pub const FLAG_TEXT_BOLD: u8 = 1 << 1;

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

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DrnFile {
    pub flags: u16,
    pub elements: Vec<Element>,
    pub index: Option<Vec<TileEntry>>,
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
    Ok(Frame {
        x,
        y,
        width,
        height,
        title,
        children,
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
pub fn write_drn<W: Write>(w: &mut W, file: &DrnFile) -> Result<()> {
    w.write_all(MAGIC)?;

    let mut cw = CrcWriter::new(w);
    cw.write_u16::<LittleEndian>(VERSION)?;
    // v1 中 file.flags 的 bit0 由 index 是否存在决定；其余位保留不启用。
    let flags = if file.index.is_some() {
        FLAG_HAS_INDEX
    } else {
        0
    };
    cw.write_u16::<LittleEndian>(flags)?;
    cw.write_u32::<LittleEndian>(0)?; // reserved
    cw.write_u32::<LittleEndian>(file.elements.len() as u32)?;

    for element in &file.elements {
        let payload = encode_payload(&element.kind, element.compressed)?;
        let length = u32::try_from(payload.len()).map_err(|_| {
            DrnError::PayloadTooLarge(payload.len().min(u32::MAX as usize) as u32)
        })?;
        if length > MAX_PAYLOAD {
            return Err(DrnError::PayloadTooLarge(length));
        }

        cw.write_u8(element.element_type().as_u8())?;
        let mut element_flags = if element.compressed {
            FLAG_PAYLOAD_COMPRESSED
        } else {
            0
        };
        if matches!(&element.kind, ElementKind::Text(text) if text.bold) {
            element_flags |= FLAG_TEXT_BOLD;
        }
        cw.write_u8(element_flags)?;
        cw.write_u16::<LittleEndian>(0)?; // reserved
        cw.write_u64::<LittleEndian>(element.id)?;
        cw.write_i32::<LittleEndian>(element.z)?;
        cw.write_u32::<LittleEndian>(length)?;
        cw.write_all(&payload)?;
    }

    if let Some(entries) = &file.index {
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

    cw.finish()?; // 追加 CRC32
    Ok(())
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
        let _element_reserved = cr.read_u16::<LittleEndian>()?;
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
        let kind = decode_payload(&payload, kind_type, compressed, bold)?;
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

    let expected = cr.read_tail_and_expected_crc()?;
    cr.compare(expected)?;

    Ok(DrnFile {
        flags: flags & FLAG_HAS_INDEX,
        elements,
        index,
    })
}

pub fn to_bytes(file: &DrnFile) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    write_drn(&mut out, file)?;
    Ok(out)
}

pub fn from_bytes(bytes: &[u8]) -> Result<DrnFile> {
    let mut cur = bytes;
    read_drn(&mut cur)
}
