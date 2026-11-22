#!/usr/bin/env bash
# Android / HarmonyOS 闪退抓取：在 Git Bash 里运行
#   bash scripts/adb-debug.sh [可选：另一个 APK 路径]
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ADB="${ANDROID_HOME:-C:/Users/William Guo/AppData/Local/Android/Sdk}/platform-tools/adb.exe"
PKG="com.drn.notes"
APK="${1:-$ROOT/android/app/build/outputs/apk/debug/app-debug.apk}"
OUT="$ROOT/artifacts/adb/$(date +%Y%m%d-%H%M%S)"
mkdir -p "$OUT"

echo "==> 1/6 设备与系统信息"
"$ADB" devices
DEVICE=$("$ADB" get-state 2>/dev/null || true)
if [ "$DEVICE" != "device" ]; then
  echo "没有可用设备。平板打开「开发者选项 → USB 调试」，重新插线并确认授权弹窗。"
  exit 1
fi
{
  echo "model:      $($ADB shell getprop ro.product.model)"
  echo "brand:      $($ADB shell getprop ro.product.brand)"
  echo "android:    $($ADB shell getprop ro.build.version.release)"
  echo "sdk:        $($ADB shell getprop ro.build.version.sdk)"
  echo "abi:        $($ADB shell getprop ro.product.cpu.abi)"
  echo "harmony:    $($ADB shell getprop hw_sc.build.platform.version 2>/dev/null)"
  echo "apk:        $APK"
} | tee "$OUT/device.txt"

echo "==> 2/6 安装 APK"
APK_WIN=$(cygpath -w "$APK" 2>/dev/null || echo "$APK")
"$ADB" install -r "$APK_WIN" 2>&1 | tee "$OUT/install.txt"

echo "==> 3/6 清空日志并冷启动"
"$ADB" logcat -c
"$ADB" shell am force-stop "$PKG"
"$ADB" shell monkey -p "$PKG" -c android.intent.category.LAUNCHER 1 >/dev/null 2>&1
sleep 8

echo "==> 4/6 抓取日志（crash + main + system）"
"$ADB" logcat -d -v threadtime -b crash,main,system > "$OUT/logcat.txt" 2>&1
PID=$("$ADB" shell pidof "$PKG" 2>/dev/null | tr -d '\r')
echo "pid=$PID" | tee "$OUT/pid.txt"

echo "==> 5/6 关键行摘要"
grep -iE "AndroidRuntime|FATAL|Process .*has died|JNI DETECTED|UnsatisfiedLink|dlopen|wgpu|Vulkan|SIGSEGV|abort|drn|Surface" "$OUT/logcat.txt" | head -120 | tee "$OUT/crash-summary.txt"

echo "==> 6/6 尝试拉取 tombstone（需 root 或已 root 的平板）"
TOMB=$("$ADB" shell "ls -t /data/tombstones/tombstone_* 2>/dev/null | head -1" | tr -d '\r')
if [ -n "$TOMB" ]; then
  "$ADB" pull "$TOMB" "$OUT/$(basename "$TOMB")" >/dev/null 2>&1 && echo "已拉取 $TOMB" || echo "tombstone 读取被拒绝（普通权限正常）"
else
  echo "未发现 tombstone"
fi

echo
echo "==> 完成。把整个目录发给我：$OUT"
echo "    若摘要为空，请手动再跑：adb logcat -v threadtime | tee $OUT/live.txt，然后复现闪退并 Ctrl+C"
