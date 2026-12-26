#!/usr/bin/env bash
set -euo pipefail

# Codex++ Fedora / RHEL / openSUSE .rpm 打包脚本
# Usage: bash scripts/installer/linux/build-rpm.sh [--package-only|--frontend-only|--rust-only|--deps-only] [VERSION]

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/../../.." && pwd)"
PROJECT_DIR="$REPO_DIR/apps/codex-plus-manager"
BUILD_DIR="$REPO_DIR/.linux-build"
RPM_TOPDIR="$BUILD_DIR/rpmbuild"
OUT_DIR="$REPO_DIR/dist/linux"
PACKAGE_NAME="codex-plus-plus"
RELEASE_NUM="1"
ACTION="all"
VERSION=""

for arg in "$@"; do
    case "$arg" in
        --package-only) ACTION="package" ;;
        --frontend-only) ACTION="frontend" ;;
        --rust-only) ACTION="rust" ;;
        --deps-only) ACTION="deps" ;;
        -h|--help)
            echo "Usage: $0 [--package-only|--frontend-only|--rust-only|--deps-only] [VERSION]"
            exit 0
            ;;
        --*) echo "error: unknown option $arg" >&2; exit 2 ;;
        *)
            if [ -n "$VERSION" ]; then echo "error: multiple VERSION arguments" >&2; exit 2; fi
            VERSION="$arg"
            ;;
    esac
done

if [ -z "$VERSION" ]; then
    if ! command -v node >/dev/null 2>&1; then
        echo "error: Node.js is required to read the default package version; supply VERSION explicitly" >&2
        exit 1
    fi
    VERSION="$(node -e 'const p = require(process.argv[1]); if (!p.version) process.exit(1); process.stdout.write(p.version)' "$PROJECT_DIR/package.json")"
fi
VERSION="${VERSION#v}"
VERSION="${VERSION#V}"
RPM_VERSION="${VERSION/-/~}"
RPM_VERSION="${RPM_VERSION//-/_}"
if ! [[ "$RPM_VERSION" =~ ^[0-9A-Za-z._+]+(~[0-9A-Za-z._+]+)?$ ]]; then
    echo "error: invalid RPM package version: $VERSION" >&2
    exit 1
fi

ARCH="$(uname -m)"
NODE_BIN="${NODE_BIN:-$(command -v node || true)}"

echo "=== Codex++ Linux .rpm 构建 ==="
echo "版本: ${RPM_VERSION}-${RELEASE_NUM}"
echo "架构: $ARCH"
echo "仓库: $REPO_DIR"

install_system_deps() {
    echo ">>> 安装 Fedora/RHEL 系统依赖..."
    local pkg_mgr="dnf"
    if ! command -v dnf >/dev/null 2>&1; then
        if command -v zypper >/dev/null 2>&1; then
            pkg_mgr="zypper"
        else
            echo "error: dnf or zypper is required to install RPM build dependencies" >&2
            exit 1
        fi
    fi
    if [ "$pkg_mgr" = "dnf" ]; then
        sudo dnf install -y \
            gcc gcc-c++ make pkgconf-pkg-config rpm-build desktop-file-utils \
            openssl-devel sqlite-devel dbus-devel glib2-devel gtk3-devel \
            webkit2gtk4.1-devel libsoup3-devel alsa-lib-devel libayatana-appindicator-gtk3-devel
    else
        sudo zypper --non-interactive install \
            gcc gcc-c++ make pkg-config rpm-build desktop-file-utils \
            libopenssl-devel sqlite3-devel dbus-1-devel glib2-devel gtk3-devel \
            webkit2gtk3-soup2-devel libsoup-devel alsa-devel
    fi
    echo ">>> 系统依赖安装完成"
}

install_rust() {
    if [ -f "$HOME/.cargo/env" ]; then . "$HOME/.cargo/env"; fi
    if command -v cargo >/dev/null 2>&1; then
        echo ">>> Rust 已安装: $(cargo --version)"
        return
    fi
    echo ">>> 安装 Rust toolchain (rustup)..."
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable --profile minimal
    . "$HOME/.cargo/env"
    echo ">>> Rust 安装完成: $(cargo --version)"
}

build_frontend() {
    echo ">>> 构建前端..."
    if [ -n "$NODE_BIN" ] && [ -x "$NODE_BIN" ]; then export PATH="$(dirname "$NODE_BIN"):$PATH"; fi
    if ! command -v npm >/dev/null 2>&1; then echo "error: npm is required (npm ci)" >&2; return 1; fi
    ( cd "$PROJECT_DIR" && npm ci && npm run vite:build )
    echo ">>> 前端构建完成"
}

build_rust() {
    echo ">>> 构建 Rust 二进制..."
    export PATH="$HOME/.cargo/bin:$PATH"
    ( cd "$REPO_DIR" && cargo build --release -p codex-plus-manager )
    echo ">>> Rust 构建完成"
}

package_rpm() {
    echo ">>> 打包 .rpm..."
    if ! command -v rpmbuild >/dev/null 2>&1; then
        echo "error: rpmbuild not found; install rpm-build first" >&2
        return 1
    fi
    local binary="$REPO_DIR/target/release/codex-plus-plus"
    local frontend="$PROJECT_DIR/dist/index.html"
    local icon_src="$PROJECT_DIR/src-tauri/icons/icon.png"
    if [ ! -x "$binary" ]; then
        echo "error: $binary 不存在，先执行 cargo build --release -p codex-plus-manager" >&2
        return 1
    fi
    if [ ! -f "$frontend" ]; then
        echo "error: $frontend 不存在，先执行 npm run vite:build" >&2
        return 1
    fi

    rm -rf "$RPM_TOPDIR"
    mkdir -p "$RPM_TOPDIR"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}
    mkdir -p "$OUT_DIR"

    cat > "$RPM_TOPDIR/SOURCES/${PACKAGE_NAME}.desktop" <<'EOF'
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

    cat > "$RPM_TOPDIR/SPECS/${PACKAGE_NAME}.spec" <<EOF
%global debug_package %{nil}
%global __brp_strip %{nil}

Name:           ${PACKAGE_NAME}
Version:        ${RPM_VERSION}
Release:        ${RELEASE_NUM}%{?dist}
Summary:        Configure and launch the official OpenAI Codex / ChatGPT desktop apps
License:        AGPL-3.0-only
URL:            https://github.com/BigPizzaV3/CodexPlusPlus
Requires:       gtk3
Requires:       webkit2gtk4.1
Requires:       libsoup3
Requires:       openssl-libs
Requires:       sqlite-libs
Requires:       dbus-libs
Requires:       alsa-lib
Requires:       libayatana-appindicator-gtk3

%description
Codex++ configures and launches OpenAI Codex / ChatGPT desktop apps.
It provides provider switching, protocol conversion, session management,
and UI enhancements via Chromium DevTools Protocol and a local helper service,
without modifying the official app.asar or installation directory.

%install
install -Dm755 "${binary}" "%{buildroot}/usr/bin/codex-plus-plus"
install -d "%{buildroot}/usr/lib/${PACKAGE_NAME}"
install -Dm644 "${SCRIPT_DIR}/pre-uninstall.sh" "%{buildroot}/usr/lib/${PACKAGE_NAME}/pre-uninstall.sh"
cp -r "${PROJECT_DIR}/dist" "%{buildroot}/usr/lib/${PACKAGE_NAME}/dist"
if [ -f "${icon_src}" ]; then
    install -Dm644 "${icon_src}" "%{buildroot}/usr/share/icons/hicolor/512x512/apps/${PACKAGE_NAME}.png"
fi
install -Dm644 "${RPM_TOPDIR}/SOURCES/${PACKAGE_NAME}.desktop" "%{buildroot}/usr/share/applications/${PACKAGE_NAME}.desktop"
install -Dm644 "${REPO_DIR}/README.md" "%{buildroot}/usr/share/doc/${PACKAGE_NAME}/README.md"
install -Dm644 "${REPO_DIR}/CHANGELOG.md" "%{buildroot}/usr/share/doc/${PACKAGE_NAME}/CHANGELOG.md"
install -Dm644 "${REPO_DIR}/LICENSE" "%{buildroot}/usr/share/licenses/${PACKAGE_NAME}/LICENSE"

%post
if [ -d /usr/share/icons/hicolor ]; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor 2>/dev/null || true
fi
if [ -d /usr/share/applications ]; then
    update-desktop-database -q /usr/share/applications 2>/dev/null || true
fi

%preun
if [ "\$1" -eq 0 ]; then
    /bin/sh /usr/lib/codex-plus-plus/pre-uninstall.sh || exit 1
fi

%postun
if [ -d /usr/share/icons/hicolor ]; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor 2>/dev/null || true
fi
if [ -d /usr/share/applications ]; then
    update-desktop-database -q /usr/share/applications 2>/dev/null || true
fi

%files
/usr/bin/codex-plus-plus
/usr/lib/${PACKAGE_NAME}/pre-uninstall.sh
/usr/lib/${PACKAGE_NAME}/dist
/usr/share/applications/${PACKAGE_NAME}.desktop
/usr/share/icons/hicolor/512x512/apps/${PACKAGE_NAME}.png
%doc /usr/share/doc/${PACKAGE_NAME}/README.md
%doc /usr/share/doc/${PACKAGE_NAME}/CHANGELOG.md
%license /usr/share/licenses/${PACKAGE_NAME}/LICENSE
EOF

    rpmbuild --define "_topdir ${RPM_TOPDIR}" -bb "${RPM_TOPDIR}/SPECS/${PACKAGE_NAME}.spec"

    local built
    built="$(find "${RPM_TOPDIR}/RPMS" -type f -name "${PACKAGE_NAME}-${RPM_VERSION}-*.rpm" -print -quit)"
    if [ -z "$built" ]; then
        echo "error: rpmbuild 没有产出 ${PACKAGE_NAME}-${RPM_VERSION}-*.rpm" >&2
        return 1
    fi
    local final="$OUT_DIR/$(basename "$built")"
    cp -f "$built" "$final"
    echo ">>> .rpm 构建完成: $final"
}

main() {
    case "$ACTION" in
        deps) install_system_deps; install_rust ;;
        frontend) build_frontend ;;
        rust) build_rust ;;
        package) package_rpm ;;
        all) install_system_deps; install_rust; build_frontend; build_rust; package_rpm ;;
    esac
}

main "$@"
