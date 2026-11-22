#!/usr/bin/env bash
# M5：交叉编译 drn_core 到 Android arm64，产物直接落到 jniLibs。
# 之后用 Android Studio 打开 drn/android 执行 assembleDebug（本机未装 Gradle wrapper）。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$ROOT/android/app/src/main/jniLibs"

echo "==> cargo ndk: building arm64-v8a libdrn_core.so"
cd "$ROOT"
cargo ndk -t arm64-v8a -o "$OUT" build --release -p drn_core

echo "==> 已输出到 $OUT/arm64-v8a/libdrn_core.so"

echo "==> Gradle: assembling debug APK"
cd "$ROOT/android"
bash ./gradlew assembleDebug --console=plain

APK="$ROOT/android/app/build/outputs/apk/debug/app-debug.apk"
echo "==> APK 就绪：$APK"
