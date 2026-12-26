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
trap 'rm -rf "$TMP_DIR"; if [ -n "$KEEP_DIR" ] && [ -d "$KEEP_DIR" ]; then warn "Your save/ and backups/ are kept in $KEEP_DIR"; fi' EXIT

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

# Helper: if save/__backup_path names a folder inside INSTALL_DIR, return its top segment.
custom_backup_keep_entry() {
    local base_dir="$1"
    local marker="$base_dir/save/__backup_path"
    [ -f "$marker" ] || return 0
    local rel
    rel=$(node -e '
        const fs = require("fs"), path = require("path");
        const base = path.resolve(process.argv[1]);
        const raw = fs.readFileSync(process.argv[2], "utf-8").trim();
        if (!raw) process.exit(0);
        const rel = path.relative(base, path.resolve(raw));
        if (!rel || rel.startsWith("..") || path.isAbsolute(rel)) process.exit(0);
        const top = rel.split(path.sep)[0];
        if (["server","dist","scripts","bin","node_modules",".update-tmp"].includes(top)) process.exit(0);
        process.stdout.write(top);
    ' "$base_dir" "$marker" 2>/dev/null || true)
    printf '%s' "$rel"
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
        if [ -d "$INSTALL_DIR/save" ] || [ -d "$INSTALL_DIR/backups" ]; then
            error "$KEEP_PATH is left from an interrupted install, and $INSTALL_DIR has its own save/ or backups/ too. Keep the ones you want somewhere safe, remove $KEEP_PATH, run again, then move them back into $INSTALL_DIR."
        fi
        error "$KEEP_PATH holds the save/ and backups/ of an interrupted install. Remove $INSTALL_DIR, which has neither, then run again to restore them."
    fi
    KEEP_DIR="$KEEP_PATH"
    info "Found user data kept by an interrupted install; it will be restored."
elif [ -d "$INSTALL_DIR" ]; then
    warn "$INSTALL_DIR already exists."
    prompt_yn "Overwrite? (existing save/, backups/, certs, and .env will be preserved) [y/N]: " || error "Aborted."

    CUSTOM_BACKUP_KEEP=$(custom_backup_keep_entry "$INSTALL_DIR")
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
