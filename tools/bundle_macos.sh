#!/usr/bin/env bash
# 把 release 二进制组装成 macOS 的 .app。
#
# 为什么需要这一步：`cargo build --release` 只产出一个裸 Mach-O 可执行文件。
# 双击它时 Finder 会把事情交给终端去跑，得到的不是「一个应用」：
#   - 没有 Info.plist，拿不到 Bundle ID、图标、版本号
#   - 没有 Dock 图标，切不到前台（窗口容易被别的窗口压住）
#   - 不能拖进「应用程序」，也进不了「登录项」
# 所以要么用 `cargo tauri build`，要么按这里的结构自己拼——两者产物等价。
set -euo pipefail
cd "$(dirname "$0")/.."

NAME="ClipShare"          # 用户看到的名字，也是 .app 与可执行文件名
BIN="clipshare"           # Cargo 的 [[bin]] 名
BUNDLE_ID="dev.clipshare.desktop"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
MIN_MACOS="11.0"
OUT="target/release/$NAME.app"

echo "==> 编译 release"
cargo build --release

echo "==> 组装 $OUT"
rm -rf "$OUT"
mkdir -p "$OUT/Contents/MacOS" "$OUT/Contents/Resources"
cp "target/release/$BIN" "$OUT/Contents/MacOS/$NAME"
cp icons/icon.icns "$OUT/Contents/Resources/AppIcon.icns"
# 透明的占位：让 Finder 认为资源目录非空，图标缓存更稳
printf 'APPL????' > "$OUT/Contents/PkgInfo"

cat > "$OUT/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>            <string>$NAME</string>
    <key>CFBundleDisplayName</key>     <string>$NAME</string>
    <key>CFBundleExecutable</key>      <string>$NAME</string>
    <key>CFBundleIdentifier</key>      <string>$BUNDLE_ID</string>
    <key>CFBundleIconFile</key>        <string>AppIcon</string>
    <key>CFBundlePackageType</key>     <string>APPL</string>
    <key>CFBundleShortVersionString</key> <string>$VERSION</string>
    <key>CFBundleVersion</key>         <string>$VERSION</string>
    <key>CFBundleInfoDictionaryVersion</key> <string>6.0</string>
    <key>LSMinimumSystemVersion</key>  <string>$MIN_MACOS</string>
    <key>LSApplicationCategoryType</key> <string>public.app-category.productivity</string>
    <key>NSHighResolutionCapable</key> <true/>
    <!-- 托盘工具，但启动时要给窗口，所以不能设成纯附件（LSUIElement） -->
    <key>LSUIElement</key>             <false/>
    <key>NSSupportsAutomaticTermination</key> <false/>
    <key>NSSupportsSuddenTermination</key>    <false/>
</dict>
</plist>
PLIST

echo "==> 校验 Info.plist"
plutil -lint "$OUT/Contents/Info.plist"

# 本地构建没有开发者证书，先做 ad-hoc 签名：不签名的话 WKWebView 与
# 登录项行为在部分系统版本上会不稳定；ad-hoc 足够本机自用。
echo "==> ad-hoc 签名"
codesign --force --sign - --timestamp=none "$OUT" 2>&1 | tail -2
codesign --verify --verbose=1 "$OUT" 2>&1 | tail -2

echo
echo "完成：$OUT"
echo "双击它，或：open \"$OUT\""
