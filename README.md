# mono.drop

Minimalist local LAN phone ↔ PC drop utility for Windows 11 in the **[mono](https://panicattack123123.github.io/mono/)** Neutral Studio suite.

[![Download](https://img.shields.io/badge/Download-monodrop.exe-18181B?style=flat-square&labelColor=121212)](https://github.com/panicattack123123/monodrop/releases/latest)
[![Platform](https://img.shields.io/badge/Platform-Windows_11-18181B?style=flat-square&labelColor=121212)](https://panicattack123123.github.io/mono/)
[![License](https://img.shields.io/badge/License-MIT-18181B?style=flat-square&labelColor=121212)](LICENSE)

<img src="assets/screenshot.png" alt="mono.drop Neutral Studio UI" width="400" />

### Features
- **Zero mobile app needed:** scan the QR code once from Android/iOS and add to your Home screen — auth cookie lasts 30 days and `monodrop.local` works over mDNS.
- **Drop anything both ways:** photos/videos (with EXIF rotation & inline preview), multi-GB files via streaming multipart uploads (`.part` + atomic rename) and HTTP `Range` downloads, links, text, and `Ctrl + V` screenshots straight from Windows clipboard.
- **Always ready in tray:** background server with 1-click pause, automatic clipboard copy for incoming text/links, optional `Ctrl + Alt + D` global hotkey, and optional Explorer right-click menu.
- **Smart LAN detection:** automatically prefers real Wi-Fi/Ethernet adapters over `sing-box` TUN, WSL, Hyper-V, or VPN virtual interfaces.
- **Single portable `.exe` (~5.7 MB):** Rust + `eframe`/`egui` + `axum` + `mono-core` Neutral Studio Dark/Light theme (synced live to the phone web UI) + SHA-256 auto-updater.

### Build from source
```bash
cargo build --release
```

### License
MIT
