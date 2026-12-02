# 旧版 0.1.20 与 GPUI 0.1.22 的像素对照

[聊天三联图](examples/chat-light.png) · [设置三联图](examples/settings.png)。由左到右：旧版、新版、放大 8 倍的像素差。**黑色代表完全相同**。点击下表的原图可按实际大小查看。

旧版从 `d782aac` 构建，使用 WebKitGTK；新版使用 GPUI release 二进制。两者在同一台 Linux x86_64 机器上分别启动，使用独立的 Xvfb、D-Bus 和网络命名空间，同样的中文示例会话、字体、96 DPI 和 1× 缩放。主窗 980×660，查看器 1000×720，截图选区 1200×800。截图工具通过私有 portal 读取同一张固定底图，并在同一坐标拖选、标注。没有缩放、自动对齐、扣除版本号或忽略文字像素。PNG 用于验证，不作为客户端界面资源。

| 场景 | 原始截图 | RGB 完全相同 | 三通道差值均 ≤16 | 平均通道差 (0–255) |
|---|---|---:|---:|---:|
| 浅色聊天 | [旧](legacy-0.1.20/chat-light.png) / [新](chat-light.png) | 97.27% | 98.85% | 0.627 |
| 深色聊天 | [旧](legacy-0.1.20/chat-dark.png) / [新](chat-dark.png) | 97.00% | 98.51% | 0.784 |
| 浅色空会话 | [旧](legacy-0.1.20/empty-light.png) / [新](empty-light.png) | 98.33% | 99.15% | 0.439 |
| 深色空会话 | [旧](legacy-0.1.20/empty-dark.png) / [新](empty-dark.png) | 98.32% | 99.00% | 0.544 |
| 表情面板 | [旧](legacy-0.1.20/emoji.png) / [新](emoji.png) | 89.67% | 97.07% | 1.211 |
| 自定义表情空态 | [旧](legacy-0.1.20/stickers.png) / [新](stickers.png) | 94.68% | 98.01% | 1.276 |
| 会话内查找 | [旧](legacy-0.1.20/find.png) / [新](find.png) | 97.10% | 98.74% | 0.682 |
| 消息右键菜单 | [旧](legacy-0.1.20/menu.png) / [新](menu.png) | 95.32% | 98.75% | 0.846 |
| 清空记录确认框 | [旧](legacy-0.1.20/confirm.png) / [新](confirm.png) | 95.72% | 98.31% | 1.318 |
| 消息多选 | [旧](legacy-0.1.20/multi.png) / [新](multi.png) | 97.07% | 98.76% | 0.662 |
| 群发收件人 | [旧](legacy-0.1.20/recipients.png) / [新](recipients.png) | 90.60% | 98.40% | 0.908 |
| 设置：顶部 | [旧](legacy-0.1.20/settings.png) / [新](settings.png) | 89.37% | 96.87% | 1.917 |
| 设置：滚到底部 | [旧](legacy-0.1.20/settings-end.png) / [新](settings-end.png) | 86.62% | 95.14% | 2.836 |
| 深色设置 | [旧](legacy-0.1.20/settings-dark.png) / [新](settings-dark.png) | 89.86% | 96.86% | 1.837 |
| 文件卡片与缩略图 | [旧](legacy-0.1.20/files-dark.png) / [新](files-dark.png) | 95.29% | 98.51% | 0.866 |
| 图片查看器 | [旧](legacy-0.1.20/viewer.png) / [新](viewer.png) | 99.80% | 99.88% | 0.093 |
| 截图选区 | [旧](legacy-0.1.20/capture.png) / [新](capture.png) | 35.97% | 99.82% | 0.747 |
| 截图矩形标注 | [旧](legacy-0.1.20/annotated.png) / [新](annotated.png) | 36.01% | 99.87% | 0.734 |

**不能把整窗指标当成文字或控件的匹配率。** 单独比较浅色聊天的消息区域（不含侧栏、标题栏和输入区），98.22% 的像素完全相同，99.72% 在 ±16 内。单独比较表情面板，分别是 76.88% 和 93.25%；设置滚动区顶部是 89.68% 和 93.60%。差异主要可见于小字号字形与基线、Emoji 字体回退、控件阴影，以及因新版 Wayland 快捷键行为而更新的说明文字。

截图选区有一个特殊情况：旧版在整张底图上交替叠加透明度 0.003/0.004 的黑层，以迫使 WebKit 重绘。大片区域因此相差一个色阶，拉低了“完全相同”率。GPUI 没有加入这个浏览器兼容补丁；局部只看工具条，97.06% 的像素在 ±16 内。本次对比不代表 Windows、macOS 或不同缩放比例也得到相同结果。

## Omarchy 托盘图标（0.1.20 与 0.1.25）

[实拍：左为旧版，右为 GPUI 版](examples/omarchy-tray.png)。在隔离的 Hyprland 会话中使用 Omarchy 自带的 `Tray.qml`，两个版本的常态托盘区域（27×40）逐像素相同；对照图放大 5 倍便于查看。`tests/close-window.sh` 另检查 SNI 原始 64×64 图像、关窗闪两次、未读闪烁和读完复位。

## 复算或复拍

从仓库根目录运行；比较脚本只需要 Python 3 和 Pillow，不需要启动 GUI：

```sh
python3 scripts/compare-ui.py docs/screenshots/legacy-0.1.20 docs/screenshots --out /tmp/ipmsg-diff
python3 scripts/compare-ui.py docs/screenshots/legacy-0.1.20 docs/screenshots \
  --scene chat-light --crop 292 86 980 485
```

要给其他构建重新拍一组浅色主窗截图，在支持非特权 user/network namespace 的 Linux 上运行以下命令。需要 `xvfb-run`、`xauth`、`xdotool`、ImageMagick 的 `import`、`dbus-run-session`、`ip` 和 `unshare`。两个输出目录必须尚不存在。脚本使用临时 HOME 和示例数据，不读真实会话、不在局域网广播；两次运行生成的公钥指纹会不同。

```sh
scripts/capture-ui.sh /path/to/legacy/open-ipmsg /tmp/ipmsg-old
scripts/capture-ui.sh target/release/open-ipmsg /tmp/ipmsg-native
python3 scripts/compare-ui.py /tmp/ipmsg-old /tmp/ipmsg-native --out /tmp/ipmsg-fresh-diff
```
