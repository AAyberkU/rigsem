#!/bin/sh
# rigsem installer (macOS and Linux).
#   curl -fsSL https://raw.githubusercontent.com/AAyberkU/rigsem/main/install.sh | sh
# Downloads the latest GitHub release, checks its SHA-256, installs rigsem into
# ~/.local/bin. No sudo needed. Your shell startup files are never edited.
#
# Testing aid: RIGSEM_INSTALL_BASE_URL replaces the download base URL (the folder that
# holds the .tar.gz and the .sha256 file).

set -eu

repo='AAyberkU/rigsem'

os=$(uname -s)
case "$os" in
    Darwin)
        case $(uname -m) in
            arm64 | aarch64) target='aarch64-apple-darwin' ;;
            x86_64) target='x86_64-apple-darwin' ;;
            *)
                echo "rigsem: unsupported architecture '$(uname -m)' (macOS arm64 and x86_64 only)" >&2
                exit 1
                ;;
        esac
        ;;
    Linux)
        case $(uname -m) in
            x86_64 | amd64) target='x86_64-unknown-linux-gnu' ;;
            aarch64 | arm64) target='aarch64-unknown-linux-gnu' ;;
            *)
                echo "rigsem: unsupported architecture '$(uname -m)' (Linux x86_64 and aarch64 only); install with: cargo install rigsem" >&2
                exit 1
                ;;
        esac
        # The release binary is built against glibc 2.35. musl systems (Alpine) and older glibc
        # need a build from source.
        if ! command -v ldd >/dev/null 2>&1 || ! ldd --version 2>&1 | grep -qi -e glibc -e 'gnu libc'; then
            echo "rigsem: the Linux release binary needs glibc; install with: cargo install rigsem" >&2
            exit 1
        fi
        glibc=$(ldd --version 2>&1 | head -n 1 | grep -o '[0-9][0-9]*\.[0-9][0-9]*$' || true)
        if [ -n "$glibc" ] && [ "$(printf '%s\n2.35\n' "$glibc" | sort -t . -k 1,1n -k 2,2n | head -n 1)" != "2.35" ]; then
            echo "rigsem: the Linux release binary needs glibc 2.35 or newer (found $glibc); install with: cargo install rigsem" >&2
            exit 1
        fi
        ;;
    *)
        echo "rigsem: $os is not supported yet (Windows, macOS and Linux only)" >&2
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
if [ "$os" = "Darwin" ]; then xattr -d com.apple.quarantine "$dest.new" 2>/dev/null || true; fi
# Run it before it replaces anything. A 32-bit userland on a 64-bit kernel (Raspberry Pi OS
# 32-bit on a Pi 4 or 5) reports aarch64 but cannot run the aarch64 binary.
if ! version=$("$dest.new" --version 2>/dev/null); then
    rm -f "$dest.new"
    why=''
    if [ "$os" = "Linux" ] && [ "$(getconf LONG_BIT 2>/dev/null || echo 64)" = 32 ]; then
        why=' (this system has a 32-bit userland)'
    fi
    echo "rigsem: the downloaded $target binary does not run on this machine$why; nothing was installed. Install with: cargo install rigsem" >&2
    exit 1
fi
mv -f "$dest.new" "$dest"

echo "rigsem: installed $version at $dest"

case ":$PATH:" in
    *":$install_dir:"*) ;;
    *)
        case "${SHELL:-}" in
            */fish)
                echo "rigsem: $install_dir is not on your PATH. Run this once, then open a new terminal:"
                echo "fish_add_path ~/.local/bin"
                ;;
            *)
                case "${SHELL:-}" in
                    */zsh) rc='~/.zshrc' ;;
                    */bash) if [ "$os" = "Linux" ]; then rc='~/.bashrc'; else rc='~/.bash_profile'; fi ;;
                    *) rc='your shell startup file' ;;
                esac
                echo "rigsem: $install_dir is not on your PATH. Add this line to $rc, then open a new terminal:"
                echo "export PATH=\"\$HOME/.local/bin:\$PATH\""
                ;;
        esac
        ;;
esac
echo 'rigsem: run "rigsem doctor" to check your setup'
