#!/bin/sh
# rigsem installer (macOS).
#   curl -fsSL https://raw.githubusercontent.com/AAyberkU/rigsem/main/install.sh | sh
# Downloads the latest GitHub release, checks its SHA-256, installs rigsem into
# ~/.local/bin. No sudo needed. Your shell startup files are never edited.
#
# Testing aid: RIGSEM_INSTALL_BASE_URL replaces the download base URL (the folder that
# holds the .tar.gz and the .sha256 file).

set -eu

repo='AAyberkU/rigsem'

os=$(uname -s)
if [ "$os" = "Linux" ]; then
    echo "rigsem: there is no Linux release binary yet; install with: cargo install rigsem" >&2
    exit 1
fi
if [ "$os" != "Darwin" ]; then
    echo "rigsem: $os is not supported yet (Windows, macOS and Linux only)" >&2
    exit 1
fi

case $(uname -m) in
    arm64 | aarch64) target='aarch64-apple-darwin' ;;
    x86_64) target='x86_64-apple-darwin' ;;
    *)
        echo "rigsem: unsupported architecture '$(uname -m)' (macOS arm64 and x86_64 only)" >&2
        exit 1
        ;;
esac

asset="rigsem-$target.tar.gz"
base="${RIGSEM_INSTALL_BASE_URL:-https://github.com/$repo/releases/latest/download}"
install_dir="$HOME/.local/bin"

if command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 "$1" | cut -d ' ' -f 1; }
elif command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum "$1" | cut -d ' ' -f 1; }
else
    echo "rigsem: neither shasum nor sha256sum found" >&2
    exit 1
fi

tmp=$(mktemp -d "${TMPDIR:-/tmp}/rigsem-install.XXXXXX")
trap 'rm -rf "$tmp"' EXIT INT TERM HUP

echo "rigsem: downloading $asset"
curl -fsSL "$base/$asset" -o "$tmp/$asset"
curl -fsSL "$base/$asset.sha256" -o "$tmp/$asset.sha256"

expected=$(cut -d ' ' -f 1 "$tmp/$asset.sha256" | tr -d '[:space:]' | tr 'A-F' 'a-f')
actual=$(sha256 "$tmp/$asset")
if [ "$expected" != "$actual" ]; then
    echo "rigsem: SHA-256 mismatch (expected $expected, got $actual). Nothing was installed." >&2
    exit 1
fi

mkdir "$tmp/x"
tar -xzf "$tmp/$asset" -C "$tmp/x"
if [ ! -f "$tmp/x/rigsem" ]; then
    echo "rigsem: rigsem not found in the archive" >&2
    exit 1
fi

mkdir -p "$install_dir"
dest="$install_dir/rigsem"
# Copy next to the target, then rename: an already running rigsem keeps its old file.
cp "$tmp/x/rigsem" "$dest.new"
chmod 755 "$dest.new"
xattr -d com.apple.quarantine "$dest.new" 2>/dev/null || true
mv -f "$dest.new" "$dest"

echo "rigsem: installed $("$dest" --version) at $dest"

case ":$PATH:" in
    *":$install_dir:"*) ;;
    *)
        case "${SHELL:-}" in
            */zsh) rc='~/.zshrc' ;;
            */bash) rc='~/.bash_profile' ;;
            *) rc='your shell startup file' ;;
        esac
        echo "rigsem: $install_dir is not on your PATH. Add this line to $rc, then open a new terminal:"
        echo "export PATH=\"\$HOME/.local/bin:\$PATH\""
        ;;
esac
echo 'rigsem: run "rigsem doctor" to check your setup'
