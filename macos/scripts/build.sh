#!/bin/bash
# Builds "VLC Remote.app" (universal, ad-hoc signed) into ./build. Needs only the Xcode
# command line tools (swiftc, clang).
set -euo pipefail
cd "$(dirname "$0")/.."
APP="build/VLC Remote.app"
MIN=13.0
rm -rf build && mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$APP/Contents/Frameworks" build/obj

for ARCH in arm64 x86_64; do
  swiftc -O -wmo -swift-version 5 -parse-as-library -target "$ARCH-apple-macos$MIN" \
    -framework AppKit -framework SwiftUI -framework CoreAudio -framework Network \
    Sources/*.swift -o "build/obj/VLCRemote-$ARCH"
done
lipo -create build/obj/VLCRemote-arm64 build/obj/VLCRemote-x86_64 -output "$APP/Contents/MacOS/VLCRemote"
strip -x "$APP/Contents/MacOS/VLCRemote"

clang -dynamiclib -fobjc-arc -Os -arch arm64 -arch x86_64 -mmacosx-version-min=$MIN \
  -framework Foundation -framework AppKit \
  -install_name @rpath/libmrhelper.dylib \
  -o "$APP/Contents/Frameworks/libmrhelper.dylib" Helper/mrhelper.m
strip -x "$APP/Contents/Frameworks/libmrhelper.dylib"

# The friends page and the icon are shared with the Windows app (repository root).
cp ../index.html ../assets/icon-256.png "$APP/Contents/Resources/"
cp Resources/Info.plist "$APP/Contents/Info.plist"
# Lets AppKit show its own menus (Quit, Edit…) in Arabic or English.
mkdir -p "$APP/Contents/Resources/ar.lproj" "$APP/Contents/Resources/en.lproj"

# App icon from the 256 px PNG.
ICONSET=build/obj/icon.iconset; mkdir -p "$ICONSET"
for S in 16 32 64 128 256; do sips -z $S $S ../assets/icon-256.png --out "$ICONSET/icon_${S}x${S}.png" >/dev/null; done
cp "$ICONSET/icon_32x32.png" "$ICONSET/icon_16x16@2x.png"
cp "$ICONSET/icon_64x64.png" "$ICONSET/icon_32x32@2x.png"
cp "$ICONSET/icon_256x256.png" "$ICONSET/icon_128x128@2x.png"
rm "$ICONSET/icon_64x64.png"
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/AppIcon.icns"

codesign --force --deep --sign - "$APP"
echo "Built: $APP"

# The zip attached to GitHub releases.
ditto -c -k --keepParent "$APP" build/VLC-Remote-macOS.zip
echo "Zipped: build/VLC-Remote-macOS.zip"
