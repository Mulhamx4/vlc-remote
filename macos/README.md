# ريموت VLC للماك

نسخة ماك نيتف (Swift وSwiftUI، بدون WebView)، فيها نفس مميزات نسخة ويندوز ونفس صفحة الشباب ونفس ملف الإعدادات. واجهتها من مكونات Apple نفسها (Liquid Glass على macOS 26)، بالعربي والإنجليزي.

## التشغيل

1. نزّل `VLC-Remote-macOS.zip` من صفحة الإصدارات وفكّه.
2. انقل **VLC Remote** لمجلد التطبيقات.
3. أول مرة: كلك يمين على البرنامج ← **فتح** (البرنامج غير موقّع من Apple).

يشتغل على macOS 13 وأحدث، على Apple Silicon وIntel.

## الفرق عن نسخة ويندوز

- **أي مشغل**: يتحكم باللي يطلع في «يُشغَّل الآن» في الماك (يوتيوب في المتصفح، سبوتيفاي، Music وغيرها).
- **الصوت** في وضع أي مشغل يغيّر صوت الماك كله، لأن macOS ما فيه صوت لكل برنامج.
- **cloudflared**: زر التثبيت يستخدم Homebrew لو موجود، وإلا ينزّله من Cloudflare ويتأكد إنه موقّع منهم.
- **VLC**: زر التثبيت يستخدم Homebrew لو موجود، وإلا يفتح موقع VLC.
- ما فيه خلفية Mica (خاصة بويندوز).
- الإعدادات في `~/Library/Application Support/vlc-remote/config.json`.

## البناء من المصدر

يحتاج Xcode Command Line Tools بس:

```
cd macos
./scripts/build.sh
```

الناتج `build/VLC Remote.app` و`build/VLC-Remote-macOS.zip`. صفحة الشباب (`index.html`) والأيقونة تنأخذ من جذر المستودع.

| الملف | إيش فيه |
| --- | --- |
| `Sources/Remote.swift` | سيرفر الصفحة والأوامر المسموحة |
| `Sources/HTTPServer.swift` | سيرفر HTTP صغير على Network.framework |
| `Sources/VLC.swift` | واجهة ويب VLC وتشغيله |
| `Sources/NowPlaying.swift` | وضع أي مشغل وصوت الماك |
| `Sources/Tunnel.swift` | نفق Cloudflare وتثبيت cloudflared |
| `Sources/Model.swift`، `ContentView.swift`، `SettingsView.swift` | الواجهة |
| `Sources/Headless.swift`، `Entry.swift` | البداية ووضع `--headless` |
| `Helper/mrhelper.m` | مكتبة صغيرة تنحمّل في `/usr/bin/perl` عشان «يُشغَّل الآن»، لأن macOS 15.4+ ما يسمح بها إلا لبرامج Apple |
