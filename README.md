# DRN — 无限画布笔记

DRN 是一个面向教学场景的无限画布笔记应用：笔迹、文字、图片和 Frame 分组都落在同一块可平移、可缩放的画布上，并保存为单一 `.drn` 文件。桌面端基于 Tauri 2 + Vue 3，核心能力在 Rust 中实现；Android 原生壳通过 JNI 直接调用同一套 Rust core。

> 设计基线见工作区上级目录的 `drn_无限画布笔记设计文档v0.3.md`，里程碑为 M0–M7。

## 当前状态

| 平台 | 状态 | CI 产物 |
| --- | --- | --- |
| Windows | 可用 | MSI + NSIS 安装包 |
| Linux | 可用 | DEB + RPM 安装包 |
| macOS | 可用 | DMG 安装包 |
| Android | 可用 | arm64-v8a 未签名 release APK |
| iOS / Metal | 未实现 | 需要 macOS/Xcode 环境，当前不在 CI 矩阵中 |
| HarmonyOS | 未实现 | 规划中 |

桌面端是 Tauri 2 + Vue 3；Android 是 Kotlin 原生壳 + JNI，直接复用 Rust core。

## 功能

- **书写与排版**：手写笔迹（压感）、打字文本、颜色/字号/笔宽、撤销重做。
- **图片**：拖入图片后可直接批注；图片支持自由拖拽、角点缩放、圆点旋转。
- **Frame 分组**：框选区域、双击聚焦、折叠/展开；折叠后内部元素不渲染、不参与命中。
- **导航**：右下角小地图（笔迹热力 + 块轮廓 + 视口框）、书签锚点一键跳转、Frame 折叠收起分支。
- **渲染**：wgpu 绘制笔迹/图片/Frame，DOM 覆盖层只画文字与交互控件；视口裁剪与索引。
- **存储**：单一 `.drn` v1 文件，带 Index Block、CRC32、脏 tile 增量保存。
- **导出**：区域 PNG、PDF、整画布分块 PDF。
- **导入**：支持 `drafftink://notes/import?ticket=...` 深链与共享目录 handoff 包校验导入。
- **自动保存**：默认 30 秒，可在库栏调整。

## 架构

```text
drn/
├── crates/drn_core/        # Rust core：格式、笔迹引擎、wgpu 渲染、C ABI、JNI
│   ├── src/format.rs       # .drn v1 读写、Index/Bookmark Block、Tile
│   ├── src/stroke.rs       # One Euro 平滑 + 变宽三角带几何
│   ├── src/render.rs       # Renderer、图片/Frame/视口裁剪
│   ├── src/ffi.rs          # 稳定 C ABI（错误码 0–6）
│   └── src/jni_bridge.rs   # Android JNI 导出
├── desktop/
│   ├── src-tauri/          # Tauri 2 壳、命令、文件/导出/深链
│   └── src/                # Vue 3 界面与画布交互
├── android/                # Kotlin 原生壳、Gradle、JNI 库输出目录
└── scripts/build-android.sh# cargo ndk + Gradle 构建入口
```

`.drn` v1 不升版本扩展：

- Text 加粗：`Element flags.bit1`
- Image 旋转：`Element Header reserved u16`，0.01° 量化（`±180°`）
- Frame：`type = 4`，折叠标志存于 payload 末尾可选字节
- Bookmark：文件 flags.bit2 + `BMK\0` 可选块

## 快速开始

前置条件：

- Rust stable
- Node.js 20+ 与 npm
- 桌面：Tauri 2 需要的平台 WebView/工具链
- Android：JDK 21、Android SDK 34、NDK `25.1.8937393`、`cargo-ndk`

桌面开发：

```bash
cd desktop
npm ci
npm run dev
# 另开终端启动 Tauri
npm run tauri dev
```

桌面 release 构建：

```bash
cd desktop && npm ci && npm run build && cd ..
cargo build --release -p drn-desktop --bin drn-desktop
```

Android release so + APK：

```bash
cargo install cargo-ndk --locked
bash scripts/build-android.sh
```

脚本会先用 `cargo ndk --release` 生成 `arm64-v8a/libdrn_core.so`，再用 Gradle 打包。CI 使用 `assembleRelease`，产物为未签名 APK；本地 release 签名需配置 `android/keystore.properties`（PKCS12 keystore 的 `keyPassword` 必须等于 `storePassword`）。

## 验证约定

**所有编译、测试和静态检查一律使用 release 配置；debug 结果不作为验收依据。**

```bash
cargo test --release --workspace --all-targets
cargo clippy --release --workspace --all-targets -- -D warnings
cd desktop && npm ci && npm run build && cd ..
cargo build --release -p drn-desktop --bin drn-desktop
bash scripts/build-android.sh
```

GitHub Actions 配置在 `.github/workflows/ci.yml`，平台矩阵为：

- `core`：Windows runner 跑 Rust release 测试与 clippy。
- `desktop/windows`：MSI + NSIS。
- `desktop/linux-deb-rpm`：Ubuntu 24.04 上构建 DEB + RPM。
- `desktop/macos`：DMG。
- `android`：Ubuntu runner 上构建 `libdrn_core.so`（release）与未签名 release APK。

各平台产物通过 Actions artifacts 上传。

## 目录约定

- Rust 类型与标识符用英文，注释优先中文。
- 跨语言 DTO 变更必须同步 core、Tauri/JNI、前端/Kotlin。
- C ABI 错误码稳定：0 OK，1 句柄，2 格式，3 IO，4 GPU，5 未知类型，6 panic；错误信息不得包含密钥。
- `.drn` v1 不升版本扩展，旧解析器必须能安全忽略新增字段/块。

## 已知限制

- 尚未实现独立背景层/前景层锁定；图片目前是自由对象，不是固定背景锚点。
- Android 当前只构建 arm64-v8a。
- iOS/Metal 尚未实现。

## License

AGPL-3.0-or-later，详见 `LICENSE`。
