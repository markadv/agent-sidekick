#!/bin/sh
# Installs the latest agent-sidekick release into ~/.local/bin.
# macOS and Linux, Apple Silicon or Intel, arm64 or x86_64.
set -eu

repo=https://github.com/markadv/agent-sidekick
bindir="$HOME/.local/bin"

latest=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$repo/releases/latest") || latest=
tag=${latest##*/}
case "$tag" in
  v[0-9]*) ;;
  *) echo "Could not find the latest release. Check your connection, or open $repo/releases" >&2; exit 1 ;;
esac
arch=$(uname -m | sed 's/arm64/aarch64/')
case "$(uname -s)" in
  Darwin) os=apple-darwin ;;
  Linux) os=unknown-linux-musl ;;
  *) echo "Unsupported system: $(uname -s). Use macOS or Linux; on Windows use install.ps1." >&2; exit 1 ;;
esac

name="agent-sidekick-$tag-$arch-$os"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

curl -fsSL -o "$tmp/$name.tar.gz" "$repo/releases/download/$tag/$name.tar.gz"
curl -fsSL -o "$tmp/$name.tar.gz.sha256" "$repo/releases/download/$tag/$name.tar.gz.sha256"
if command -v sha256sum >/dev/null 2>&1; then
  (cd "$tmp" && sha256sum -c "$name.tar.gz.sha256" >/dev/null)
else
  (cd "$tmp" && shasum -a 256 -c "$name.tar.gz.sha256" >/dev/null)
fi
tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
mkdir -p "$bindir"
install -m 755 "$tmp/$name/agent-sidekick" "$bindir/agent-sidekick"

echo "Installed agent-sidekick $tag to $bindir"
case ":$PATH:" in
  *":$bindir:"*) ;;
  *) case "${SHELL:-}" in */zsh) rc=.zshrc ;; *) if [ "$(uname -s)" = Darwin ]; then rc=.bash_profile; else rc=.bashrc; fi ;; esac
     echo "Not on your PATH yet. Run this, then open a new terminal:"
     echo "  echo 'export PATH=\"\$HOME/.local/bin:\$PATH\"' >> ~/$rc" ;;
esac
