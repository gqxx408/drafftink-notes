//! 对应设计文档 §5.7「必须从第一天就有的测试用例」1~8，另加若干边界用例。

use crc32fast::Hasher;
use drn_core::{
    from_bytes, to_bytes, DrnError, DrnFile, Element, ElementKind, Frame, Image, ImageFormat, Point,
    Stroke, Text, TileEntry, FLAG_HAS_INDEX, FILE_HEADER_LEN,
};
use std::io::ErrorKind;
use std::time::Instant;

/// 生成恰好能被 u16 量化表示的压力值，便于断言结构体完全相等。
fn q(code: u16) -> f32 {
    code as f32 / 65535.0
}

fn stroke(id: u64, z: i32, compressed: bool, points: Vec<Point>) -> Element {
    Element {
        id,
        z,
        compressed,
        kind: ElementKind::Stroke(Stroke {
            color: 0xff22_33dd,
            base_width: 3.5,
            points,
        }),
    }
}

fn mixed_file() -> DrnFile {
    DrnFile {
        flags: 0,
        elements: vec![
            stroke(
                1,
                0,
                false,
                vec![
                    Point { x: 0.125, y: -1.5, pressure: 0.0 },
                    Point { x: 0.25, y: -1.375, pressure: q(32768) },
                    Point { x: 0.5, y: -1.0, pressure: 1.0 },
                ],
            ),
            Element {
                id: 2,
                z: 1,
                compressed: false,
                kind: ElementKind::Text(Text {
                    x: 12.0,
                    y: -4.0,
                    font_size: 18.0,
                    color: 0xff00_0000,
                    content: "HELLO DRN".to_string(),
                    bold: true,
                }),
            },
            Element {
                id: 3,
                z: 2,
                compressed: false,
                kind: ElementKind::Image(Image {
                    x: 100.0,
                    y: 200.0,
                    width: 64.0,
                    height: 48.0,
                    format: ImageFormat::Png,
                    data: vec![0x89, b'P', b'N', b'G', 0, 1, 2, 3, 4, 5],
                }),
            },
        ],
        index: None,
    }
}

/// 篡改字节后重算 CRC，用于验证错误来自「解析逻辑」而非 CRC。
fn recompute_crc(bytes: &mut [u8]) {
    let n = bytes.len();
    let mut hasher = Hasher::new();
    hasher.update(&bytes[4..n - 4]);
    let crc = hasher.finalize().to_le_bytes();
    bytes[n - 4..].copy_from_slice(&crc);
}

// 1. 空文件（count=0）往返
#[test]
fn empty_file_roundtrip() {
    let file = DrnFile::default();
    let bytes = to_bytes(&file).unwrap();
    assert_eq!(bytes.len(), FILE_HEADER_LEN + 4); // header + CRC
    assert_eq!(&bytes[..4], b"DRN\0");
    assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]), 1);
    let mut count_buf = [0u8; 4];
    count_buf.copy_from_slice(&bytes[12..16]);
    assert_eq!(u32::from_le_bytes(count_buf), 0);

    let decoded = from_bytes(&bytes).unwrap();
    assert_eq!(decoded, file);
}

// 2. 单元素 / 多元素混合往返字节级一致
#[test]
fn mixed_elements_roundtrip_is_byte_identical() {
    let file = mixed_file();
    let bytes = to_bytes(&file).unwrap();
    let decoded = from_bytes(&bytes).unwrap();
    assert_eq!(decoded, file);
    assert_eq!(to_bytes(&decoded).unwrap(), bytes);

    // 单元素
    let one = DrnFile {
        elements: vec![stroke(42, -1, false, vec![Point { x: 1.0, y: 2.0, pressure: q(16384) }])],
        ..DrnFile::default()
    };
    let one_bytes = to_bytes(&one).unwrap();
    assert_eq!(from_bytes(&one_bytes).unwrap(), one);
    assert_eq!(to_bytes(&from_bytes(&one_bytes).unwrap()).unwrap(), one_bytes);
}

// 3. 单点笔画、2 点笔画、跨 tile 的大坐标笔画
#[test]
fn stroke_point_counts_and_cross_tile_coordinates() {
    let file = DrnFile {
        elements: vec![
            stroke(1, 0, false, vec![Point { x: 1.0, y: 2.0, pressure: 0.5 }]),
            stroke(
                2,
                1,
                false,
                vec![
                    Point { x: -3.5, y: 4.25, pressure: 0.0 },
                    Point { x: -3.375, y: 4.375, pressure: 1.0 },
                ],
            ),
            stroke(
                3,
                2,
                false,
                vec![
                    Point { x: 3000.5, y: -2048.25, pressure: 0.75 },
                    Point { x: 3000.625, y: -2048.0, pressure: 0.75 },
                ],
            ),
        ],
        ..DrnFile::default()
    };
    let decoded = from_bytes(&to_bytes(&file).unwrap()).unwrap();

    match &decoded.elements[0].kind {
        ElementKind::Stroke(s) => assert_eq!(s.points.len(), 1),
        _ => panic!("类型错误"),
    }
    match &decoded.elements[1].kind {
        ElementKind::Stroke(s) => {
            assert_eq!(s.points.len(), 2);
            assert_eq!(s.points[0].x, -3.5);
            assert_eq!(s.points[1].x, -3.375);
        }
        _ => panic!("类型错误"),
    }
    match &decoded.elements[2].kind {
        ElementKind::Stroke(s) => {
            assert_eq!(s.points[0].x, 3000.5);
            assert_eq!(s.points[1].x, 3000.625);
            assert_eq!(s.points[1].y, -2048.0);
            assert!((s.points[0].pressure - 0.75).abs() < 1e-4);
        }
        _ => panic!("类型错误"),
    }
}

// 4. 压缩与非压缩两条路径均往返一致
#[test]
fn compressed_and_uncompressed_paths() {
    let points: Vec<Point> = (0..500)
        .map(|i| Point {
            x: i as f32 / 8.0,
            y: (i % 17) as f32 / 8.0,
            pressure: q(32768),
        })
        .collect();

    let raw_file = DrnFile {
        elements: vec![stroke(1, 0, false, points.clone())],
        ..DrnFile::default()
    };
    let zstd_file = DrnFile {
        elements: vec![stroke(1, 0, true, points)],
        ..DrnFile::default()
    };

    let raw_bytes = to_bytes(&raw_file).unwrap();
    let zstd_bytes = to_bytes(&zstd_file).unwrap();
    assert_eq!(from_bytes(&raw_bytes).unwrap(), raw_file);
    assert_eq!(from_bytes(&zstd_bytes).unwrap(), zstd_file);
    assert!(zstd_bytes.len() < raw_bytes.len(), "长笔画压缩后应更小");

    // 混合：同一文件里压缩 / 非压缩元素共存
    let mut mixed = mixed_file();
    mixed.elements[0] = stroke(10, 0, true, vec![Point { x: 0.0, y: 0.0, pressure: q(13107) }]);
    let bytes = to_bytes(&mixed).unwrap();
    assert_eq!(from_bytes(&bytes).unwrap(), mixed);
}

// 5. 篡改 1 字节 → CRC 校验失败
#[test]
fn tampered_byte_fails_crc() {
    let mut bytes = to_bytes(&mixed_file()).unwrap();
    let pos = bytes
        .windows(b"HELLO DRN".len())
        .position(|w| w == b"HELLO DRN")
        .expect("文件中应包含文本 payload");
    bytes[pos] = b'X'; // 仍是合法 UTF-8，解析能走到 CRC 比对

    match from_bytes(&bytes) {
        Err(DrnError::CrcMismatch { .. }) => {}
        other => panic!("期望 CRC 不匹配，实际 {:?}", other.map(|_| ())),
    }
}

// 6. 截断文件 → 明确的 UnexpectedEof，不 panic
#[test]
fn truncated_files_return_unexpected_eof() {
    let bytes = to_bytes(&mixed_file()).unwrap();
    for cut in [1usize, 8, FILE_HEADER_LEN + 3, bytes.len() - 1, bytes.len() - 4] {
        let truncated = &bytes[..cut];
        match from_bytes(truncated) {
            Err(DrnError::Io(e)) => {
                assert_eq!(e.kind(), ErrorKind::UnexpectedEof, "cut={cut}");
            }
            other => panic!("cut={cut} 期望 UnexpectedEof，实际 {:?}", other.map(|_| ())),
        }
    }
}

// 7. 未知 type → 可识别错误
#[test]
fn unknown_element_type_is_recognizable() {
    let mut bytes = to_bytes(&mixed_file()).unwrap();
    bytes[FILE_HEADER_LEN] = 99; // 第一个 Element Header 的 type
    recompute_crc(&mut bytes); // 排除 CRC 干扰，确认错误来自 type 解析

    match from_bytes(&bytes) {
        Err(DrnError::UnknownElementType(99)) => {}
        other => panic!("期望 UnknownElementType(99)，实际 {:?}", other.map(|_| ())),
    }
}

// 8. 含 / 不含 Index Block 都能读
#[test]
fn files_with_and_without_index_block() {
    let base = mixed_file();
    let no_index = to_bytes(&base).unwrap();

    let mut with_index = base.clone();
    with_index.flags = FLAG_HAS_INDEX; // v1：bit0 由 index 是否存在决定
    with_index.index = Some(vec![
        TileEntry { tile_x: 0, tile_y: 0, ids: vec![1, 2] },
        TileEntry { tile_x: 2, tile_y: -2, ids: vec![3] },
    ]);
    let with_index_bytes = to_bytes(&with_index).unwrap();

    assert_eq!(from_bytes(&no_index).unwrap(), base);
    let decoded = from_bytes(&with_index_bytes).unwrap();
    assert_eq!(decoded, with_index);
    assert_eq!(decoded.flags & FLAG_HAS_INDEX, FLAG_HAS_INDEX);
    assert_eq!(to_bytes(&decoded).unwrap(), with_index_bytes);
}

// M5：Frame 元素（§6.5）往返，含中文标题、子元素 id、压缩路径
#[test]
fn frame_element_roundtrip() {
    let mut file = mixed_file();
    file.elements.push(Element {
        id: 99,
        z: 10,
        compressed: false,
        kind: ElementKind::Frame(Frame {
            x: -100.5,
            y: 200.0,
            width: 800.0,
            height: 600.0,
            title: "第一组 · 课堂笔记".to_string(),
            children: vec![1, 2, 3, u64::MAX],
        }),
    });
    let bytes = to_bytes(&file).unwrap();
    let decoded = from_bytes(&bytes).unwrap();
    assert_eq!(decoded, file);
    assert_eq!(to_bytes(&decoded).unwrap(), bytes);

    // 压缩路径
    file.elements[3].compressed = true;
    let bytes = to_bytes(&file).unwrap();
    assert_eq!(from_bytes(&bytes).unwrap(), file);
}

// --- 附加边界用例 -----------------------------------------------------------

#[test]
fn bad_magic_and_version_are_reported() {
    let mut bytes = to_bytes(&DrnFile::default()).unwrap();
    bytes[0] = b'X';
    assert!(matches!(from_bytes(&bytes), Err(DrnError::BadMagic)));

    let mut bytes = to_bytes(&DrnFile::default()).unwrap();
    bytes[4] = 9; // version = 9
    recompute_crc(&mut bytes);
    assert!(matches!(from_bytes(&bytes), Err(DrnError::UnsupportedVersion(9))));
}

#[test]
fn zero_point_stroke_and_oversized_delta_are_rejected() {
    let zero = DrnFile {
        elements: vec![stroke(1, 0, false, vec![])],
        ..DrnFile::default()
    };
    assert!(matches!(to_bytes(&zero), Err(DrnError::EmptyStroke)));

    let too_far = DrnFile {
        elements: vec![stroke(
            1,
            0,
            false,
            vec![
                Point { x: 0.0, y: 0.0, pressure: 0.5 },
                Point { x: 5000.0, y: 0.0, pressure: 0.5 },
            ],
        )],
        ..DrnFile::default()
    };
    assert!(matches!(to_bytes(&too_far), Err(DrnError::DeltaOutOfRange(_))));
}

#[test]
fn hundred_thousand_points_roundtrip() {
    // 让压力与 y 都变化，避免数据过于规整导致压缩率虚高。
    let points: Vec<Point> = (0..100_000)
        .map(|i| Point {
            x: i as f32 / 8.0,
            y: ((i * 37) % 251) as f32 / 8.0,
            pressure: q((i % 65535) as u16),
        })
        .collect();
    let file = DrnFile {
        elements: vec![stroke(1, 0, true, points)],
        ..DrnFile::default()
    };

    let start = Instant::now();
    let bytes = to_bytes(&file).unwrap();
    let decoded = from_bytes(&bytes).unwrap();
    let elapsed = start.elapsed();
    println!(
        "10 万点往返：{elapsed:?}，文件 {} 字节",
        bytes.len()
    );

    match &decoded.elements[0].kind {
        ElementKind::Stroke(s) => {
            assert_eq!(s.points.len(), 100_000);
            assert_eq!(s.points[99_999].x, 12_499.875);
        }
        _ => panic!("类型错误"),
    }
    assert_eq!(to_bytes(&decoded).unwrap(), bytes);
}
