#!/usr/bin/env bash
set -euo pipefail

# 生成可提交到 AUR（codex-plus-plus-bin）的 PKGBUILD 与 .SRCINFO。
# 使用 GitHub Release 预构建的 Arch .pkg.tar.zst 产物，无需在用户机器上编译 Rust。
# Usage: bash scripts/installer/linux/generate-aur-pkgbuild.sh <VERSION> [SHA256] [OUTPUT_DIR]

VERSION="${1:-}"
SHA256="${2:-SKIP}"
OUT_DIR="${3:-dist/aur}"
REPO="${GITHUB_REPOSITORY:-BigPizzaV3/CodexPlusPlus}"
EPOCH="1"
PKGREL="1"

if [ -z "$VERSION" ]; then
    echo "Usage: $0 <VERSION> [SHA256] [OUTPUT_DIR]" >&2
    exit 2
fi
VERSION="${VERSION#v}"
VERSION="${VERSION#V}"
PKGVER="${VERSION//-/_}"
TAG="v${VERSION}"
ASSET_NAME="CodexPlusPlus-${VERSION}-linux-x86_64.pkg.tar.zst"
ASSET_URL="https://github.com/${REPO}/releases/download/${TAG}/${ASSET_NAME}"

mkdir -p "$OUT_DIR"

cat > "$OUT_DIR/codex-plus-plus-bin.install" <<'EOF'
post_install() {
    command -v gtk-update-icon-cache >/dev/null && \
        gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor 2>/dev/null || true
    command -v update-desktop-database >/dev/null && \
        update-desktop-database -q /usr/share/applications 2>/dev/null || true
}

post_upgrade() {
    post_install
}

pre_remove() {
    if [ -r /usr/lib/codex-plus-plus/pre-uninstall.sh ]; then
        /bin/sh /usr/lib/codex-plus-plus/pre-uninstall.sh
    else
        echo "旧版安装包未带卸载钩子，请先在管理器中断开各 Agent 的本地网关。" >&2
    fi
}
EOF

cat > "$OUT_DIR/PKGBUILD" <<EOF
# Maintainer: BigPizzaV3 <237402563+BigPizzaV3@users.noreply.github.com>
pkgname=codex-plus-plus-bin
epoch=${EPOCH}
pkgver=${PKGVER}
pkgrel=${PKGREL}
pkgdesc="Configure and launch the official OpenAI Codex / ChatGPT desktop apps (prebuilt binary)"
arch=('x86_64')
url="https://github.com/${REPO}"
license=('AGPL-3.0-only')
depends=(
    'glib2'
    'gtk3'
    'webkit2gtk-4.1'
    'libsoup3'
    'openssl'
    'sqlite'
    'dbus'
    'alsa-lib'
    'libayatana-appindicator'
    'gcc-libs'
)
provides=('codex-plus-plus')
conflicts=('codex-plus-plus')
install=codex-plus-plus-bin.install
options=('!strip' '!debug')
source=("${ASSET_NAME}::${ASSET_URL}")
noextract=("${ASSET_NAME}")
sha256sums=('${SHA256}')

package() {
    bsdtar -xf "\${srcdir}/${ASSET_NAME}" -C "\${pkgdir}" --exclude='.BUILDINFO' --exclude='.INSTALL' --exclude='.MTREE' --exclude='.PKGINFO'
}
EOF

cat > "$OUT_DIR/.SRCINFO" <<EOF
pkgbase = codex-plus-plus-bin
	pkgdesc = Configure and launch the official OpenAI Codex / ChatGPT desktop apps (prebuilt binary)
	pkgver = ${PKGVER}
	pkgrel = ${PKGREL}
	epoch = ${EPOCH}
	url = https://github.com/${REPO}
	install = codex-plus-plus-bin.install
	arch = x86_64
	license = AGPL-3.0-only
	depends = glib2
	depends = gtk3
	depends = webkit2gtk-4.1
	depends = libsoup3
	depends = openssl
	depends = sqlite
	depends = dbus
	depends = alsa-lib
	depends = libayatana-appindicator
	depends = gcc-libs
	provides = codex-plus-plus
	conflicts = codex-plus-plus
	noextract = ${ASSET_NAME}
	options = !strip
	options = !debug
	source = ${ASSET_NAME}::${ASSET_URL}
	sha256sums = ${SHA256}

pkgname = codex-plus-plus-bin
EOF

echo "Generated AUR package metadata in ${OUT_DIR}/ (PKGBUILD, .SRCINFO, codex-plus-plus-bin.install)"
