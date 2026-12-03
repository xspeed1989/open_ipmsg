# Open IPMsg

[English](README.md)

兼容 [IP Messenger（飞鸽传书）](https://ipmsg.org/) 的局域网聊天客户端。桌面界面由 Rust 和 GPUI 绘制，不使用浏览器、WebView 或本地 Web 服务器。协议、历史记录、密钥和设置沿用原有格式；从旧版升级时请先退出旧进程，不必导出聊天记录。

![GPUI 原生聊天窗口（示例数据）](docs/screenshots/chat-light.png)

[深色主题](docs/screenshots/chat-dark.png) · [设置](docs/screenshots/settings.png) · [表情](docs/screenshots/emoji.png) · [截图标注](docs/screenshots/capture.png) · [和旧版逐像素对比](docs/screenshots/README.md)

## 使用

首次启动，在设置中填写昵称并保存。同一网络上的 IPMsg 客户端会出现在联系人列表中。发现和消息使用 **UDP 2425**，文件传输使用 **TCP 2425**；防火墙需要放行这两个端口。

- **聊天**：单聊、广播、群发、引用回复、转发、撤回、已读回执、封书和密码锁。按 Enter 发送，Ctrl+Enter 换行。可以搜索聊天记录，未开封的消息不参与搜索。
- **文件与图片**：选择或拖入文件和文件夹，也可在输入框粘贴图片。接收目录可改。截图支持选区、画笔、矩形、椭圆、箭头、文字、马赛克、撤销、另存和复制。WebM 表情的内联预览使用 PATH 中的 FFmpeg（最多预览 4 秒）；没有安装也可用系统播放器打开原文件。自定义表情可导入导出为 `.ipmojis`。
- **桌面集成**：托盘、系统通知、开机启动、全局截图和显示窗口快捷键。修改全局快捷键后需重启客户端。若 Wayland 桌面不提供 GlobalShortcuts，可把 `open-ipmsg --screenshot` 绑定为系统快捷键。Linux 截图需要 xdg-desktop-portal 及桌面对应的后端。
- **互通**：UTF-8 / GBK、IPv6 发现、IPDict 成员主、NAT 中继、不在留言和加密传输；支持导入 IPMsg SQLite 历史。

## 构建与验证

安装当前稳定版 Rust。Linux 需要 C/C++ 工具链、Clang、CMake、pkg-config、XCB、xkbcommon-x11、Fontconfig 开发库和 Vulkan 驱动。Windows 使用 MSVC 工具链；macOS 需要 Xcode 和 Metal 编译器。**不需要 Node、pnpm、WebKitGTK 或 WebView2。**

```sh
cargo run --locked
cargo test --locked
cargo run --locked -- --selftest
cargo build --release --locked
```

在 Linux 上交叉编译 Windows 可执行文件，需要 MinGW-w64 工具链：

```bash
rustup target add x86_64-pc-windows-gnu
cargo build --release --locked --target x86_64-pc-windows-gnu
```

输出为 `target/x86_64-pc-windows-gnu/release/open-ipmsg.exe`。交叉构建不需要 `fxc.exe`；DirectX shader 源码内嵌在程序中，由目标机的 `d3dcompiler_47.dll` 编译。

原生构建的可执行文件：`target/release/open-ipmsg`（Windows 为 `.exe`）。安装包见 [Releases](https://github.com/xspeed1989/open_ipmsg/releases)。发布流程使用 cargo-packager 生成安装包；Arch 包可用 `./scripts/build-arch.sh` 本地生成。

项目尚未选择许可证；如需分发或修改，请联系维护者。
