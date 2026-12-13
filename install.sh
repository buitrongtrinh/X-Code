#!/bin/sh
# X-Code installer: downloads a prebuilt `x-code` + `xc` from GitHub Releases.
#
#   curl -fsSL https://raw.githubusercontent.com/buitrongtrinh/X-Code/main/install.sh | sh
#
# Environment variables:
#   XC_VERSION      release tag to install, e.g. v0.1.0 (default: latest)
#   XC_INSTALL_DIR  install directory (default: ~/.local/bin)
#   XC_BASE_URL     override the download base URL (mirrors, testing)
set -eu

REPO="buitrongtrinh/X-Code"
VERSION="${XC_VERSION:-latest}"
INSTALL_DIR="${XC_INSTALL_DIR:-$HOME/.local/bin}"

say() { printf '%s\n' "x-code-install: $*"; }
die() { say "error: $*" >&2; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || die "'$1' is required"; }

need uname
need mkdir
if command -v curl >/dev/null 2>&1; then
    fetch() { curl -fsSL "$1" -o "$2"; }
elif command -v wget >/dev/null 2>&1; then
    fetch() { wget -qO "$2" "$1"; }
else
    die "'curl' or 'wget' is required"
fi

case "$(uname -s)" in
    Linux) os="unknown-linux-musl"; ext="tar.gz"; bin_ext="" ;;
    Darwin) os="apple-darwin"; ext="tar.gz"; bin_ext="" ;;
    MINGW* | MSYS* | CYGWIN*) os="pc-windows-msvc"; ext="zip"; bin_ext=".exe" ;;
    *) die "unsupported OS: $(uname -s) (build from source: cargo install --path crates/x-code-cli)" ;;
esac
case "$(uname -m)" in
    x86_64 | amd64) arch="x86_64" ;;
    arm64 | aarch64) arch="aarch64" ;;
    *) die "unsupported architecture: $(uname -m)" ;;
esac
# Apple Silicon running a Rosetta shell still gets the native binary.
if [ "$os" = "apple-darwin" ] && [ "$arch" = "x86_64" ] \
    && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = "1" ]; then
    arch="aarch64"
fi

target="$arch-$os"
asset="x-code-$target.$ext"
if [ -n "${XC_BASE_URL:-}" ]; then
    base="$XC_BASE_URL"
elif [ "$VERSION" = "latest" ]; then
    base="https://github.com/$REPO/releases/latest/download"
else
    base="https://github.com/$REPO/releases/download/$VERSION"
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM

say "downloading $asset ($VERSION)"
fetch "$base/$asset" "$tmp/$asset" || die "download failed: $base/$asset"
fetch "$base/$asset.sha256" "$tmp/$asset.sha256" || die "checksum download failed"

expected="$(cut -d ' ' -f 1 < "$tmp/$asset.sha256")"
if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$tmp/$asset" | cut -d ' ' -f 1)"
elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$tmp/$asset" | cut -d ' ' -f 1)"
else
    die "'sha256sum' or 'shasum' is required to verify the download"
fi
[ "$expected" = "$actual" ] || die "checksum mismatch for $asset"

if [ "$ext" = "tar.gz" ]; then
    need tar
    tar -xzf "$tmp/$asset" -C "$tmp"
elif command -v unzip >/dev/null 2>&1; then
    unzip -q "$tmp/$asset" -d "$tmp"
elif command -v powershell.exe >/dev/null 2>&1; then
    win_zip="$(cygpath -w "$tmp/$asset")"
    win_tmp="$(cygpath -w "$tmp")"
    powershell.exe -NoProfile -Command "Expand-Archive -Force -LiteralPath '$win_zip' -DestinationPath '$win_tmp'"
else
    die "'unzip' or 'powershell.exe' is required to extract $asset"
fi

mkdir -p "$INSTALL_DIR"
for bin in x-code xc; do
    # Install via a temp file + rename so a running `x-code` is not corrupted.
    cp "$tmp/x-code-$target/$bin$bin_ext" "$INSTALL_DIR/.$bin$bin_ext.new"
    chmod 755 "$INSTALL_DIR/.$bin$bin_ext.new"
    mv -f "$INSTALL_DIR/.$bin$bin_ext.new" "$INSTALL_DIR/$bin$bin_ext"
done

say "installed $("$INSTALL_DIR/x-code$bin_ext" --version) to $INSTALL_DIR"
case ":$PATH:" in
    *":$INSTALL_DIR:"*) ;;
    *) say "note: $INSTALL_DIR is not on your PATH; add this to your shell profile:"
       say "  export PATH=\"$INSTALL_DIR:\$PATH\"" ;;
esac
