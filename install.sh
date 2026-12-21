#!/bin/sh
# Installs the latest agent-sidekick release into ~/.local/bin.
# macOS and Linux, Apple Silicon or Intel, arm64 or x86_64.
set -eu

repo=https://github.com/markadv/agent-sidekick
bindir="$HOME/.local/bin"

tag=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$repo/releases/latest" | sed 's|.*/||')
arch=$(uname -m | sed 's/arm64/aarch64/')
case "$(uname -s)" in
  Darwin) os=apple-darwin ;;
  Linux) os=unknown-linux-gnu ;;
  *) echo "Unsupported system: $(uname -s). Use macOS, Linux or WSL." >&2; exit 1 ;;
esac

name="agent-sidekick-$tag-$arch-$os"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

curl -fsSL "$repo/releases/download/$tag/$name.tar.gz" | tar -xz -C "$tmp"
mkdir -p "$bindir"
install -m 755 "$tmp/$name/agent-sidekick" "$bindir/agent-sidekick"

echo "Installed agent-sidekick $tag to $bindir"
case ":$PATH:" in
  *":$bindir:"*) ;;
  *) echo "Not on your PATH yet. Run this, then open a new terminal:"
     echo "  echo 'export PATH=\"\$HOME/.local/bin:\$PATH\"' >> ~/.zshrc" ;;
esac
