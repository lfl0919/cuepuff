#!/usr/bin/env bash
# 打包 macOS 应用：dist/CuePuff.app
# 应用标识和可执行文件名仍是 desk-agent：换掉会丢失系统权限、钥匙串里的 Key 和已有数据。
#
# 默认用临时签名（ad-hoc）。系统按签名记住权限，临时签名每次打包都会变，
# 所以重新打包后要重新授权「辅助功能」「屏幕录制」「麦克风」。
# 有固定的签名证书时这样用，权限就能一直保留（证书名用 security find-identity -v -p codesigning 查看）：
#   SIGN_IDENTITY="证书名" ./scripts/bundle_macos.sh
# 让本机记住证书，以后直接运行就行（只存在本机的 .git/config，不会提交）：
#   git config cuepuff.signIdentity "证书名"
set -euo pipefail
cd "$(dirname "$0")/.."
SIGN_IDENTITY="${SIGN_IDENTITY:-$(git config cuepuff.signIdentity 2>/dev/null || true)}"

export MACOSX_DEPLOYMENT_TARGET=13.0
cargo build --release

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
APP="${OUT_DIR:-dist}/CuePuff.app"
# 改名前的旧包标识相同，留着会让系统分不清该打开哪个
rm -rf "$APP" "${OUT_DIR:-dist}/desk-agent.app"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "${CARGO_TARGET_DIR:-target}/release/desk-agent" "$APP/Contents/MacOS/"
cp assets/icon.icns LICENSE "$APP/Contents/Resources/"
[ -z "${NOTICES:-}" ] || cp "$NOTICES" "$APP/Contents/Resources/"
sed "s/__VERSION__/$VERSION/" assets/Info.plist > "$APP/Contents/Info.plist"
plutil -lint -s "$APP/Contents/Info.plist"

codesign --force --sign "${SIGN_IDENTITY:--}" --identifier com.desk-agent.desk-agent "$APP"
codesign --verify --strict "$APP"
[ "${SIGN_IDENTITY:--}" != "-" ] || echo "注意：用的是临时签名，打开后要重新授权系统权限" >&2
echo "已生成 ${APP}（$(du -sh "$APP" | cut -f1 | tr -d ' ')）"
