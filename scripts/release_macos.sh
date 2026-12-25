#!/usr/bin/env bash
# 生成可以公开分发的 macOS 安装包：dist/release/CuePuff-<版本>-macos-arm64.dmg
#
# 和日常打包（bundle_macos.sh）的区别：
# - 抹掉程序里的本机路径；
# - 语音库不按本机 CPU 优化，所有 Apple 芯片都能用；
# - 默认用临时签名。不要用 "Apple Development" 证书，它会把证书里的邮箱公开。
#   有 "Developer ID Application" 证书时用 SIGN_IDENTITY 指定（之后还要公证，这里没有做）。
set -euo pipefail
cd "$(dirname "$0")/.."

# 明确写出来：不设的话，bundle_macos.sh 会用上本机记住的个人证书
export SIGN_IDENTITY="${SIGN_IDENTITY:--}"
case "$SIGN_IDENTITY" in "-" | "Developer ID Application"*) ;; *)
    echo "公开分发只能用临时签名或 Developer ID 证书" >&2; exit 1 ;; esac
[ "$(uname -m)" = arm64 ] || { echo "目前只在 Apple 芯片上打包" >&2; exit 1; }

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
export OUT_DIR=dist/release CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/public}"
CARGO="${CARGO_HOME:-$HOME/.cargo}" RUST="$(rustc --print sysroot)"
export RUSTFLAGS="--remap-path-prefix=$PWD=cuepuff --remap-path-prefix=$CARGO=cargo --remap-path-prefix=$RUST=rust"
MAP="-ffile-prefix-map=$PWD=cuepuff -ffile-prefix-map=$CARGO=cargo"
export CFLAGS="$MAP" CXXFLAGS="$MAP"
# whisper.cpp 默认按本机 CPU 优化，在 M4 上编出的程序到 M1 上一说话就会崩溃。固定用 M1 就有的指令
export GGML_NATIVE=OFF GGML_CPU_ARM_ARCH=armv8.2-a+dotprod+fp16

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"
export NOTICES="$OUT_DIR/THIRD_PARTY_LICENSES.txt"
python3 scripts/third_party_licenses.py aarch64-apple-darwin "$NOTICES"
./scripts/bundle_macos.sh

APP="$OUT_DIR/CuePuff.app"
# grep -c 在没有匹配时返回非零
LEAKS="$(strings -a "$APP/Contents/MacOS/desk-agent" | grep -cF "$HOME" || true)"
[ "$LEAKS" = 0 ] || { echo "程序里还有 $LEAKS 处本机路径" >&2; exit 1; }

grep -rqE -e "-mcpu=native|\+sme|\+i8mm" "$CARGO_TARGET_DIR"/release/build/whisper-rs-sys-*/out/build --include=flags.make \
    && { echo "语音库用了只有新芯片才支持的指令" >&2; exit 1; }

DMG="$OUT_DIR/CuePuff-$VERSION-macos-arm64.dmg"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
hdiutil create -quiet -volname "CuePuff $VERSION" -srcfolder "$STAGE" -format UDZO "$DMG"
(cd "$OUT_DIR" && shasum -a 256 "$(basename "$DMG")" | tee "$(basename "$DMG").sha256")
