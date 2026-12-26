#!/usr/bin/env bash
set -euo pipefail

# Codex++ Arch Linux / pacman 包构建脚本（Arch、Manjaro、CachyOS 等 Arch 系发行版）
# Usage: bash scripts/installer/linux/build-pacman.sh [--package-only|--frontend-only|--rust-only|--deps-only] [--epoch N] [--pkgrel N] [VERSION]
#       或分步执行下面的各个函数

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/../../.." && pwd)"
PROJECT_DIR="$REPO_DIR/apps/codex-plus-manager"
# 构建中间产物与 .deb 脚本共用 .linux-build，彼此不冲突
BUILD_DIR="$REPO_DIR/.linux-build"
PKGBUILD_DIR="$BUILD_DIR/pacman"
OUT_DIR="$REPO_DIR/dist/linux"
PACKAGE_NAME="codex-plus-plus"
MAINTAINER="BigPizzaV3 <237402563+BigPizzaV3@users.noreply.github.com>"
ACTION="all"
VERSION=""
# AUR 存在过时的同名旧包（1:1.2.47-2，带 epoch=1）；pacman/vercmp 中 epoch 优先级高于 pkgver/pkgrel，
# 因此默认设置 epoch=1、pkgrel=1（1:2.9.x-1 > 1:1.2.47-2），避免 yay/paru 误判降级，同时符合 Arch 规范。
EPOCH="1"
PKGREL="1"

while [ $# -gt 0 ]; do
    case "$1" in
        --package-only) ACTION="package" ;;
        --frontend-only) ACTION="frontend" ;;
        --rust-only) ACTION="rust" ;;
        --deps-only) ACTION="deps" ;;
        --epoch) EPOCH="${2:-}"; shift ;;
        --pkgrel) PKGREL="${2:-}"; shift ;;
        -h|--help)
            echo "Usage: $0 [--package-only|--frontend-only|--rust-only|--deps-only] [--epoch N] [--pkgrel N] [VERSION]"
            exit 0
            ;;
        --*) echo "error: unknown option $1" >&2; exit 2 ;;
        *)
            if [ -n "$VERSION" ]; then echo "error: multiple VERSION arguments" >&2; exit 2; fi
            VERSION="$1"
            ;;
    esac
    shift
done

if ! [[ "$EPOCH" =~ ^[0-9]+$ ]]; then
    echo "error: invalid epoch: $EPOCH" >&2
    exit 1
fi
if ! [[ "$PKGREL" =~ ^[0-9]+$ ]] || [ "$PKGREL" -lt 1 ]; then
    echo "error: invalid pkgrel: $PKGREL" >&2
    exit 1
fi

# 版本号：pkver 不允许 '-'、':'、'/'、空白和非 ASCII（makepkg 的 check_pkgver 会拒收），
# 所以 semver 预发布版本里的 '-' 统一写成 '_'。
if [ -z "$VERSION" ]; then
    if ! command -v node >/dev/null 2>&1; then
        echo "error: Node.js is required to read the default package version; supply VERSION explicitly" >&2
        exit 1
    fi
    VERSION="$(node -e 'const p = require(process.argv[1]); if (!p.version) process.exit(1); process.stdout.write(p.version)' "$PROJECT_DIR/package.json")"
fi
VERSION="${VERSION#v}"
if [ -z "$VERSION" ]; then
    echo "error: empty version" >&2
    exit 1
fi
if [[ "$VERSION" == *-* ]]; then
    normalized="${VERSION//-/_}"
    echo "warning: pkgver 不能包含 '-'，$VERSION 改为 $normalized" >&2
    VERSION="$normalized"
fi
if ! [[ "$VERSION" =~ ^[0-9A-Za-z._+]+$ ]]; then
    echo "error: invalid Arch package version: $VERSION" >&2
    exit 1
fi

if [ "$EPOCH" -gt 0 ]; then
    FULL_VER="${EPOCH}:${VERSION}-${PKGREL}"
else
    FULL_VER="${VERSION}-${PKGREL}"
fi

ARCH="$(uname -m)"
NODE_BIN="${NODE_BIN:-$(command -v node || true)}"
PNPM_BIN="${PNPM_BIN:-$(command -v pnpm || true)}"
# 随包声明的直接运行依赖（对应 .deb 的 Depends）。Arch 没有独立的 javascriptcoregtk 包，
# JSCore 由 webkit2gtk-4.1 带入；z3 不在 Cargo.lock 里，不再声明。
DEPENDS=(glib2 gtk3 webkit2gtk-4.1 libsoup3 openssl sqlite dbus alsa-lib libayatana-appindicator gcc-libs)

echo "=== Codex++ Arch Linux (pacman) 构建 ==="
echo "版本: $FULL_VER"
echo "架构: $ARCH"
echo "仓库: $REPO_DIR"

# ── 0. 基础检查 ─────────────────────────────────────────────
require_makepkg() {
    if ! command -v makepkg >/dev/null 2>&1 || ! command -v pacman >/dev/null 2>&1; then
        echo "error: makepkg/pacman not found; this script only runs on Arch-based distributions" >&2
        exit 1
    fi
}

# ── 1. 安装系统依赖（需要 sudo）───────────────────────────────
install_system_deps() {
    echo ">>> 安装系统依赖..."
    require_makepkg
    # base-devel 提供 makepkg 需要的编译工具链；Rust 走 rustup 或 pacman 自带的 cargo。
    # DEPENDS 是包的运行依赖，makepkg 打包前会逐个检查，这里一并装上：
    # 少了 dbus 编译不了 libdbus-sys，少了 alsa-lib 打包时会报 Missing dependencies。
    sudo pacman -S --needed --noconfirm \
        base-devel pkgconf nodejs npm "${DEPENDS[@]}"
    echo ">>> 系统依赖安装完成"
}

# ── 2. 构建前端 ──────────────────────────────────────────────
build_frontend() {
    echo ">>> 构建前端..."
    if [ -n "$NODE_BIN" ] && [ -x "$NODE_BIN" ]; then export PATH="$(dirname "$NODE_BIN"):$PATH"; fi
    if ! command -v npm >/dev/null 2>&1; then echo "error: npm is required (npm ci)" >&2; return 1; fi
    ( cd "$PROJECT_DIR" && npm ci && npm run vite:build )
    echo ">>> 前端构建完成"
}

# ── 3. 构建 Rust 二进制 ──────────────────────────────────────
build_rust() {
    echo ">>> 构建 Rust 二进制..."
    export PATH="$HOME/.cargo/bin:$PATH"
    ( cd "$REPO_DIR" && cargo build --release -p codex-plus-manager )
    echo ">>> Rust 构建完成"
}

# ── 4. 生成 PKGBUILD ────────────────────────────────────────
generate_pkgbuild() {
    mkdir -p "$PKGBUILD_DIR"
    # makepkg 会在 PKGBUILD 目录里生成 src/ pkg/ 和最终包文件，先清掉上一次的中间产物
    rm -rf "$PKGBUILD_DIR/src" "$PKGBUILD_DIR/pkg"
    rm -f "$PKGBUILD_DIR/${PACKAGE_NAME}"-*.pkg.tar.*

    cat > "$PKGBUILD_DIR/codex-plus-plus.install" <<'EOF'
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
    /bin/sh /usr/lib/codex-plus-plus/pre-uninstall.sh
}
EOF

    local epoch_line=""
    if [ "$EPOCH" -gt 0 ]; then
        epoch_line="epoch=${EPOCH}"$'\n'
    fi

    cat > "$PKGBUILD_DIR/PKGBUILD" <<EOF
# 由 scripts/installer/linux/build-pacman.sh 生成，不要手工修改。
pkgname=${PACKAGE_NAME}
${epoch_line}pkgver=${VERSION}
pkgrel=${PKGREL}
pkgdesc="Codex++ 用于配置并启动 OpenAI Codex / ChatGPT 桌面应用"
arch=('${ARCH}')
url="https://github.com/BigPizzaV3/CodexPlusPlus"
license=('AGPL-3.0-only')
depends=($(printf "'%s' " "${DEPENDS[@]}"))
install=${PACKAGE_NAME}.install
# !strip：保持与 .deb 产物一致的二进制内容；!debug：本地构建不需要拆分调试包
options=('!strip' '!debug')

package() {
    install -Dm755 "${REPO_DIR}/target/release/codex-plus-plus" "\$pkgdir/usr/bin/codex-plus-plus"

    # 前端产物随包安装，目录布局与 .deb 保持一致（/usr/lib/codex-plus-plus/dist）
    install -d "\$pkgdir/usr/lib/codex-plus-plus"
    install -Dm644 "${SCRIPT_DIR}/pre-uninstall.sh" "\$pkgdir/usr/lib/codex-plus-plus/pre-uninstall.sh"
    cp -r "${PROJECT_DIR}/dist" "\$pkgdir/usr/lib/codex-plus-plus/dist"

    install -Dm644 "${PROJECT_DIR}/src-tauri/icons/icon.png" \
        "\$pkgdir/usr/share/icons/hicolor/512x512/apps/codex-plus-plus.png"

    install -Dm644 "${PKGBUILD_DIR}/codex-plus-plus.desktop" \
        "\$pkgdir/usr/share/applications/codex-plus-plus.desktop"

    install -Dm644 "${REPO_DIR}/LICENSE" "\$pkgdir/usr/share/licenses/codex-plus-plus/LICENSE"
    install -Dm644 "${REPO_DIR}/README.md" "\$pkgdir/usr/share/doc/codex-plus-plus/README.md"
    install -Dm644 "${REPO_DIR}/CHANGELOG.md" "\$pkgdir/usr/share/doc/codex-plus-plus/CHANGELOG.md"
}
EOF

    cat > "$PKGBUILD_DIR/codex-plus-plus.desktop" <<'EOF'
[Desktop Entry]
Name=Codex++
Comment=Configure and launch the official Codex desktop app
Exec=codex-plus-plus %u
Icon=codex-plus-plus
Type=Application
Categories=Development;Utility;
Terminal=false
StartupNotify=true
MimeType=x-scheme-handler/codexplusplus;x-scheme-handler/dreamskin;
EOF
}

# ── 5. 用 makepkg 打包 ───────────────────────────────────────
package_pacman() {
    echo ">>> 打包 pacman 包..."
    require_makepkg

    local binary="$REPO_DIR/target/release/codex-plus-plus"
    local frontend="$PROJECT_DIR/dist/index.html"
    if [ ! -x "$binary" ]; then
        echo "error: $binary 不存在，先执行 cargo build --release -p codex-plus-manager（或去掉 --package-only）" >&2
        return 1
    fi
    if [ ! -f "$frontend" ]; then
        echo "error: $frontend 不存在，先执行 npm run vite:build（或去掉 --package-only）" >&2
        return 1
    fi
    if [ ! -f "$PROJECT_DIR/src-tauri/icons/icon.png" ]; then
        echo "error: 缺少图标 $PROJECT_DIR/src-tauri/icons/icon.png" >&2
        return 1
    fi

    generate_pkgbuild

    # PACKAGER 只影响 .PKGINFO 的 packager 字段；makepkg 不接受 root 运行
    ( cd "$PKGBUILD_DIR" && PACKAGER="$MAINTAINER" makepkg -f --nocheck )
    echo ">>> makepkg 完成"
}

# ── 6. 收集并校验产物 ────────────────────────────────────────
verify_package() {
    echo ">>> 校验 pacman 包..."
    local built
    built="$(find "$PKGBUILD_DIR" -maxdepth 1 -name "${PACKAGE_NAME}-${FULL_VER}-*.pkg.tar.*" -print -quit)"
    if [ -z "$built" ]; then
        echo "error: makepkg 没有产出 ${PACKAGE_NAME}-${FULL_VER}-*.pkg.tar.*" >&2
        return 1
    fi

    mkdir -p "$OUT_DIR"
    local final="$OUT_DIR/$(basename "$built")"
    cp -f "$built" "$final"

    # 元数据：包名、版本、架构、依赖
    local info
    info="$(LC_ALL=C pacman -Qip "$final")"
    sed -n '1,20p' <<<"$info"
    test "$(awk -F': ' '/^Name/ {print $2}' <<<"$info")" = "$PACKAGE_NAME"
    test "$(awk -F': ' '/^Version/ {print $2}' <<<"$info")" = "${FULL_VER}"
    test "$(awk -F': ' '/^Architecture/ {print $2}' <<<"$info")" = "$ARCH"

    # 文件清单：必须恰好一个可执行文件，且带桌面项与图标
    local files
    files="$(pacman -Qplq "$final")"
    grep -qxF "/usr/bin/codex-plus-plus" <<<"$files"
    grep -qxF "/usr/share/applications/codex-plus-plus.desktop" <<<"$files"
    grep -qxF "/usr/share/icons/hicolor/512x512/apps/codex-plus-plus.png" <<<"$files"
    grep -qxF "/usr/lib/codex-plus-plus/dist/index.html" <<<"$files"
    grep -qxF "/usr/lib/codex-plus-plus/pre-uninstall.sh" <<<"$files"
    if grep -qxF "/usr/bin/codex-plus-plus-manager" <<<"$files"; then
        echo "error: 包里多出了 codex-plus-plus-manager" >&2
        return 1
    fi

    # 动态库依赖：解包后对二进制跑 ldd，不能有 not found
    local extract
    extract="$(mktemp -d)"
    bsdtar -xf "$final" -C "$extract"
    local libraries
    if ! libraries="$(LC_ALL=C ldd "$extract/usr/bin/codex-plus-plus" 2>&1)" || [[ "$libraries" == *"not found"* ]]; then
        echo "error: 二进制动态库检查失败：" >&2
        printf '%s\n' "$libraries" >&2
        rm -rf "$extract"
        return 1
    fi
    rm -rf "$extract"

    echo ">>> 校验通过: $final"
}

# ── 主流程 ─────────────────────────────────────────────────
main() {
    case "$ACTION" in
        deps) install_system_deps ;;
        frontend) build_frontend ;;
        rust) build_rust ;;
        package) package_pacman; verify_package ;;
        all) install_system_deps; build_frontend; build_rust; package_pacman; verify_package ;;
    esac

    echo ""
    echo "=== 完成 ==="
    if [ "$ACTION" = "package" ] || [ "$ACTION" = "all" ]; then
        local pkg_file="$OUT_DIR/${PACKAGE_NAME}-${FULL_VER}-${ARCH}.pkg.tar.zst"
        echo "包路径: $pkg_file"
        echo "安装命令: sudo pacman -U --noconfirm $pkg_file"
        echo "卸载命令: codex-plus-plus --codex-plus-uninstall-cleanup && sudo pacman -Rns $PACKAGE_NAME"
    fi
}

main "$@"
