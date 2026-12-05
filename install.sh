#!/bin/sh
# Installs Stream Mixer: the OpenDeck plugin, and the OpenDeck Link helper
# that connects it to Firefox.
#
#   install.sh           download the latest release (no Rust needed)
#   install.sh --build   build the plugin from this checkout
#
# Needs no checkout unless building, so it can be run straight from GitHub:
#   curl -fsSL https://raw.githubusercontent.com/koconnorgit/opendeck-stream-mixer/main/install.sh | sh
set -e

REPO=koconnorgit/opendeck-stream-mixer
PLUGIN=io.github.koconnorgit.stream-mixer
LINK_REPO=koconnorgit/opendeck-link

BUILD=false
for arg in "$@"; do
    case "$arg" in
        --build) BUILD=true ;;
        -h | --help)
            sed -n '2,/^set -e/p' "$0" | sed '$d; s/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "install.sh: unknown option '$arg' (try --help)" >&2
            exit 1
            ;;
    esac
done

case "$(uname -m)" in
    x86_64) TARGET=x86_64-unknown-linux-gnu ;;
    aarch64 | arm64) TARGET=aarch64-unknown-linux-gnu ;;
    *)
        echo "install.sh: no build for $(uname -m); only x86_64 and aarch64 Linux" >&2
        exit 1
        ;;
esac

DEST="${XDG_CONFIG_HOME:-$HOME/.config}/opendeck/plugins/$PLUGIN.sdPlugin"
LINK_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/opendeck-link"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

latest() { # latest <repo> <file> <to>
    curl -fsSL -o "$3" "https://github.com/$1/releases/latest/download/$2"
}

# Put a file in place by rename, so a running copy is not overwritten in place.
place() { # place <from> <to>
    mkdir -p "$(dirname "$2")"
    cp "$1" "$2.new"
    mv "$2.new" "$2"
}

unpack() { # unpack <zip> <into>
    if command -v unzip >/dev/null; then
        unzip -q "$1" -d "$2"
    elif command -v bsdtar >/dev/null; then
        bsdtar -xf "$1" -C "$2"
    else
        python3 -m zipfile -e "$1" "$2"
    fi
}

if $BUILD; then
    cd "$(dirname "$0")"
    cargo build --release
    mkdir -p "$TMP/plugin"
    cp manifest.json LICENSE ./*.html "$TMP/plugin/"
    cp -r img "$TMP/plugin/"
    cp target/release/stream-mixer "$TMP/plugin/stream-mixer-$TARGET"
else
    echo "Downloading Stream Mixer…"
    latest "$REPO" "$PLUGIN.zip" "$TMP/plugin.zip"
    unpack "$TMP/plugin.zip" "$TMP"
    mv "$TMP/$PLUGIN.sdPlugin" "$TMP/plugin"
fi

(cd "$TMP/plugin" && find . -type f) | while read -r file; do
    place "$TMP/plugin/$file" "$DEST/$file"
done
chmod +x "$DEST"/stream-mixer-*
echo "Plugin installed to $DEST"

# The helper belongs to OpenDeck Link, which other plugins share; whichever
# installs last leaves the same file in the same place. The browser link is
# optional, so failing here doesn't fail the install.
echo "Downloading the OpenDeck Link helper…"
if latest "$LINK_REPO" "opendeck-link-host-$TARGET" "$TMP/host"; then
    chmod +x "$TMP/host"
    place "$TMP/host" "$LINK_DIR/opendeck-link-host"
    "$LINK_DIR/opendeck-link-host" install
else
    echo "Could not download the helper; tabs are identified without the browser until it is installed." >&2
    echo "See https://github.com/$LINK_REPO#install" >&2
fi

cat <<EOF

Two steps are left to you:
  1. Restart OpenDeck, or reload the plugin:
       opendeck --reload-plugin $PLUGIN.sdPlugin
  2. To identify each browser tab by its own address, install the OpenDeck Link
     extension in Firefox: open the .xpi from https://github.com/$LINK_REPO/releases/latest
EOF
