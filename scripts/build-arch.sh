#!/usr/bin/env bash
# 用已编译好的 release 二进制打出 Arch Linux 包（.pkg.tar.zst）。
#
# 使用与安装包相同的 GPUI 二进制，不需要 Web 资源。
#   用法: scripts/build-arch.sh [--bin 路径] [--version 版本] [--pkgrel 打包修订号] [--out 输出目录]
#
# 在 root 下（容器/CI）会自动切到普通用户执行 makepkg —— makepkg 拒绝以 root 运行。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/open-ipmsg"
OUT="$ROOT/dist-packages"
VERSION=""
PKGREL=1

while [[ $# -gt 0 ]]; do
  case "$1" in
    --bin) BIN="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --pkgrel) PKGREL="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    -h|--help) sed -n '2,12p' "$0"; exit 0 ;;
    *) echo "未知参数: $1" >&2; exit 2 ;;
  esac
done

if [[ -z "$VERSION" ]]; then
  VERSION="$(awk -F '"' '/^version = / {print $2; exit}' "$ROOT/Cargo.toml")"
fi
[[ "$PKGREL" =~ ^[1-9][0-9]*(\.[0-9]+)?$ ]] || { echo "无效的打包修订号: $PKGREL" >&2; exit 2; }
[[ -x "$BIN" ]] || { echo "先执行 cargo build --release --locked" >&2; exit 1; }

# makepkg 不允许 root 执行：在容器里自动降权重跑一遍
if [[ "$(id -u)" -eq 0 ]]; then
  id builder &>/dev/null || useradd -m builder
  mkdir -p "$OUT"
  chown builder "$OUT"
  exec sudo -H -u builder "$0" --bin "$BIN" --version "$VERSION" --pkgrel "$PKGREL" --out "$OUT"
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

install -Dm755 "$BIN" "$WORK/open-ipmsg"
# 桌面文件按 app id 命名（= tauri.conf.json 的 identifier）。安装名与文件名必须一致：
# KDE 从 systemd scope（app-<appid>-<随机>.scope）反推 portal app id，而 scope 名来自
# .desktop 的 basename；若仍用旧名（open-ipmsg）会被解析成 ipmsg，安装版的 Wayland
# 全局热键就会被 portal 以 NotAllowed 拒绝并降级为禁用。详见 packaging/arch/PKGBUILD。
install -Dm644 "$ROOT/packaging/linux/io.github.open-ipmsg.app.desktop" \
  "$WORK/io.github.open-ipmsg.app.desktop"
for s in 32x32 128x128; do
  install -Dm644 "$ROOT/icons/$s.png" "$WORK/icons/$s.png"
done
install -Dm644 "$ROOT/icons/icon.png" "$WORK/icons/512x512.png"

cat > "$WORK/PKGBUILD" <<PKGEOF
# 由 scripts/build-arch.sh 生成：把已编译的二进制装进 Arch 包
pkgname=open-ipmsg
pkgver=$VERSION
pkgrel=$PKGREL
pkgdesc="局域网即时通讯客户端（IP Messenger 协议，UDP/TCP 2425）"
arch=('x86_64')
url="https://github.com/xspeed1989/open_ipmsg"
license=('MIT')
depends=('libxcb' 'libxkbcommon' 'libxkbcommon-x11' 'vulkan-icd-loader' 'ffmpeg')
optdepends=('xdg-desktop-portal: screenshots and Wayland shortcuts')
options=('!strip' '!debug')

# 文件就在 PKGBUILD 同级目录（本脚本准备好的临时构建目录），
# 没有 source 数组，因此用 startdir 而不是 srcdir
package() {
  install -Dm755 "\$startdir/open-ipmsg" "\$pkgdir/usr/bin/open-ipmsg"
  install -Dm644 "\$startdir/io.github.open-ipmsg.app.desktop" "\$pkgdir/usr/share/applications/io.github.open-ipmsg.app.desktop"
  for s in 32x32 128x128 512x512; do
    install -Dm644 "\$startdir/icons/\$s.png" \\
      "\$pkgdir/usr/share/icons/hicolor/\$s/apps/open-ipmsg.png"
  done
}
PKGEOF

cd "$WORK"
# --nodeps：这里只是把现成文件装进包里，不需要在构建机上装齐运行时依赖
makepkg -f --nodeps --noconfirm

mkdir -p "$OUT"
cp -f "$WORK"/*.pkg.tar.* "$OUT/"
echo "已生成："
ls -1 "$OUT"/*.pkg.tar.*
