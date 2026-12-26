# Linux packaging and support

## Supported Linux distributions

The `.deb` package dependencies explicitly target the **64-bit `time_t` (`t64`) transition** packages:
- `libglib2.0-0t64`
- `libgtk-3-0t64`
- `libssl3t64 (>= 3.0.0)`
- `libatspi2.0-0t64`
- `libasound2t64`
- `libayatana-appindicator3-1` or `libappindicator3-1` for the tray icon

### Verified & Tested Distributions:
- **Ubuntu 24.04 LTS (Noble Numbat)**: Primary CI verification baseline (`ubuntu-24.04` runner).
- **Debian 13 (Trixie)** / Debian Testing & Sid: Local development and live test baseline.

### Expected Compatible Distributions (预计兼容):
- **Linux Mint 22**: Compatible derivative based on Ubuntu 24.04.

### Incompatible Legacy Distributions:
The package is **not compatible with Ubuntu 22.04 LTS (Jammy) or Debian 12 (Bookworm)**:
their runtime repositories provide legacy non-t64 package names (`libglib2.0-0`, `libgtk-3-0`, `libssl3`, etc.) rather than the `t64` package names required by the debian control dependencies.

The Linux graphical application requires an active desktop session (X11 or Wayland); WSL2 requires WSLg or an X11 display server.

## Build

```bash
sudo apt-get update
sudo apt-get install -y build-essential curl git pkg-config libssl-dev \
  libsqlite3-dev libdbus-1-dev libglib2.0-dev libgtk-3-dev \
  libayatana-appindicator3-dev libjavascriptcoregtk-4.1-dev \
  libwebkit2gtk-4.1-dev libsoup-3.0-dev libz3-dev
cd apps/codex-plus-manager
npm ci
npm run vite:build
cd ../..
cargo build --release -p codex-plus-manager
bash scripts/installer/linux/build-deb.sh --package-only
```

The script reads the default version from
`apps/codex-plus-manager/package.json` using its absolute path, independent
of the calling directory. To supply a release version explicitly, pass it
after `--package-only`.
DEB and RPM encode the prerelease separator as `~`, so package managers upgrade
from `2.10.0~beta.1` to `2.10.0`. Release download names keep the original version.

```bash
sudo apt install ./dist/linux/codex-plus-plus_*.deb
dpkg -V codex-plus-plus
ldd /usr/bin/codex-plus-plus
```

The package contains exactly one executable, `/usr/bin/codex-plus-plus`.
The PR build workflow verifies Linux release compilation and `.deb` package generation via the `linux-deb` job in `.github/workflows/pr-build.yml`; the `linux-pacman` job there verifies the Arch package when the workflow is dispatched manually.

The CI build and package installation check is not a substitute for a manual GUI launch
test in a real desktop session.

## Uninstall

Quit Codex++ first. Each user who connected an Agent to the local gateway should
run the following command in their own desktop session, with their usual Codex++
environment and without sudo.

```bash
codex-plus-plus --codex-plus-uninstall-cleanup
```

Wait for the success message and check that the affected clients can connect
directly. If the command fails, check the Codex++ diagnostics, correct the
configuration or permissions and rerun it before removing the package. Keep the
manager closed until removal finishes. Opening it can reconnect the gateway.

Then remove the installed package with the matching command.

```bash
sudo apt remove codex-plus-plus
sudo dnf remove codex-plus-plus
sudo pacman -Rns codex-plus-plus
sudo pacman -Rns codex-plus-plus-bin  # AUR
```

The package removal hooks also run cleanup for the invoking user when sudo or
polkit provides their UID. System transactions without a user identity print
the manual cleanup command. On shared machines, run the user step for every
affected account before starting the system transaction.

## Arch Linux / pacman packages

Arch-based distributions (Arch Linux, Manjaro, CachyOS) build a pacman package from
the same artifacts as the `.deb`:

```bash
# 安装构建依赖（base-devel、webkit2gtk-4.1、node 等，调用 sudo pacman）
bash scripts/installer/linux/build-pacman.sh --deps-only

# 构建前端 + release 二进制，并用 makepkg 打包
bash scripts/installer/linux/build-pacman.sh [VERSION] [--epoch N] [--pkgrel N]

# 只打包：复用已有的前端产物和 target/release/codex-plus-plus
bash scripts/installer/linux/build-pacman.sh --package-only
```

The output is `dist/linux/codex-plus-plus-<epoch>:<pkgver>-<pkgrel>-<arch>.pkg.tar.zst` (default `epoch=1`, `pkgrel=1`, matching or superseding the outdated AUR `1:1.2.47-2` package under `vercmp` so `yay`/`paru` will not downgrade it):

```bash
sudo pacman -U dist/linux/codex-plus-plus-*.pkg.tar.zst
pacman -Q codex-plus-plus
```

Like the `.deb` script, it reads the default version from
`apps/codex-plus-manager/package.json` using its absolute path (so the calling
directory does not matter) and accepts an explicitly supplied version. Arch's
`pkgver` may not contain `-`, `:`, `/` or whitespace, so a version such as
`2.9.0-beta.1` is packaged as `2.9.0_beta.1` and the script warns about the rewrite.
`--epoch N` overrides the package epoch (default `1`) and `--pkgrel N` overrides the package revision (default `1`).

The package ships the same layout as the `.deb`: `/usr/bin/codex-plus-plus`, the
frontend build under `/usr/lib/codex-plus-plus/dist`, the desktop entry
`/usr/share/applications/codex-plus-plus.desktop`, a 512x512 hicolor icon, the
license under `/usr/share/licenses/codex-plus-plus/`, and README/CHANGELOG under
`/usr/share/doc/codex-plus-plus/`. Runtime dependencies are written into `.PKGINFO`
(`webkit2gtk-4.1`, `gtk3`, `libsoup3`, `openssl`, `sqlite`, `dbus`, `alsa-lib`,
`libayatana-appindicator`, `gcc-libs`); Arch has no separate `javascriptcoregtk`
package because JSCore comes with `webkit2gtk-4.1`, and `z3` is not a build
dependency of this repository.

The script verifies the package name/version/architecture, the file list (exactly
one executable, plus the desktop entry, icon and frontend entry point) and runs
`ldd` on the unpacked binary, failing if any library is `not found`. It does not
install the package itself; installation stays an explicit `pacman -U` step.

The `linux-pacman` jobs build the package in an official `archlinux:latest` container
(the same `build-pacman.sh` as local builds, run as a non-root user because `makepkg`
refuses root, with Rust dependency caching and a 45-minute timeout) and publish
`CodexPlusPlus-<version>-linux-x86_64.pkg.tar.zst` to the Release in `release-assets.yml`.
Pull requests and pushes to `main` do not build it; manually dispatching `pr-build.yml`
does and uploads it as a build artifact. Like the `.deb`, a failed pacman build does not
block a Release: rerun the missing platform with
`gh workflow run "Release assets" -f tag=vX.Y.Z -f platform=linux`.
