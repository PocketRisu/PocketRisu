#!/usr/bin/env bash
set -euo pipefail

REPO="PocketRisu/PocketRisu"
INSTALL_DIR="${RISU_INSTALL_DIR:-$HOME/pocketrisu}"
PORT="${PORT:-6001}"

info()  { printf '\033[1;34m[INFO]\033[0m  %s\n' "$*"; }
warn()  { printf '\033[1;33m[WARN]\033[0m  %s\n' "$*"; }
error() { printf '\033[1;31m[ERROR]\033[0m %s\n' "$*"; exit 1; }

# ── Prerequisites ──────────────────────────────────────────────────────────────

command -v node >/dev/null 2>&1 || error "Node.js is not installed. Please install Node.js 22.12+ first: https://nodejs.org/"

NODE_VER=$(node -e 'console.log(process.versions.node)')
NODE_MAJOR=$(echo "$NODE_VER" | cut -d. -f1)
NODE_MINOR=$(echo "$NODE_VER" | cut -d. -f2)
if [ "$NODE_MAJOR" -lt 22 ] || { [ "$NODE_MAJOR" -eq 22 ] && [ "$NODE_MINOR" -lt 12 ]; }; then
    error "Node.js v$NODE_VER detected. v22.12.0+ is required."
fi

if ! command -v pnpm >/dev/null 2>&1; then
    info "Installing pnpm..."
    npm install -g pnpm
fi

command -v curl >/dev/null 2>&1 || command -v wget >/dev/null 2>&1 || error "curl or wget is required."

# ── Fetch latest release ───────────────────────────────────────────────────────

info "Fetching latest release from GitHub..."
RELEASE_JSON=$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" 2>/dev/null \
    || wget -qO- "https://api.github.com/repos/$REPO/releases/latest" 2>/dev/null) \
    || error "Failed to fetch release info. Check your internet connection."

TAG=$(echo "$RELEASE_JSON" | grep -o '"tag_name":[[:space:]]*"[^"]*"' | head -1 | cut -d'"' -f4)
[ -n "$TAG" ] || error "Could not determine latest version."
info "Latest version: $TAG"

# ── Download source archive ────────────────────────────────────────────────────

TARBALL_URL="https://github.com/$REPO/archive/refs/tags/$TAG.tar.gz"
TMP_DIR=$(mktemp -d)
KEEP_DIR=""
trap 'rm -rf "$TMP_DIR"; if [ -n "$KEEP_DIR" ] && [ -d "$KEEP_DIR" ]; then warn "Preserved data from this interrupted install is kept in $KEEP_DIR. Do NOT delete either $KEEP_DIR or $INSTALL_DIR until you verify both locations."; fi' EXIT

info "Downloading $TAG..."
if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$TARBALL_URL" -o "$TMP_DIR/release.tar.gz"
else
    wget -qO "$TMP_DIR/release.tar.gz" "$TARBALL_URL"
fi

info "Extracting..."
tar -xzf "$TMP_DIR/release.tar.gz" -C "$TMP_DIR"
# Match both PocketRisu-* (current) and Risuai-NodeOnly-* (legacy repo name)
# in case an older script encounters a redirected source archive.
# Avoid GNU-only `find -quit` so BSD find on macOS works.
EXTRACTED_DIR=""
for d in "$TMP_DIR"/PocketRisu-* "$TMP_DIR"/Risuai-NodeOnly-*; do
    if [ -d "$d" ]; then
        EXTRACTED_DIR="$d"
        break
    fi
done
[ -d "$EXTRACTED_DIR" ] || error "Extraction failed."

# Helper: prompt from /dev/tty when available so `curl ... | bash` works.
prompt_yn() {
    local prompt="$1"
    local reply=""
    printf "%s" "$prompt"
    if { : </dev/tty; } 2>/dev/null; then
        read -r reply </dev/tty || reply=""
    else
        read -r reply || reply=""
    fi
    [ "$reply" = "y" ] || [ "$reply" = "Y" ]
}

# Helper: download URL to path using curl or wget.
download_file() {
    local url="$1"
    local dest="$2"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL "$url" -o "$dest" 2>/dev/null
    else
        wget -qO "$dest" "$url" 2>/dev/null
    fi
}

# Helper: format a comma-separated list of candidate paths that exist under dir.
list_present_items() {
    local dir="$1"
    shift
    local found=""
    local item
    for item in "$@"; do
        if [ -e "$dir/$item" ]; then
            if [ -n "$found" ]; then
                found="$found, $item"
            else
                found="$item"
            fi
        fi
    done
    printf '%s' "$found"
}

# Helper: if save/__backup_path names a folder inside INSTALL_DIR, return its
# top-level segment after physically resolving both paths (walking up to the
# deepest existing ancestor so non-existent leaf dirs work on macOS BSD and
# Linux without GNU `realpath -m`). Exits non-zero if verification fails so
# the caller stops before moving or removing INSTALL_DIR.
custom_backup_keep_entry() {
    local base_dir="$1"
    local marker="$base_dir/save/__backup_path"
    [ -f "$marker" ] || return 0
    node -e '
        const fs = require("fs");
        const path = require("path");
        const realpath = typeof fs.realpathSync.native === "function"
            ? fs.realpathSync.native
            : fs.realpathSync;
        const MANAGED = new Set(["server", "dist", "scripts", "bin", "node_modules", ".update-tmp"]);

        function detectCaseInsensitive(markerPath) {
            try {
                const dir = path.dirname(markerPath);
                const base = path.basename(markerPath);
                const parent = path.dirname(dir);
                const dirBase = path.basename(dir);
                const altDir = dirBase === dirBase.toUpperCase() ? dirBase.toLowerCase() : dirBase.toUpperCase();
                const altBase = base === base.toUpperCase() ? base.toLowerCase() : base.toUpperCase();
                const altPath = path.join(parent, altDir, altBase);
                if (altPath === markerPath) return false;
                const a = fs.statSync(markerPath);
                const b = fs.statSync(altPath);
                const zeroIno = typeof a.ino === "bigint" ? 0n : 0;
                return a.ino !== zeroIno && a.dev === b.dev && a.ino === b.ino;
            } catch {
                return false;
            }
        }

        function fail(msg) {
            process.stderr.write(msg + "\n");
            process.exit(1);
        }

        function hasParentRef(p) {
            return /(?:^|[\\/])\.\.(?:[\\/]|$)/.test(p);
        }

        function resolvePhysical(inputPath) {
            if (!inputPath || typeof inputPath !== "string") {
                fail("empty path");
            }
            if (hasParentRef(inputPath)) {
                try {
                    return realpath(inputPath);
                } catch (err) {
                    fail("cannot safely resolve path with .. component: " + inputPath + " (" + ((err && err.message) || err) + ")");
                }
            }
            let current = path.resolve(inputPath);
            const tail = [];
            for (;;) {
                try {
                    const real = realpath(current);
                    const result = tail.length ? path.join(real, ...tail) : real;
                    if (hasParentRef(result)) {
                        fail("unresolved .. component after resolving: " + inputPath);
                    }
                    return result;
                } catch (err) {
                    if (!err || err.code !== "ENOENT") {
                        fail("cannot resolve path: " + current + " (" + ((err && err.message) || err) + ")");
                    }
                    try {
                        fs.lstatSync(current);
                        fail("dangling or unresolvable symlink at: " + current);
                    } catch (lstErr) {
                        if (!lstErr || lstErr.code !== "ENOENT") {
                            fail("cannot inspect path: " + current + " (" + ((lstErr && lstErr.message) || lstErr) + ")");
                        }
                    }
                    const parent = path.dirname(current);
                    if (parent === current) {
                        fail("cannot resolve filesystem root for: " + inputPath);
                    }
                    tail.unshift(path.basename(current));
                    current = parent;
                }
            }
        }

        const baseInput = process.argv[1];
        const markerPath = process.argv[2];
        let raw;
        try {
            raw = fs.readFileSync(markerPath, "utf-8").trim();
        } catch (err) {
            fail("cannot read " + markerPath + ": " + ((err && err.message) || err));
        }
        if (!raw) process.exit(0);
        if (!path.isAbsolute(raw)) {
            fail("custom backup path is not absolute: " + raw);
        }

        const isCaseInsensitive = process.platform === "win32" || process.platform === "darwin" || detectCaseInsensitive(markerPath);
        const resolvedBase = resolvePhysical(baseInput);
        const resolvedBackup = resolvePhysical(raw);

        const cmpBase = isCaseInsensitive ? resolvedBase.toLowerCase() : resolvedBase;
        const cmpBackup = isCaseInsensitive ? resolvedBackup.toLowerCase() : resolvedBackup;
        const basePrefix = cmpBase.endsWith(path.sep) ? cmpBase : cmpBase + path.sep;

        if (cmpBackup === cmpBase) {
            fail("custom backup path resolves to the install directory itself: " + raw);
        }
        if (!cmpBackup.startsWith(basePrefix)) {
            process.exit(0);
        }
        const rel = resolvedBackup.slice(resolvedBase.endsWith(path.sep) ? resolvedBase.length : resolvedBase.length + 1);
        if (!rel || rel === "." || hasParentRef(rel) || path.isAbsolute(rel)) {
            fail("could not safely determine relative custom backup path for: " + raw);
        }
        const top = rel.split(/[\\/]/)[0];
        if (!top || top === "." || top === ".." || /[\r\n]/.test(top)) {
            fail("could not safely determine top-level custom backup directory for: " + raw);
        }
        const cmpTop = isCaseInsensitive ? top.toLowerCase() : top;
        if (MANAGED.has(cmpTop)) {
            fail("custom backup path is inside managed app directory \"" + top + "\": " + raw);
        }
        if (cmpTop === "save" || cmpTop === "backups") {
            process.exit(0);
        }
        process.stdout.write(top);
    ' "$base_dir" "$marker"
}

# ── Install ────────────────────────────────────────────────────────────────────

# User data waits here during a reinstall: next to the install (same disk, so
# the move is a rename), not in TMP_DIR, which the EXIT trap removes and with
# it the user's data whenever the script stopped before putting it back.
KEEP_PATH="$(dirname "$INSTALL_DIR")/.$(basename "$INSTALL_DIR")-reinstall-keep"
# An empty one holds nothing to restore (stopped before the first move or
# after the last): remove it so it does not block this run.
rmdir "$KEEP_PATH" 2>/dev/null || true

CUSTOM_BACKUP_KEEP=""
if [ -e "$KEEP_PATH" ]; then
    # Left by an interrupted install: put it into this one.
    if [ -d "$INSTALL_DIR" ]; then
        KEPT_ITEMS=$(list_present_items "$KEEP_PATH" save backups ssl-certificate .env cloudflared custom-backup)
        REMAINING_ITEMS=$(list_present_items "$INSTALL_DIR" save backups server/node/ssl/certificate .env bin/cloudflared)
        KEPT_SUMMARY="${KEPT_ITEMS:-unknown items}"
        REMAINING_SUMMARY="${REMAINING_ITEMS:-none of the standard paths detected}"
        error "Interrupted install detected. Do NOT delete either $KEEP_PATH or $INSTALL_DIR yet — each location may hold unique data. Already moved to $KEEP_PATH: $KEPT_SUMMARY. Still present in $INSTALL_DIR: $REMAINING_SUMMARY (plus check for any custom backup directory). Back up and reconcile both locations (copy any remaining files you want to keep from $INSTALL_DIR into a safe place or $KEEP_PATH) before retrying."
    fi
    KEEP_DIR="$KEEP_PATH"
    info "Found user data kept by an interrupted install; it will be restored."
elif [ -d "$INSTALL_DIR" ]; then
    warn "$INSTALL_DIR already exists."
    prompt_yn "Overwrite? (existing save/, backups/, certs, and .env will be preserved) [y/N]: " || error "Aborted."

    if ! CUSTOM_BACKUP_KEEP=$(custom_backup_keep_entry "$INSTALL_DIR"); then
        error "Could not safely verify custom backup path in $INSTALL_DIR/save/__backup_path. Nothing was moved or removed. Inspect or fix that path before reinstalling."
    fi
    KEEP_DIR="$KEEP_PATH"
    mkdir "$KEEP_DIR"
    if [ -d "$INSTALL_DIR/save" ]; then
        mv "$INSTALL_DIR/save" "$KEEP_DIR/save"
    fi
    if [ -d "$INSTALL_DIR/backups" ]; then
        mv "$INSTALL_DIR/backups" "$KEEP_DIR/backups"
    fi
    if [ -d "$INSTALL_DIR/server/node/ssl/certificate" ]; then
        mv "$INSTALL_DIR/server/node/ssl/certificate" "$KEEP_DIR/ssl-certificate"
    fi
    if [ -f "$INSTALL_DIR/.env" ]; then
        mv "$INSTALL_DIR/.env" "$KEEP_DIR/.env"
    fi
    if [ -f "$INSTALL_DIR/bin/cloudflared" ]; then
        mv "$INSTALL_DIR/bin/cloudflared" "$KEEP_DIR/cloudflared"
    fi
    if [ -n "$CUSTOM_BACKUP_KEEP" ] && [ "$CUSTOM_BACKUP_KEEP" != "save" ] && [ "$CUSTOM_BACKUP_KEEP" != "backups" ] && [ -e "$INSTALL_DIR/$CUSTOM_BACKUP_KEEP" ]; then
        mkdir -p "$KEEP_DIR/custom-backup"
        mv "$INSTALL_DIR/$CUSTOM_BACKUP_KEEP" "$KEEP_DIR/custom-backup/$CUSTOM_BACKUP_KEEP"
    fi
    rm -rf "$INSTALL_DIR"
fi

# Capture the release manifest before moving into place so the first update.sh
# knows which entries are app-managed and can evacuate user-file conflicts.
ls -A "$EXTRACTED_DIR" > "$TMP_DIR/new-manifest"

mkdir -p "$(dirname "$INSTALL_DIR")"
mv "$EXTRACTED_DIR" "$INSTALL_DIR"
cp "$TMP_DIR/new-manifest" "$INSTALL_DIR/.installed-manifest"

# Restore user data
if [ -n "$KEEP_DIR" ]; then
    if [ -d "$KEEP_DIR/save" ]; then
        mv "$KEEP_DIR/save" "$INSTALL_DIR/save"
        info "Restored existing save/ data."
    fi
    if [ -d "$KEEP_DIR/backups" ]; then
        mv "$KEEP_DIR/backups" "$INSTALL_DIR/backups"
        info "Restored existing backups/ data."
    fi
    if [ -d "$KEEP_DIR/ssl-certificate" ]; then
        mkdir -p "$INSTALL_DIR/server/node/ssl"
        mv "$KEEP_DIR/ssl-certificate" "$INSTALL_DIR/server/node/ssl/certificate"
        info "Restored existing TLS certificates."
    fi
    if [ -f "$KEEP_DIR/.env" ]; then
        mv "$KEEP_DIR/.env" "$INSTALL_DIR/.env"
        info "Restored existing .env file."
    fi
    if [ -f "$KEEP_DIR/cloudflared" ]; then
        mkdir -p "$INSTALL_DIR/bin"
        mv "$KEEP_DIR/cloudflared" "$INSTALL_DIR/bin/cloudflared"
        info "Restored existing bin/cloudflared."
    fi
    CUSTOM_BACKUP_UNRESTORED=0
    if [ -d "$KEEP_DIR/custom-backup" ]; then
        for cb in "$KEEP_DIR/custom-backup"/* "$KEEP_DIR/custom-backup"/.[!.]* "$KEEP_DIR/custom-backup"/..?*; do
            [ -e "$cb" ] || continue
            cb_name=$(basename "$cb")
            if [ ! -e "$INSTALL_DIR/$cb_name" ]; then
                mv "$cb" "$INSTALL_DIR/$cb_name"
                info "Restored custom backup directory: $cb_name/"
            else
                CUSTOM_BACKUP_UNRESTORED=1
                warn "Could not restore custom backup directory \"$cb_name\" (collides with a release entry); kept in $KEEP_DIR/custom-backup/$cb_name"
            fi
        done
        rmdir "$KEEP_DIR/custom-backup" 2>/dev/null || CUSTOM_BACKUP_UNRESTORED=1
    fi
    # Everything is back; a stray file left in it must not stop the install.
    if [ "$CUSTOM_BACKUP_UNRESTORED" -eq 1 ]; then
        warn "Some custom backup data was NOT restored and remains in $KEEP_DIR/custom-backup/"
    else
        rmdir "$KEEP_DIR" 2>/dev/null || warn "Remove $KEEP_DIR before the next install (user data is already restored)."
    fi
    KEEP_DIR=""
fi

cd "$INSTALL_DIR"

info "Installing dependencies..."
pnpm install --frozen-lockfile 2>/dev/null || pnpm install

info "Building..."
NODE_OPTIONS="--max-old-space-size=4096" pnpm build

info "Removing dev dependencies..."
pnpm prune --prod

# Write version marker for update script
echo "$TAG" > "$INSTALL_DIR/.installed-version"

# ── Optional: install cloudflared for remote access ──────────────────────────
if ! command -v cloudflared >/dev/null 2>&1 && [ ! -x "$INSTALL_DIR/bin/cloudflared" ]; then
    if prompt_yn "Install cloudflared for remote access? [y/N]: "; then
        CF_OS=$(uname -s | tr '[:upper:]' '[:lower:]')
        CF_ARCH_RAW=$(uname -m)
        case "$CF_ARCH_RAW" in
            x86_64)  CF_ARCH="amd64" ;;
            aarch64|arm64) CF_ARCH="arm64" ;;
            *) warn "Unsupported architecture $CF_ARCH_RAW for cloudflared. Skipping."; CF_ARCH="" ;;
        esac
        if [ -n "$CF_ARCH" ]; then
            CF_DEST="$INSTALL_DIR/bin/cloudflared"
            mkdir -p "$INSTALL_DIR/bin"
            if [ "$CF_OS" = "darwin" ]; then
                CF_URL="https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-darwin-${CF_ARCH}.tgz"
                CF_TGZ="$TMP_DIR/cloudflared.tgz"
                info "Installing cloudflared..."
                if download_file "$CF_URL" "$CF_TGZ"; then
                    tar -xzf "$CF_TGZ" -C "$INSTALL_DIR/bin/"
                    chmod +x "$CF_DEST"
                    rm -f "$CF_TGZ"
                    info "cloudflared installed successfully."
                else
                    warn "Failed to install cloudflared. Remote access feature will be unavailable."
                fi
            else
                CF_URL="https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-${CF_ARCH}"
                info "Installing cloudflared..."
                if download_file "$CF_URL" "$CF_DEST"; then
                    chmod +x "$CF_DEST"
                    info "cloudflared installed successfully."
                else
                    warn "Failed to install cloudflared. Remote access feature will be unavailable."
                fi
            fi
        fi
    fi
fi

# ── Done ───────────────────────────────────────────────────────────────────────

info "Installation complete!"
echo ""
echo "  Start the server:"
echo "    cd $INSTALL_DIR && pnpm runserver"
echo ""
echo "  Then open http://localhost:$PORT in your browser."
echo ""
echo "  To update later:"
echo "    cd $INSTALL_DIR && ./update.sh"
echo ""
