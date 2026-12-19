#!/usr/bin/env bash
set -euo pipefail

REPO="PocketRisu/PocketRisu"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$SCRIPT_DIR"

info()  { printf '\033[1;34m[INFO]\033[0m  %s\n' "$*"; }
warn()  { printf '\033[1;33m[WARN]\033[0m  %s\n' "$*"; }
error() { printf '\033[1;31m[ERROR]\033[0m %s\n' "$*"; exit 1; }

error "Automatic update is unavailable until release authenticity verification is supported. Install the latest release manually."

# ── Check current version ─────────────────────────────────────────────────────

CURRENT=""
if [ -f .installed-version ]; then
    CURRENT=$(cat .installed-version)
fi

if [ -z "$CURRENT" ]; then
    # Fallback: read from package.json
    CURRENT="v$(node -e "console.log(require('./package.json').version)" 2>/dev/null || echo "unknown")"
fi

info "Current version: $CURRENT"

# ── Fetch latest release ───────────────────────────────────────────────────────

info "Checking for updates..."
RELEASE_JSON=$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" 2>/dev/null \
    || wget -qO- "https://api.github.com/repos/$REPO/releases/latest" 2>/dev/null) \
    || error "Failed to fetch release info."

LATEST=$(echo "$RELEASE_JSON" | grep -o '"tag_name":[[:space:]]*"[^"]*"' | head -1 | cut -d'"' -f4)
[ -n "$LATEST" ] || error "Could not determine latest version."
[[ "$LATEST" =~ ^v[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z._-]+)?$ ]] || error "Invalid release tag: $LATEST"

if [ "$CURRENT" = "$LATEST" ]; then
    info "Already up to date ($CURRENT)."
    exit 0
fi

info "New version available: $LATEST"

# ── Confirm ────────────────────────────────────────────────────────────────────

printf "Update from %s to %s? [Y/n]: " "$CURRENT" "$LATEST"
read -r answer
if [ "$answer" = "n" ] || [ "$answer" = "N" ]; then
    info "Aborted."
    exit 0
fi

# save/ is never touched below, so it is not copied: putting an early copy
# back at the end dropped whatever a running server wrote in the meantime.
TMP_DIR=$(mktemp -d)
chmod 700 "$TMP_DIR"
SSL_BACKUP_DIR=""
trap 'rm -rf -- "$TMP_DIR"; if [ -n "$SSL_BACKUP_DIR" ] && [ -d "$SSL_BACKUP_DIR" ]; then warn "Your SSL certificates are kept in $SSL_BACKUP_DIR"; fi' EXIT

# ── Archive & custom path validation helpers ───────────────────────────────────

verify_tarball() {
    local archive="$1"
    local entry line mode
    tar -tzf "$archive" > "$TMP_DIR/tar-paths" || error "Failed to inspect release archive."
    [ -s "$TMP_DIR/tar-paths" ] || error "Release archive is empty."

    while IFS= read -r entry; do
        [ -n "$entry" ] || continue
        if printf '%s' "$entry" | LC_ALL=C grep -q '[[:cntrl:]]'; then
            error "Unsafe control character in archive path."
        fi
        case "$entry" in
            /*|*\\*)
                error "Unsafe archive entry path: $entry"
                ;;
            ..|../*|*/..|*/../*)
                error "Unsafe archive traversal path: $entry"
                ;;
        esac
    done < "$TMP_DIR/tar-paths"

    tar -tvzf "$archive" > "$TMP_DIR/tar-listing" || error "Failed to inspect release archive entries."
    while IFS= read -r line; do
        [ -n "$line" ] || continue
        mode="${line:0:1}"
        case "$mode" in
            -|d) ;;
            *)
                error "Unsafe archive entry type ($mode): $line"
                ;;
        esac
    done < "$TMP_DIR/tar-listing"
}

resolve_custom_keep_entry() {
    local marker_file="$1"
    [ -f "$marker_file" ] && [ ! -L "$marker_file" ] || return 0
    # Reject files containing NUL bytes
    if [ "$(wc -c < "$marker_file")" -ne "$(tr -d '\0' < "$marker_file" | wc -c)" ]; then
        return 0
    fi
    local raw
    raw=$(cat -- "$marker_file")
    raw="${raw%$'\r'}"
    [ -n "$raw" ] || return 0
    # Reject control characters (including multi-line markers or embedded CR)
    case "$raw" in
        *$'\n'*|*$'\r'*) return 0 ;;
    esac
    if printf '%s' "$raw" | LC_ALL=C grep -q '[[:cntrl:]]'; then
        return 0
    fi
    # Require an absolute POSIX path without backslashes or '..' segments
    case "$raw" in
        /*) ;;
        *) return 0 ;;
    esac
    case "$raw" in
        *\\*) return 0 ;;
        ..|../*|*/..|*/../*) return 0 ;;
    esac
    while [ "$raw" != "/" ] && [ "${raw%/}" != "$raw" ]; do
        raw="${raw%/}"
    done

    local root_real
    root_real=$(cd "$SCRIPT_DIR" && pwd -P) || return 0

    # Walk up to deepest existing ancestor to resolve symlinks safely
    local cur="$raw"
    local tail=""
    local hops=0
    while [ ! -e "$cur" ] && [ ! -L "$cur" ]; do
        local parent base
        parent=$(dirname -- "$cur")
        if [ "$parent" = "$cur" ] || [ "$hops" -ge 128 ]; then
            return 0
        fi
        base=$(basename -- "$cur")
        tail="${tail:+/$tail}"
        tail="$base$tail"
        cur="$parent"
        hops=$((hops + 1))
    done
    if [ -L "$cur" ]; then
        return 0
    fi

    local cur_real
    if [ -d "$cur" ]; then
        cur_real=$(cd "$cur" 2>/dev/null && pwd -P) || return 0
    else
        local cur_dir cur_base
        cur_dir=$(cd "$(dirname -- "$cur")" 2>/dev/null && pwd -P) || return 0
        cur_base=$(basename -- "$cur")
        cur_real="$cur_dir/$cur_base"
    fi

    local target_real="$cur_real"
    if [ -n "$tail" ]; then
        target_real="${cur_real%/}/$tail"
    fi

    # Both canonical real path and lexical path must stay strictly inside SCRIPT_DIR
    local prefix="${root_real%/}/"
    local lex_prefix="${SCRIPT_DIR%/}/"
    case "$target_real" in
        "$prefix"*) ;;
        *) return 0 ;;
    esac
    case "$raw" in
        "$lex_prefix"*) ;;
        *) return 0 ;;
    esac

    local rel top top_lower lex_rel lex_top lex_top_lower
    rel="${target_real#"$prefix"}"
    top="${rel%%/*}"
    lex_rel="${raw#"$lex_prefix"}"
    lex_top="${lex_rel%%/*}"
    [ -n "$top" ] && [ "$top" = "$lex_top" ] || return 0

    top_lower=$(printf '%s' "$top" | tr '[:upper:]' '[:lower:]')
    case "$top_lower" in
        .|..|save|server|dist|scripts|bin|node_modules|.update-tmp|.git|.installed-version|.installed-manifest)
            return 0
            ;;
    esac
    lex_top_lower=$(printf '%s' "$lex_top" | tr '[:upper:]' '[:lower:]')
    case "$lex_top_lower" in
        .|..|save|server|dist|scripts|bin|node_modules|.update-tmp|.git|.installed-version|.installed-manifest)
            return 0
            ;;
    esac
    printf '%s\n' "$top"
}

# ── Download and extract ───────────────────────────────────────────────────────

TARBALL_URL="https://github.com/$REPO/archive/refs/tags/$LATEST.tar.gz"

info "Downloading $LATEST..."
if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$TARBALL_URL" -o "$TMP_DIR/release.tar.gz"
else
    wget -qO "$TMP_DIR/release.tar.gz" "$TARBALL_URL"
fi

info "Verifying archive..."
verify_tarball "$TMP_DIR/release.tar.gz"

info "Extracting..."
tar -xzf "$TMP_DIR/release.tar.gz" -C "$TMP_DIR"
# Match both PocketRisu-* (current) and Risuai-NodeOnly-* (legacy repo name)
# in case an older script encounters a redirected source archive.
# Use find rather than ls: ls exits non-zero when one branch has no match,
# which `set -euo pipefail` would propagate and abort the script.
EXTRACTED_DIR=$(find "$TMP_DIR" -maxdepth 1 -type d \
    \( -name 'PocketRisu-*' -o -name 'Risuai-NodeOnly-*' \) \
    -print -quit)
[ -d "$EXTRACTED_DIR" ] || error "Extraction failed."

# Keep the SSL certificate folder OUTSIDE TMP_DIR so a failure before mv does
# not delete user certificates when EXIT cleans up TMP_DIR.
SSL_CERT_DIR="server/node/ssl/certificate"
if [ -d "$SCRIPT_DIR/$SSL_CERT_DIR" ] && [ ! -L "$SCRIPT_DIR/$SSL_CERT_DIR" ]; then
    info "Keeping SSL certificates..."
    SSL_BACKUP_DIR=$(mktemp -d "$SCRIPT_DIR/.pocketrisu-ssl-backup-XXXXXX")
    chmod 700 "$SSL_BACKUP_DIR"
    cp -Rp -- "$SCRIPT_DIR/$SSL_CERT_DIR" "$SSL_BACKUP_DIR/certificate"
fi

# ── Replace files (preserve save/ and user files) ──────────────────────────────

info "Updating files..."

# Only entries the app shipped may be removed: entries present in the new
# package, plus entries recorded in .installed-manifest (shipped by a previous
# release but since removed). Anything else is a user file — leave it alone.
MANIFEST_FILE="$SCRIPT_DIR/.installed-manifest"
is_managed() {
    [ -e "$EXTRACTED_DIR/$1" ] && return 0
    in_manifest "$1" && return 0
    return 1
}
in_manifest() {
    [ -f "$MANIFEST_FILE" ] && grep -Fxq -- "$1" "$MANIFEST_FILE"
}

CUSTOM_KEEP_BACKUP=$(resolve_custom_keep_entry "$SCRIPT_DIR/save/__backup_path")
CUSTOM_KEEP_INLAY=$(resolve_custom_keep_entry "$SCRIPT_DIR/save/__inlay_path")
is_custom_keep() {
    [ -n "$CUSTOM_KEEP_BACKUP" ] && [ "$1" = "$CUSTOM_KEEP_BACKUP" ] && return 0
    [ -n "$CUSTOM_KEEP_INLAY" ] && [ "$1" = "$CUSTOM_KEEP_INLAY" ] && return 0
    return 1
}

# A user file whose name collides with an entry the new release introduces
# would be overwritten below — evacuate it to backups/ instead of losing it.
# Only decidable when a previous manifest exists.
CONFLICT_DIR="$SCRIPT_DIR/backups/update-conflict-$LATEST"

# Capture the new package's top-level listing before entries are moved out
ls -A -- "$EXTRACTED_DIR" > "$TMP_DIR/new-manifest"

while IFS= read -r -d '' entry; do
    name=$(basename -- "$entry")
    case "$name" in
        save|backups|.installed-version|.installed-manifest|.pocketrisu-ssl-backup-*) continue ;;
    esac
    if is_custom_keep "$name"; then
        info "Preserving custom data directory: $name"
        continue
    fi
    if ! is_managed "$name"; then
        info "Preserving user file: $name"
        continue
    fi
    if [ -f "$MANIFEST_FILE" ] && ! in_manifest "$name" && [ -e "$EXTRACTED_DIR/$name" ]; then
        warn "User file \"$name\" collides with a new app file — moving it to backups/update-conflict-$LATEST/"
        mkdir -p "$CONFLICT_DIR"
        # A retried update may have evacuated the same name before — never overwrite
        dest="$CONFLICT_DIR/$name"
        i=1
        while [ -e "$dest" ]; do dest="$CONFLICT_DIR/$name.$i"; i=$((i+1)); done
        mv -- "$entry" "$dest"
        continue
    fi
    rm -rf -- "$entry"
done < <(find "$SCRIPT_DIR" -mindepth 1 -maxdepth 1 -print0)

# Move new files in
while IFS= read -r -d '' entry; do
    name=$(basename -- "$entry")
    case "$name" in
        save|backups|.installed-version|.installed-manifest|.pocketrisu-ssl-backup-*) continue ;;
    esac
    if is_custom_keep "$name"; then
        warn "Skipping archive entry \"$name\" to preserve custom data directory."
        continue
    fi
    mv -- "$entry" "$SCRIPT_DIR/"
done < <(find "$EXTRACTED_DIR" -mindepth 1 -maxdepth 1 -print0)

# Restore SSL certificates if not already present in the updated tree
if [ -n "$SSL_BACKUP_DIR" ] && [ -d "$SSL_BACKUP_DIR/certificate" ]; then
    if [ ! -d "$SCRIPT_DIR/$SSL_CERT_DIR" ]; then
        mkdir -p "$SCRIPT_DIR/server/node/ssl"
        cp -Rp -- "$SSL_BACKUP_DIR/certificate" "$SCRIPT_DIR/$SSL_CERT_DIR"
    fi
    rm -rf -- "$SSL_BACKUP_DIR"
    SSL_BACKUP_DIR=""
fi

# Record what this release shipped for the next update's managed-entry check
cp -- "$TMP_DIR/new-manifest" "$MANIFEST_FILE"

# ── Rebuild ────────────────────────────────────────────────────────────────────

info "Installing dependencies..."
pnpm install --frozen-lockfile 2>/dev/null || pnpm install

info "Building..."
NODE_OPTIONS="--max-old-space-size=4096" pnpm build

info "Removing dev dependencies..."
pnpm prune --prod

printf '%s\n' "$LATEST" > "$SCRIPT_DIR/.installed-version"

info "Update complete! $CURRENT → $LATEST"
echo ""
echo "  Restart the server to apply the update:"
echo "    pnpm runserver"
echo ""
