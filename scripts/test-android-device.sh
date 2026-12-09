#!/usr/bin/env bash
# Runs the tests on a USB-connected Android device (ARM64).
#
#   bash scripts/test-android-device.sh
#
# Test binaries are built for arm64-v8a, pushed with adb under /data/local/tmp and run there.
# The determinism tests compare against golden constants embedded in the source, so passing
# tests on the device show that ARM64 produces a bit-identical simulation to x86-64.
#
# Requirements: cargo-ndk, Android NDK, adb (all looked up under .local/), a device with USB debugging enabled.
set -euo pipefail
cd "$(dirname "$0")/.."
export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-$(ls -d "$PWD"/.local/android-ndk/android-ndk-* 2>/dev/null | head -1)}"
ADB="${ADB:-$PWD/.local/android-sdk/platform-tools/adb.exe}"
[ -x "$ADB" ] || ADB=adb
PKGS="${PKGS:--p sim-math -p sim-frame -p sim-physics -p sim-core -p sim-rollback -p sim-net -p sim-testkit}"
DIR=/data/local/tmp/simtests

"$ADB" get-state >/dev/null 2>&1 || { echo "no device connected" >&2; exit 2; }
echo "device: $("$ADB" shell getprop ro.product.model | tr -d '\r') | Android $("$ADB" shell getprop ro.build.version.release | tr -d '\r') | $("$ADB" shell getprop ro.product.cpu.abi | tr -d '\r')"

# Build without running. cargo-ndk does not forward the lines where cargo prints binary paths, so
# test binaries are found in the target directory: extensionless files named `name-<16 hex>`; if
# older builds of the same name exist, the newest one is used.
cargo ndk -t arm64-v8a test --release $PKGS --no-run >/dev/null 2>&1 || { echo "build failed" >&2; exit 1; }
BINS="$(find target/aarch64-linux-android/release -type f -path '*/out/*' -regex '.*-[0-9a-f]+' -printf '%T@ %p\n' \
  | sort -rn | awk '{ n = $2; sub(/.*\//, "", n); sub(/-[0-9a-f]+$/, "", n); if (!(n in seen)) { seen[n] = 1; print $2 } }')"
[ -n "$BINS" ] || { echo "no test binaries found" >&2; exit 1; }

# Only adb is called from here on; keep Git Bash from converting /data/... paths to Windows paths.
export MSYS_NO_PATHCONV=1
"$ADB" shell "rm -rf $DIR && mkdir -p $DIR"
FAILED=0
PASSED=0
while IFS= read -r bin; do
  name="$(basename "$bin")"
  "$ADB" push "$bin" "$DIR/$name" >/dev/null 2>&1 </dev/null
  # </dev/null so adb does not swallow stdin; otherwise the loop ends after the first binary.
  out="$("$ADB" shell "chmod 755 $DIR/$name && cd $DIR && ./$name $*" 2>&1 </dev/null | tr -d '\r' || true)"
  line="$(echo "$out" | grep "test result" || true)"
  echo "$name: ${line:-NO RESULT}"
  # Lines printed by the benchmark tests (`-- --ignored --nocapture`).
  echo "$out" | grep "^BENCH" || true
  if echo "$line" | grep -q "test result: ok"; then
    PASSED=$((PASSED + $(echo "$line" | sed 's/.*ok\. \([0-9]*\) passed.*/\1/')))
  else
    FAILED=1
    echo "$out" | tail -20
  fi
done <<< "$BINS"
"$ADB" shell "rm -rf $DIR"
echo "tests passed on device: $PASSED"
[ "$FAILED" = 0 ] || { echo "DEVICE TESTS FAILED" >&2; exit 1; }
echo "ANDROID DEVICE TESTS OK"
