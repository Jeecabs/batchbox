#!/bin/sh
set -eu

REPO="${BATCHBOX_REPO:-Jeecabs/batchbox}"
INSTALL_DIR="${BATCHBOX_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${BATCHBOX_VERSION:-latest}"

uname_s=$(uname -s)
uname_m=$(uname -m)

case "$uname_s" in
  Darwin) os="apple-darwin" ;;
  Linux)  os="unknown-linux-gnu" ;;
  *)
    echo "Unsupported OS: $uname_s (build from source with: cargo install --git https://github.com/${REPO})" >&2
    exit 1
    ;;
esac

case "$uname_m" in
  arm64|aarch64) arch="aarch64" ;;
  x86_64|amd64)  arch="x86_64" ;;
  *)
    echo "Unsupported architecture: $uname_m (build from source with: cargo install --git https://github.com/${REPO})" >&2
    exit 1
    ;;
esac

target="${arch}-${os}"
archive="batchbox-${target}.tar.gz"

if [ "$VERSION" = "latest" ]; then
  base_url="https://github.com/${REPO}/releases/latest/download"
else
  case "$VERSION" in
    v*) tag="$VERSION" ;;
    *)  tag="v$VERSION" ;;
  esac
  base_url="https://github.com/${REPO}/releases/download/${tag}"
fi

dest="$INSTALL_DIR/batchbox"
if [ -L "$dest" ] || { [ -e "$dest" ] && [ ! -f "$dest" ]; }; then
  echo "Refusing to replace $dest. Update its target or set BATCHBOX_INSTALL_DIR." >&2
  exit 1
fi

# Stage on the destination filesystem so the final rename is atomic.
mkdir -p "$INSTALL_DIR"
tmpdir=$(mktemp -d "$INSTALL_DIR/.batchbox-install.XXXXXXXX")
trap 'rm -rf "$tmpdir"' EXIT
trap 'exit 1' HUP INT TERM

echo "Downloading ${archive} from ${base_url}..."
curl -fsSL "${base_url}/${archive}" -o "${tmpdir}/${archive}"
curl -fsSL "${base_url}/SHA256SUMS" -o "${tmpdir}/SHA256SUMS"

expected=$(awk -v file="$archive" '$2 == file || $2 == ("*" file) { print $1; exit }' "${tmpdir}/SHA256SUMS")
if [ -z "$expected" ]; then
  echo "Checksum entry for ${archive} not found in SHA256SUMS" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum "${tmpdir}/${archive}" | awk '{ print $1 }')
elif command -v shasum >/dev/null 2>&1; then
  actual=$(shasum -a 256 "${tmpdir}/${archive}" | awk '{ print $1 }')
else
  echo "Neither sha256sum nor shasum found; cannot verify download checksum" >&2
  exit 1
fi

if [ "$expected" != "$actual" ]; then
  echo "Checksum mismatch for ${archive}: expected ${expected}, got ${actual}" >&2
  exit 1
fi

candidate="$tmpdir/batchbox"
tar -xOzf "$tmpdir/$archive" batchbox > "$candidate"
chmod 755 "$candidate"
version=$("$candidate" --version)
case "$version" in
  "batchbox "[0-9]*) ;;
  *) echo "Unexpected binary version: $version" >&2; exit 1 ;;
esac
if [ "$VERSION" != latest ] && [ "$version" != "batchbox ${tag#v}" ]; then
  echo "Expected $tag, downloaded $version" >&2
  exit 1
fi

if [ -x "$dest" ] && cmp -s "$candidate" "$dest"; then
  echo "$version is already installed at $dest"
else
  mv -f "$candidate" "$dest"
  echo "Installed $version at $dest"
  echo "Restart your agent's Batchbox MCP server to use this version."
fi

case "$(command -v batchbox || true)" in
  "$dest") ;;
  "") echo "Add $INSTALL_DIR to PATH to run batchbox directly." ;;
  *) echo "Another batchbox comes first on PATH. Set your MCP command to $dest or adjust PATH." >&2 ;;
esac
