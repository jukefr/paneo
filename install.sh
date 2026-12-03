#!/usr/bin/env sh
set -eu

REPO="jukefr/paneo"
INSTALL_DIR="${PANEO_INSTALL_DIR:-${HOME}/.local/bin}"

os="$(uname -s)"
arch="$(uname -m)"

if [ "$os" != "Linux" ]; then
    echo "paneo currently supports Linux only (detected: $os)." >&2
    exit 1
fi

case "$arch" in
    x86_64|amd64) target="x86_64-unknown-linux-gnu" ;;
    *)
        echo "No prebuilt binary for $arch yet. Build from source instead:" >&2
        echo "  cargo install --git https://github.com/${REPO}.git --root ~/.local" >&2
        exit 1
        ;;
esac

if ! command -v curl >/dev/null 2>&1; then
    echo "error: curl is required to install paneo" >&2
    exit 1
fi

echo "Finding latest paneo release for ${target}..."
releases_json="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases")"
asset_url="$(
    printf '%s\n' "$releases_json" \
        | grep -o "https://github.com/${REPO}/releases/download/[^\"]*${target}\.tar\.gz" \
        | head -n 1 || true
)"

if [ -z "$asset_url" ]; then
    echo "error: could not find a ${target} release asset on GitHub" >&2
    exit 1
fi

tag="$(printf '%s' "$asset_url" | sed -n "s|.*/download/\([^/]*\)/.*|\1|p")"
tarball_name="$(basename "$asset_url")"
sums_url="$(dirname "$asset_url")/SHA256SUMS.txt"

tmp_dir="$(mktemp -d)"
trap 'rm -rf "$tmp_dir"' EXIT INT TERM

echo "Downloading paneo ${tag}..."
curl -fL --progress-bar "$asset_url" -o "${tmp_dir}/${tarball_name}"

if command -v sha256sum >/dev/null 2>&1 && curl -fsSL "$sums_url" -o "${tmp_dir}/SHA256SUMS.txt" 2>/dev/null; then
    (cd "$tmp_dir" && grep " ${tarball_name}\$" SHA256SUMS.txt | sha256sum -c - >/dev/null)
fi

tar -xzf "${tmp_dir}/${tarball_name}" -C "$tmp_dir"
bin_src="$(find "$tmp_dir" -maxdepth 2 -type f -name paneo | head -n 1)"
if [ -z "$bin_src" ]; then
    echo "error: paneo binary not found inside archive" >&2
    exit 1
fi

mkdir -p "$INSTALL_DIR"
# Atomic rename avoids ETXTBSY and triggers paneo's automatic live hot-reload if running.
tmp_dest="${INSTALL_DIR}/.paneo.new.$$"
cp "$bin_src" "$tmp_dest"
chmod 755 "$tmp_dest"
mv -f "$tmp_dest" "${INSTALL_DIR}/paneo"

echo "Installed $("${INSTALL_DIR}/paneo" --version) to ${INSTALL_DIR}/paneo"

case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
        echo ""
        echo "Add ${INSTALL_DIR} to your PATH to run \`paneo\` from anywhere:"
        echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
        ;;
esac

echo "Optional shell completions: paneo completions bash --install  (also supports zsh and fish)"
