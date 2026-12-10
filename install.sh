#!/bin/sh
# Installs a prebuilt `ran` from GitHub Releases. No Rust toolchain needed.
#
#   curl -fsSL https://github.com/nora-release/Ran/releases/latest/download/install.sh | sh
#
# Environment:
#   RAN_VERSION      tag to install, e.g. v0.2.0 (default: the latest release)
#   RAN_INSTALL_DIR  where to put `ran` (default: $HOME/.local/bin)
#   RAN_DOWNLOAD_BASE  mirror of the releases download URL (default: GitHub)
set -eu

repo="nora-release/Ran"
install_dir="${RAN_INSTALL_DIR:-$HOME/.local/bin}"

say() { printf 'ran-install: %s\n' "$*" >&2; }
fail() { say "$*"; exit 1; }

need() { command -v "$1" >/dev/null 2>&1 || fail "needs '$1'"; }
need curl
need tar
need uname

case "$(uname -s)" in
  Darwin) os="apple-darwin" ;;
  Linux) os="unknown-linux-musl" ;;
  *) fail "no prebuilt ran for $(uname -s) yet; build it with: cargo install --git https://github.com/$repo ran-dev" ;;
esac

arch="$(uname -m)"
# A shell running under Rosetta reports x86_64 on Apple silicon: install the native build.
if [ "$os" = "apple-darwin" ] && [ "$arch" = "x86_64" ] \
  && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = "1" ]; then
  arch="arm64"
fi
case "$arch" in
  arm64 | aarch64) arch="aarch64" ;;
  x86_64 | amd64) arch="x86_64" ;;
  *) fail "no prebuilt ran for $arch" ;;
esac
target="$arch-$os"

tag="${RAN_VERSION:-}"
if [ -z "$tag" ]; then
  latest="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$repo/releases/latest")" \
    || fail "could not find the latest release"
  tag="${latest##*/}"
  case "$tag" in v*) ;; *) fail "no release published yet" ;; esac
fi

name="ran-$tag-$target"
base="${RAN_DOWNLOAD_BASE:-https://github.com/$repo/releases/download}/$tag"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM

say "downloading $name"
curl -fsSL -o "$tmp/$name.tar.gz" "$base/$name.tar.gz" || fail "no download at $base/$name.tar.gz"
curl -fsSL -o "$tmp/SHA256SUMS" "$base/SHA256SUMS" || fail "no checksums for $tag"

expected="$(grep " $name.tar.gz\$" "$tmp/SHA256SUMS" | cut -d' ' -f1)"
[ -n "$expected" ] || fail "$name.tar.gz is not in SHA256SUMS"
if command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "$tmp/$name.tar.gz" | cut -d' ' -f1)"
else
  actual="$(shasum -a 256 "$tmp/$name.tar.gz" | cut -d' ' -f1)"
fi
[ "$expected" = "$actual" ] || fail "checksum mismatch for $name.tar.gz"

tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
mkdir -p "$install_dir"
mv "$tmp/$name/ran" "$install_dir/ran"
chmod +x "$install_dir/ran"
say "installed $("$install_dir/ran" --version) to $install_dir/ran"

case ":$PATH:" in
  *":$install_dir:"*) ;;
  *) say "add $install_dir to your PATH to run 'ran'" ;;
esac
