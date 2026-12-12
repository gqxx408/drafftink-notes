# 参与贡献

欢迎为 DRN 提交 bug 修复、平台适配和文档改进。为保持 Rust core、桌面壳和 Android 壳一致，请先读完这份清单再开 PR。

## 开发环境

- Rust stable；`rustfmt` 与 `clippy` 组件
- Node.js 20+ 与 npm
- 桌面：Tauri 2 对应平台的 WebView / 构建工具链
- Android：JDK 21、Android SDK 34、NDK `25.1.8937393`、`cargo-ndk`

首次准备 Android 环境：

```bash
rustup target add aarch64-linux-android
cargo install cargo-ndk --locked
```

## 分支与提交

- 从 `main` 切分支：`feat/xxx`、`fix/xxx`、`docs/xxx`、`ci/xxx`。
- 一个 PR 只做一件事；UI 改动请附截图或录屏。
- 提交信息用英文祈使句，例如 `Add Android minimap view`、`Fix CRC mismatch on bookmark block`。
- 不要提交 `target/`、`node_modules/`、`android/local.properties`、`keystore.properties`、`*.jks`。

## 必备验证（全部 release）

在提交 PR 前，下面每一条都要跑过；debug 结果不作为验收依据：

```bash
cargo test --release --workspace --all-targets
cargo clippy --release --workspace --all-targets -- -D warnings
cd desktop && npm ci && npm run build && cd ..
cargo build --release -p drn-desktop --bin drn-desktop
bash scripts/build-android.sh
```

CI 在 GitHub Actions 中跑等价检查：

- Windows runner：Rust release 测试/clippy；桌面 MSI + NSIS。
- Ubuntu 24.04 runner：桌面 DEB + RPM。
- macOS runner：桌面 DMG。
- Ubuntu runner：Android arm64 release so + 未签名 APK。

## 代码规范

### Rust

- 类型名、函数名、变量名用英文；注释优先中文，说明“为什么”而不是复述代码。
- 提交前运行 `cargo fmt --all`。
- 所有 FFI 导出函数必须经过 `ffi!` 包装，禁止 panic 跨 FFI 边界。
- 稳定错误码不要改：0 OK，1 句柄，2 格式，3 IO，4 GPU，5 未知类型，6 panic。
- 错误信息不得包含密钥、token、绝对路径中的敏感片段。

### `.drn` 格式

- `.drn` v1 不升版本扩展；新语义优先放进已有保留位、flags 或 payload 尾部可选字段。
- 旧解析器必须能安全忽略新增内容；不能直接改变既有 payload 布局。
- 新增格式字段必须补 roundtrip 测试，并验证旧文件仍可读。
- 当前 v1 扩展：Text 加粗用 `flags.bit1`，Image 旋转用 Header `reserved u16`（0.01° 量化），Frame 用 `type = 4` 且折叠标志在 payload 末尾，Bookmark 用文件 flags.bit2 + `BMK\0` 块。

### 桌面前端

- 使用 `<script setup lang="ts">`，避免新增 `any`。
- `npm run build` 包含 `vue-tsc --noEmit`，必须通过。
- 新增 Tauri 命令时同步更新 `desktop/src-tauri/src/lib.rs` 的命令注册与 `App.vue` 的调用。
- 修改文档 DTO 时同步 `DocumentDto` 与前端 interface。

### Android

- Kotlin 遵循官方风格；JNI 方法名与 `DrnNative.kt` 声明一一对应。
- C ABI、JNI、Kotlin 三层必须同步；不要只改其中一层。
- Android release 签名从 `android/keystore.properties` 读取，文件不要入库。
- 若使用 PKCS12 keystore，`keyPassword` 必须等于 `storePassword`。

## 跨平台一致性

新增能力时按下面顺序检查：

1. Rust core 是否实现并可测试。
2. C ABI/JNI 是否导出，错误码是否稳定。
3. 桌面 Tauri 命令是否注册，Vue 是否接上。
4. Android Kotlin 是否调用，JNI 方法名是否匹配。
5. 小地图、书签、折叠等导航能力是否在两端语义一致。
6. README / 设计文档 / 测试是否同步。

## PR 检查清单

- [ ] 变更说明写清楚动机与影响范围。
- [ ] release 测试、clippy、前端构建、桌面 release 构建全部通过。
- [ ] Android so + APK 构建通过（如改动涉及 core/ABI/UI）。
- [ ] 新增格式字段有兼容性与 roundtrip 测试。
- [ ] 没有提交密钥、签名文件或本地配置。
- [ ] 涉及 UI 的改动附截图或录屏。
