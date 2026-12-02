# Open IPMsg

[简体中文](README.zh-CN.md)

A LAN messenger compatible with [IP Messenger](https://ipmsg.org/). Rust and GPUI draw the desktop interface directly: no browser, embedded WebView or local HTTP server. The protocol engine, settings, keys and conversation files retain their existing formats. Quit the old client before upgrading; no history export is needed.

![Native GPUI chat window with sample conversations](docs/screenshots/chat-light.png)

[Dark theme](docs/screenshots/chat-dark.png) · [Settings](docs/screenshots/settings.png) · [Emoji picker](docs/screenshots/emoji.png) · [Capture editor](docs/screenshots/capture.png) · [Pixel comparison with 0.1.20](docs/screenshots/README.md)

## Using the client

Set a nickname on first launch to announce yourself to other peers. Allow **UDP 2425** for discovery and messaging, and **TCP 2425** for transfers.

- **Messaging:** direct messages, broadcast, multi-recipient send, replies, forwarding, recall, read receipts, sealed and password-locked messages. Enter sends; Ctrl+Enter inserts a newline. Search excludes unopened envelopes.
- **Attachments:** select or drop files and folders, paste images into the composer, and choose a download directory. Capture a screen region, annotate it with pen, rectangle, ellipse, arrow, text or mosaic, then undo, save, copy or attach. Import and export custom stickers as `.ipmojis` packs.
- **Desktop integration:** tray menu, system notifications, launch at login and configurable global shortcuts. Linux capture requires xdg-desktop-portal and a desktop portal backend. If Wayland GlobalShortcuts is unavailable, bind `open-ipmsg --screenshot` in the desktop settings.
- **Interoperability:** UTF-8 / GBK, IPv6 discovery, IPDict member directories, NAT relay, away messages, encrypted messages and file streams, and import of IPMsg SQLite history.

Inline WebM previews loop up to four seconds and require FFmpeg on PATH. Open the original file to play the entire video. Restart after changing global shortcuts.

## Build and test

Use current stable Rust. On Linux install a C/C++ toolchain, Clang, CMake, pkg-config, XCB, xkbcommon-x11 and Fontconfig development files and a Vulkan driver. On Windows use MSVC; on macOS install Xcode with the Metal toolchain. Node, pnpm, WebKitGTK and WebView2 are **not** required.

```sh
cargo run --locked
cargo test --locked
cargo run --locked -- --selftest
cargo build --release --locked
```

The executable is `target/release/open-ipmsg` (`.exe` on Windows). See [Releases](https://github.com/xspeed1989/open_ipmsg/releases) for installers. Release jobs use cargo-packager; run `./scripts/build-arch.sh` after a release build to make an Arch package locally.

No license has been chosen. Contact the maintainers before distributing or modifying the project.
