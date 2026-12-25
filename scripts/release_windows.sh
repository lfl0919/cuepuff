#!/usr/bin/env bash
# 把编译好的 Windows 程序打成 dist/release/CuePuff-<版本>-windows-x64.zip。在 Windows 的 Git Bash 里运行（GitHub Actions 用）。
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
OUT=dist/release NAME="CuePuff-$VERSION-windows-x64"
rm -rf "$OUT"
mkdir -p "$OUT/$NAME"
cp target/release/desk-agent.exe "$OUT/$NAME/CuePuff.exe"
cp LICENSE "$OUT/$NAME/LICENSE.txt"
python scripts/third_party_licenses.py x86_64-pc-windows-msvc "$OUT/$NAME/THIRD_PARTY_LICENSES.txt"

# 程序依赖的微软 C++ 运行库不是每台电脑都有，放在旁边一起分发
VS="$(cygpath -u "$("/c/Program Files (x86)/Microsoft Visual Studio/Installer/vswhere.exe" -latest -property installationPath)")"
CRT="$(ls -d "$VS"/VC/Redist/MSVC/*/x64/Microsoft.VC*.CRT | sort -V | tail -1)"
DUMPBIN="$(ls "$VS"/VC/Tools/MSVC/*/bin/Hostx64/x64/dumpbin.exe | sort -V | tail -1)"
needed() { "$DUMPBIN" -nologo -dependents "$(cygpath -w "$1")" | tr -d '\r' | grep -oiE '(vcruntime|msvcp|concrt)[a-z0-9_]*\.dll' || true; }
QUEUE="$(needed "$OUT/$NAME/CuePuff.exe")"
while [ -n "$QUEUE" ]; do
    NEXT=""
    for dll in $QUEUE; do
        dll="$(echo "$dll" | tr 'A-Z' 'a-z')"
        [ -e "$OUT/$NAME/$dll" ] && continue
        cp "$CRT/$dll" "$OUT/$NAME/"
        NEXT="$NEXT $(needed "$OUT/$NAME/$dll")"
    done
    QUEUE="$(echo $NEXT)"
done
ls -la "$OUT/$NAME"

(cd "$OUT" && 7z a -tzip -mx=9 "$NAME.zip" "$NAME" > /dev/null && sha256sum "$NAME.zip" | tee "$NAME.zip.sha256")
