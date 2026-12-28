#!/bin/bash
# Assemble 摩尔庄园HD.ipa (unsigned) for iOS from the device executable + bundled
# game + touchHLE runtime resources. AltStore/SideStore re-signs on install.
#
# 【无 JIT 路线 / Path B：纯 Rust ARMv7 解释器(cpu_interpreter)】
# 解释器后端不生成可执行代码,因此【不需要 JIT、不需要 StikDebug/JitStreamer、
# 不需要调试器附加 CS_DEBUGGED】,在 A17+/iOS 26 (TXM) 上普通侧载即可运行。
#
# Build the device executable first（务必带 --no-default-features ...,cpu_interpreter）:
#   SB=$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin
#   BOOST_ROOT=/opt/homebrew CMAKE_PREFIX_PATH=/opt/homebrew \
#     CMAKE_POLICY_VERSION_MINIMUM=3.5 IPHONEOS_DEPLOYMENT_TARGET=15.0 \
#     RUSTC=$SB/rustc $SB/cargo build --release --target aarch64-apple-ios \
#       --no-default-features --features static,cpu_interpreter --bin touchHLE
# Then run this from the touchHLE dir: dev-scripts/make-ios-ipa.sh
set -euo pipefail

TOUCHHLE_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$TOUCHHLE_DIR"

EXE="target/aarch64-apple-ios/release/touchHLE"
GAME_APP="../../01-cracked/Payload/MoleWorld.app"
ICON_SRC="res/icon.png"
APPNAME="MoleWorldHD"
STAGE="_ios_stage"
APP="$STAGE/Payload/$APPNAME.app"

[ -f "$EXE" ] || { echo "缺少 device 可执行文件 $EXE,请先构建"; exit 1; }
[ -d "$GAME_APP" ] || { echo "缺少游戏 $GAME_APP"; exit 1; }

rm -rf "$STAGE" && mkdir -p "$APP"

# 1) 主可执行文件。cargo 产出的是 THIN arm64;PlayCover/Apple Silicon 要从
#    universal(fat)二进制里抽 arm64 slice,对 thin 会报"无法在通用二进制中检索
#    到 ARM64 架构"。用 lipo 包成(单 arch 的)fat 二进制。必须在 codesign 之前——
#    lipo 会清掉已有签名。
cp "$EXE" "$APP/$APPNAME.thin"
lipo -create "$APP/$APPNAME.thin" -output "$APP/$APPNAME"
rm -f "$APP/$APPNAME.thin"
chmod +x "$APP/$APPNAME"

# 2) touchHLE 运行时资源(iOS 上从 .app 根 = SDL base_path 读取)
cp -R touchHLE_fonts "$APP/"
cp -R touchHLE_dylibs "$APP/"
cp touchHLE_default_options.txt "$APP/"

# 2.5) [PlayCover/Apple Silicon] touchHLE_dylibs 是游戏(被模拟端)用的 ARMv6/v7 guest
#      库(无 arm64);PlayCover 会扫描 .app 内每个 Mach-O 并要求含 arm64,否则报
#      "无法在通用二进制文件中检索到 ARM64 架构"。给每个 guest dylib 追加一个 arm64 空
#      slice:PlayCover 扫描满意,而 touchHLE 仍从 fat 里挑 armv6/v7 用(libgcc 本就是
#      多 arm-slice 的 fat、touchHLE 正常加载,证明其 Mach-O 加载器按 arch 选 slice)。
STUBC="$STAGE/_stub.c"; STUB="$STAGE/_arm64stub.dylib"
echo 'static int _mw_a64=1; int _mw_a64_keep(void){return _mw_a64;}' > "$STUBC"
xcrun -sdk iphoneos clang -arch arm64 -miphoneos-version-min=15.0 -dynamiclib -o "$STUB" "$STUBC"
for dylib in "$APP"/touchHLE_dylibs/*.dylib; do
	lipo "$dylib" "$STUB" -create -output "$dylib.fat" && mv "$dylib.fat" "$dylib"
done
rm -f "$STUB" "$STUBC"

# 3) 把游戏打成 MoleWorld.ipa(store zip,Payload/MoleWorld.app 结构),放 .app 根;
#    ios_entry() 读 <bundle>/MoleWorld.ipa,BundleData 直接就地解 zip。
rm -rf _game_stage && mkdir -p _game_stage/Payload
cp -R "$GAME_APP" "_game_stage/Payload/MoleWorld.app"
# 本机的游戏目录里可能放着逆向数据库等文件,一起打进去玩家要多下几十兆
find "_game_stage/Payload/MoleWorld.app" \( -name "*.decoded.plist" -o -name ".DS_Store" -o -name "*.i64" -o -name "*.bak" -o -name "*.orig" -o -name "hs_err_pid*.log" \) -delete || true
( cd _game_stage && zip -r -X -0 -q "$TOUCHHLE_DIR/$APP/MoleWorld.ipa" Payload )
rm -rf _game_stage

# 4) 图标(从 512x512 干净 PNG 缩放出 iOS 各档)
# [MoleWorld iOS] iPhone 16 Pro Max 等现代机型是 @3x,必须有 AppIcon60x60@3x.png(180px),
# 否则 springboard 找不到对应密度的图标 → 拿 @2x 缩放或显示空白/默认图标(图标"有时显示不正常")。
sips -z 120 120 "$ICON_SRC" --out "$APP/AppIcon60x60@2x.png"        >/dev/null
sips -z 180 180 "$ICON_SRC" --out "$APP/AppIcon60x60@3x.png"        >/dev/null
sips -z 76  76  "$ICON_SRC" --out "$APP/AppIcon76x76~ipad.png"      >/dev/null
sips -z 152 152 "$ICON_SRC" --out "$APP/AppIcon76x76@2x~ipad.png"   >/dev/null
sips -z 167 167 "$ICON_SRC" --out "$APP/AppIcon83.5x83.5@2x~ipad.png" >/dev/null
sips -z 1024 1024 "$ICON_SRC" --out "$APP/AppIcon1024.png"          >/dev/null

# 5) Info.plist
cat > "$APP/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleExecutable</key>          <string>MoleWorldHD</string>
	<key>CFBundleIdentifier</key>          <string>org.touchhle.moleworldhd</string>
	<key>CFBundleName</key>                <string>MoleWorldHD</string>
	<key>CFBundleDisplayName</key>         <string>摩尔庄园HD</string>
	<key>CFBundleVersion</key>             <string>5.5.0</string>
	<key>CFBundleShortVersionString</key>  <string>5.5.0</string>
	<key>CFBundlePackageType</key>         <string>APPL</string>
	<key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
	<key>LSRequiresIPhoneOS</key>          <true/>
	<key>MinimumOSVersion</key>            <string>15.0</string>
	<key>UIRequiresFullScreen</key>        <true/>
	<!-- 不写这个键,iOS 17 起等于 true:鼠标、触控板的点击不再当手指送来,位置会错 -->
	<key>UIApplicationSupportsIndirectInputEvents</key> <false/>
	<key>UIApplicationSceneManifest</key>
	<dict>
		<key>UIApplicationSupportsMultipleScenes</key> <false/>
		<key>UISceneConfigurations</key>
		<dict>
			<key>UIWindowSceneSessionRoleApplication</key>
			<array>
				<dict>
					<key>UISceneConfigurationName</key> <string>SDLSceneConfiguration</string>
					<key>UISceneDelegateClassName</key> <string>SDLUIKitSceneDelegate</string>
				</dict>
			</array>
		</dict>
	</dict>
	<key>UIStatusBarHidden</key>           <true/>
	<!-- [MoleWorld iOS] 让 Documents 目录在「文件」app 里可见(日志+存档导入导出) -->
	<key>UIFileSharingEnabled</key>        <true/>
	<key>LSSupportsOpeningDocumentsInPlace</key> <true/>
	<key>NSMotionUsageDescription</key> <string>在「左左右右」小游戏中感应设备倾斜，控制角色方向。</string>
	<key>NSPhotoLibraryAddUsageDescription</key> <string>把你在游戏里拍的照片存进相册</string>
	<key>CFBundleSupportedPlatforms</key>  <array><string>iPhoneOS</string></array>
	<key>UIDeviceFamily</key>              <array><integer>1</integer><integer>2</integer></array>
	<key>UILaunchScreen</key>              <dict/>
	<key>UISupportedInterfaceOrientations</key>
	<array>
		<string>UIInterfaceOrientationLandscapeRight</string>
		<string>UIInterfaceOrientationLandscapeLeft</string>
	</array>
	<key>UISupportedInterfaceOrientations~ipad</key>
	<array>
		<string>UIInterfaceOrientationLandscapeRight</string>
		<string>UIInterfaceOrientationLandscapeLeft</string>
	</array>
	<key>CFBundleIconFiles</key>
	<array>
		<string>AppIcon60x60</string>
		<string>AppIcon76x76</string>
	</array>
	<key>CFBundleIcons</key>
	<dict>
		<key>CFBundlePrimaryIcon</key>
		<dict>
			<key>CFBundleIconFiles</key>
			<array><string>AppIcon60x60</string></array>
		</dict>
	</dict>
	<key>CFBundleIcons~ipad</key>
	<dict>
		<key>CFBundlePrimaryIcon</key>
		<dict>
			<key>CFBundleIconFiles</key>
			<array><string>AppIcon60x60</string><string>AppIcon76x76</string></array>
		</dict>
	</dict>
</dict>
</plist>
PLIST

# 5.5) Ad-hoc 代码签名。Rust 产出的 iOS 二进制【完全未签名】,而 Apple Silicon
#      (PlayCover 在 Mac 上跑、以及真机)要求二进制至少有签名,否则报
#      "code object is not signed at all"。ad-hoc 签名(-s -)即可接上 PlayCover/
#      AltStore 的重签链路。先签 guest dylib(Mach-O,bundle 扫描器要求有签名),
#      再签主程序。
#      【无 JIT】cpu_interpreter 后端不生成可执行代码,不需要任何 JIT 相关 entitlement
#      (allow-jit / allow-unsigned-executable-memory / dynamic-codesigning 全部删除)。
#      留空 entitlements;AltStore/SideStore 安装时会自行补 get-task-allow。
#      guest dylib 由 touchHLE 的 HLE 加载器载入 guest 内存(非系统 dyld),
#      因此也不需要 disable-library-validation。
cat > "$STAGE/entitlements.plist" <<'ENT'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
</dict>
</plist>
ENT
for dylib in "$APP"/touchHLE_dylibs/*.dylib; do
	codesign --force --sign - "$dylib" 2>/dev/null || echo "  (跳过签名 $dylib:guest dylib,无妨)"
done
# 单条 --deep --entitlements 一次签全:--deep 签嵌套(dylib)+ 主程序,并封 bundle。
# (entitlements 为空 dict,无 JIT 权限。)避免"先签主程序、再 --deep 整包"把签名覆盖掉。
codesign --force --deep --sign - --entitlements "$STAGE/entitlements.plist" --generate-entitlement-der "$APP"
echo "--- 签名核对 ---"
codesign -dv "$APP/MoleWorldHD" 2>&1 | grep -iE "Signature|Identifier|format" | head -4 || true
codesign --verify --verbose=2 "$APP/MoleWorldHD" 2>&1 | head -3 && echo "✓ 主程序签名通过" || echo "(verify 警告;ad-hoc 通常仍被 PlayCover 接受)"

# 6) 打包成 IPA(Payload/ -> zip)
rm -f "$TOUCHHLE_DIR/摩尔庄园HD.ipa"
( cd "$STAGE" && zip -r -X -q "$TOUCHHLE_DIR/摩尔庄园HD.ipa" Payload )
rm -rf "$STAGE"

echo "✓ 已生成 $TOUCHHLE_DIR/摩尔庄园HD.ipa"
ls -la "$TOUCHHLE_DIR/摩尔庄园HD.ipa"
