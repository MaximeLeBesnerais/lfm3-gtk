#!/bin/sh
# User-level installer for the LFM3 binary release. No root/sudo required.
#
# Usage (from an extracted lfm3-linux-x86_64 archive):
#   ./install.sh
#
# Environment overrides:
#   LFM3_RUNTIME   runtime directory (default: ~/.local/lib/lfm3)
#   XDG_BIN_HOME   user bin directory (default: ~/.local/bin)
#   XDG_DATA_HOME  user data directory (default: ~/.local/share)
set -eu

SRC=$(CDPATH= cd -P -- "$(dirname -- "$0")" && pwd)

abspath() {
    case "$1" in
        /*) printf '%s\n' "$1" ;;
        *) printf '%s/%s\n' "$(pwd)" "$1" ;;
    esac
}

HOME=${HOME:?HOME must be set}
RUNTIME=$(abspath "${LFM3_RUNTIME:-$HOME/.local/lib/lfm3}")
BIN=$(abspath "${XDG_BIN_HOME:-$HOME/.local/bin}")
DATA=$(abspath "${XDG_DATA_HOME:-$HOME/.local/share}")
APPLICATIONS="$DATA/applications"
RELEASES="$RUNTIME/releases"
CURRENT="$RUNTIME/current"

for required in lfm3-gtk lfm3-companion lfm3-ask lfm3-gtk.desktop \
    lfm3-companion.desktop packaging/lfm3.service.example VERSION LICENSE README.md; do
    if [ ! -e "$SRC/$required" ]; then
        echo "Release archive is missing $required" >&2
        exit 1
    fi
done
if [ ! -x "$SRC/lfm3-gtk" ] || [ ! -x "$SRC/lfm3-companion" ] || [ ! -x "$SRC/lfm3-ask" ]; then
    echo "Release binaries/wrappers are not executable" >&2
    exit 1
fi
if [ -e "$CURRENT" ] && [ ! -L "$CURRENT" ]; then
    echo "Refusing to replace non-symlink runtime path: $CURRENT" >&2
    exit 1
fi

TAG=$(tr -d '\r\n' < "$SRC/VERSION")
if [ -z "$TAG" ]; then
    echo "Release VERSION is empty" >&2
    exit 1
fi
SAFE_TAG=$(printf '%s' "$TAG" | tr -c 'A-Za-z0-9._-' '_')
if command -v sha256sum >/dev/null 2>&1; then
    HASH=$(sha256sum "$SRC/lfm3-gtk" | cut -d' ' -f1)
else
    HASH=$(python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$SRC/lfm3-gtk")
fi
KEY="$SAFE_TAG-$(printf '%s' "$HASH" | cut -c1-12)"
DEST="$RELEASES/$KEY"
PREVIOUS=""
if [ -L "$CURRENT" ]; then
    PREVIOUS=$(readlink -f -- "$CURRENT" 2>/dev/null || true)
fi

mkdir -p "$RELEASES" "$BIN" "$APPLICATIONS"
if [ "$(readlink -f -- "$SRC" 2>/dev/null || true)" != "$(readlink -f -- "$DEST" 2>/dev/null || true)" ]; then
    TMP="$RELEASES/.tmp-$KEY-$$"
    rm -rf "$TMP"
    mkdir -p "$TMP/packaging"
    cp -p "$SRC/lfm3-gtk" "$SRC/lfm3-companion" "$SRC/lfm3-ask" \
        "$SRC/lfm3-gtk.desktop" "$SRC/lfm3-companion.desktop" \
        "$SRC/VERSION" "$SRC/LICENSE" "$SRC/README.md" "$TMP/"
    cp -p "$SRC/packaging/lfm3.service.example" "$TMP/packaging/"
    for extra in download-models.py lfm3-auto-update lfm3-auto-update.service lfm3-auto-update.timer lfm3-gtk.service; do
        if [ -f "$SRC/packaging/$extra" ]; then
            cp -p "$SRC/packaging/$extra" "$TMP/packaging/"
        fi
    done
    if [ -f "$TMP/packaging/download-models.py" ]; then
        chmod 755 "$TMP/packaging/download-models.py"
    fi
    if [ -f "$TMP/packaging/lfm3-auto-update" ]; then
        chmod 755 "$TMP/packaging/lfm3-auto-update"
    fi
    if [ -f "$SRC/install.sh" ]; then
        cp -p "$SRC/install.sh" "$TMP/"
    fi
    chmod 755 "$TMP/lfm3-gtk" "$TMP/lfm3-companion" "$TMP/lfm3-ask"
    if [ -f "$TMP/install.sh" ]; then
        chmod 755 "$TMP/install.sh"
    fi
    if [ -e "$DEST" ]; then
        rm -rf "$DEST"
    fi
    mv "$TMP" "$DEST"
fi

link_atomic() {
    target=$1
    link=$2
    if [ -e "$link" ] && [ ! -L "$link" ]; then
        echo "Refusing to replace non-symlink $link" >&2
        exit 1
    fi
    tmp="$link.new.$$"
    rm -f "$tmp"
    ln -s "$target" "$tmp"
    mv -Tf "$tmp" "$link"
}

ATOMIC_LINK=$(mktemp "$RUNTIME/.current.new.XXXXXX")
rm -f "$ATOMIC_LINK"
ln -s "releases/$KEY" "$ATOMIC_LINK"
mv -Tf "$ATOMIC_LINK" "$CURRENT"

link_atomic "$CURRENT/lfm3-gtk" "$BIN/lfm3-gtk"
link_atomic "$CURRENT/lfm3-companion" "$BIN/lfm3-companion"
link_atomic "$CURRENT/lfm3-ask" "$BIN/lfm3-ask"
if [ -f "$CURRENT/packaging/lfm3-auto-update" ]; then
    link_atomic "$CURRENT/packaging/lfm3-auto-update" "$BIN/lfm3-auto-update"
fi

write_desktop() {
    template=$1
    output=$2
    exec_line=$3
    tmp="$output.new.$$"
    sed "s|^Exec=.*|Exec=\"$exec_line\"|" "$template" > "$tmp"
    chmod 644 "$tmp"
    mv -f "$tmp" "$output"
}
write_desktop "$CURRENT/lfm3-gtk.desktop" "$APPLICATIONS/lfm3-gtk.desktop" "$BIN/lfm3-gtk"
write_desktop "$CURRENT/lfm3-companion.desktop" "$APPLICATIONS/lfm3-companion.desktop" "$BIN/lfm3-companion"
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$APPLICATIONS" >/dev/null 2>&1 || true
fi

# Keep the current release plus one previous rollback target.
if [ -d "$RELEASES" ]; then
    KEEP_PREVIOUS=""
    case "$PREVIOUS" in
        "$RELEASES"/*) KEEP_PREVIOUS=$(basename -- "$PREVIOUS") ;;
    esac
    for child in "$RELEASES"/* "$RELEASES"/.[!.]*; do
        [ -d "$child" ] || continue
        name=$(basename -- "$child")
        case "$name" in
            "$KEY"|"$KEEP_PREVIOUS") continue ;;
            .tmp-*) rm -rf "$child" ;;
            *) rm -rf "$child" ;;
        esac
    done
fi

if [ -f "$CURRENT/packaging/download-models.py" ] && [ "${LFM3_SKIP_MODELS:-0}" != "1" ]; then
    echo "Checking LFM3 models (existing files are skipped)..."
    if ! python3 "$CURRENT/packaging/download-models.py" --quiet; then
        echo "Warning: model download did not complete; re-run $CURRENT/packaging/download-models.py" >&2
    fi
fi

echo "Installed LFM3 $TAG to $CURRENT"
echo "Launchers: $BIN/lfm3-gtk, $BIN/lfm3-companion, $BIN/lfm3-ask"
echo "Desktop entries updated in $APPLICATIONS"
