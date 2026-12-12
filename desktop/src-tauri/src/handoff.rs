//! 展台拍照交接导入（追加模块，不改动既有 drn 逻辑）。
//!
//! 从共享目录 `%LOCALAPPDATA%/drafftink-handoff`（Windows）或
//! `~/.local/share/drafftink-handoff`（Linux）扫描未消费的 manifest，
//! 校验 sha256 / 大小 / 文件名安全，返回给前端插入 `.drn`。
//!
//! 契约真源在 drafftink-contracts/src/capture.rs；本 crate 按 wire 格式手写等价结构，
//! 避免跨许可证链接。

use std::path::PathBuf;

use serde::Deserialize;

const HANDOFF_VERSION: u32 = 1;
const HANDOFF_DIR: &str = "drafftink-handoff";
const MAX_HANDOFF_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CaptureSource {
    DocCamera,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct CaptureRef {
    version: u32,
    handoff_id: String,
    #[allow(dead_code)]
    source: CaptureSource,
    mime: String,
    width: u32,
    height: u32,
    bytes: usize,
    sha256_hex: String,
    image_file: String,
    #[allow(dead_code)]
    captured_at: String,
}

/// 前端插入画布所需的数据（不暴露路径给 WebView）。
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingCapture {
    pub handoff_id: String,
    pub width: u32,
    pub height: u32,
    /// 与 .drn Image payload 一致：0=PNG 1=JPEG 2=WEBP
    pub format: u8,
    pub data: Vec<u8>,
}

fn shared_handoff_dir() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or_else(|| "LOCALAPPDATA 未设置".to_owned())?;
    #[cfg(target_os = "linux")]
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join(".local/share"))
        .ok_or_else(|| "HOME 未设置".to_owned())?;
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let base = std::env::temp_dir();
    Ok(base.join(HANDOFF_DIR))
}

fn safe_file_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name != "."
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

/// 取走一个未消费的 handoff 包；成功后写 `.done` 标记，避免重复插入。
pub fn take_pending_capture() -> Result<Option<PendingCapture>, String> {
    let dir = shared_handoff_dir()?;
    if !dir.exists() {
        return Ok(None);
    }
    let mut manifests: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map_err(|e| format!("读取 handoff 目录失败: {e}"))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension().and_then(|s| s.to_str()) == Some("json")
                && !p.with_extension("done").exists()
        })
        .collect();
    manifests.sort();
    let Some(manifest_path) = manifests.first() else {
        return Ok(None);
    };

    let raw = std::fs::read(manifest_path).map_err(|e| format!("读取 manifest 失败: {e}"))?;
    let manifest: CaptureRef =
        serde_json::from_slice(&raw).map_err(|_| "handoff manifest 格式错误".to_owned())?;

    if manifest.version != HANDOFF_VERSION {
        return Err(format!(
            "handoff 版本不受支持: {}（期望 {HANDOFF_VERSION}）",
            manifest.version
        ));
    }
    if manifest.handoff_id.is_empty()
        || !safe_file_name(&manifest.image_file)
        || manifest.width == 0
        || manifest.height == 0
        || manifest.bytes == 0
        || manifest.bytes > MAX_HANDOFF_BYTES
    {
        return Err("handoff manifest 字段非法".to_owned());
    }
    let format = match manifest.mime.as_str() {
        "image/png" => 0u8,
        "image/jpeg" => 1u8,
        "image/webp" => 2u8,
        _ => return Err(format!("handoff mime 不支持: {}", manifest.mime)),
    };

    let image_path = dir.join(&manifest.image_file);
    let data = std::fs::read(&image_path).map_err(|e| format!("读取 handoff 图片失败: {e}"))?;
    if data.len() != manifest.bytes {
        return Err("handoff 图片大小与 manifest 不符".to_owned());
    }
    if sha256_hex(&data) != manifest.sha256_hex {
        return Err("handoff 图片 sha256 校验失败".to_owned());
    }

    let done = manifest_path.with_extension("done");
    std::fs::write(&done, b"ok").map_err(|e| format!("写消费标记失败: {e}"))?;

    Ok(Some(PendingCapture {
        handoff_id: manifest.handoff_id,
        width: manifest.width,
        height: manifest.height,
        format,
        data,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_file_name_rejects_paths() {
        assert!(safe_file_name("snap.jpg"));
        assert!(!safe_file_name("../snap.jpg"));
        assert!(!safe_file_name("a\\b.jpg"));
    }

    #[test]
    fn sha256_is_stable() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
