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
        if [ -e "$dir/$item" ] || [ -L "$dir/$item" ]; then
            if [ -n "$found" ]; then
                found="$found, $item"
            else
                found="$item"
            fi
        fi
    done
    printf '%s' "$found"
}

# Validate links and emit NUL-separated backup roots only after the entire
# reinstall plan is safe. No data moves until this command succeeds.
plan_reinstall() {
    local base_dir="$1"
    local marker="$base_dir/save/__backup_path"
    local release_dir="$2"
    node -e '
        const fs = require("fs");
        const path = require("path");
        const realpath = typeof fs.realpathSync.native === "function"
            ? fs.realpathSync.native
            : fs.realpathSync;
        const MANAGED = new Set(["server", "dist", "scripts", "bin", "node_modules", ".update-tmp"]);
        const BACKUP_FILENAME = /^risu-backup-\d+\.bin$/;
        const STANDARD_TOP_LINKS = new Set(["save", "backups"]);
        const STANDARD_PATHS = [
            "save",
            "backups",
            path.join("server", "node", "ssl", "certificate"),
            ".env",
            path.join("bin", "cloudflared"),
        ];
        const MAX_SYMLINK_HOPS = 40;
        const splitSep = path.sep === "\\" ? /[\\/]+/ : path.sep;

        function fail(msg) {
            process.stderr.write(msg + "\n");
            process.exit(1);
        }

        function isSameStat(a, b) {
            if (!a || !b || a.ino === undefined || b.ino === undefined || a.dev === undefined || b.dev === undefined) {
                return false;
            }
            const zeroIno = typeof a.ino === "bigint" ? 0n : 0;
            return a.ino !== zeroIno && b.ino !== zeroIno && a.dev === b.dev && a.ino === b.ino;
        }

        function isSameStatAny(lst, list) {
            if (!lst) return false;
            for (const s of list) {
                if (isSameStat(lst, s)) return true;
            }
            return false;
        }

        function lstatOrNull(p) {
            try {
                return fs.lstatSync(p);
            } catch (err) {
                if (err && err.code === "ENOENT") return null;
                fail("cannot inspect path: " + p + " (" + ((err && err.message) || err) + ")");
            }
        }

        function statOrNull(p) {
            try {
                return fs.statSync(p);
            } catch (err) {
                if (err && err.code === "ENOENT") return null;
                fail("cannot stat path: " + p + " (" + ((err && err.message) || err) + ")");
            }
        }

        function detectCaseInsensitive(dirPath) {
            let cur = path.resolve(dirPath);
            for (let i = 0; i < 6; i += 1) {
                const base = path.basename(cur);
                const altBase = base === base.toUpperCase() ? base.toLowerCase() : base.toUpperCase();
                if (altBase !== base) {
                    try {
                        return isSameStat(fs.lstatSync(cur), fs.lstatSync(path.join(path.dirname(cur), altBase)));
                    } catch (err) {
                        if (err && err.code === "ENOENT") {
                            if (fs.existsSync(cur)) return false;
                        } else {
                            return process.platform === "win32";
                        }
                    }
                }
                const parent = path.dirname(cur);
                if (parent === cur) break;
                cur = parent;
            }
            return process.platform === "win32";
        }

        function hasParentRef(p) {
            return p.split(splitSep).includes("..");
        }

        function splitPathParts(p) {
            const parsed = path.parse(p);
            const rest = p.slice(parsed.root.length);
            const parts = rest ? rest.split(splitSep).filter(Boolean) : [];
            return { root: parsed.root, parts };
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
        const releaseDir = process.argv[3];
        const isCaseInsensitive = process.platform === "win32" || detectCaseInsensitive(baseInput);
        const resolvedBase = resolvePhysical(baseInput);
        const key = name => isCaseInsensitive ? name.toLowerCase() : name;
        const cmpBase = key(resolvedBase);
        const basePrefix = cmpBase.endsWith(path.sep) ? cmpBase : cmpBase + path.sep;
        const baseStats = [lstatOrNull(resolvedBase), statOrNull(baseInput)].filter(Boolean);

        function isInsideBase(candidatePath, candidateStat) {
            const cmp = key(path.resolve(candidatePath));
            if (cmp === cmpBase || cmp.startsWith(basePrefix)) return true;
            if (candidateStat && isSameStatAny(candidateStat, baseStats)) return true;
            return false;
        }

        function checkSymlinkTarget(linkPath, label, unsafe = isInsideBase) {
            let rawTarget;
            try {
                rawTarget = fs.readlinkSync(linkPath);
            } catch (err) {
                fail("cannot read symlink " + label + " at " + linkPath + ": " + ((err && err.message) || err));
            }
            const firstIsAbsolute = path.isAbsolute(rawTarget);
            let current;
            let remaining;
            if (firstIsAbsolute) {
                const parsed = splitPathParts(rawTarget);
                current = parsed.root;
                remaining = [...parsed.parts];
            } else {
                current = path.dirname(linkPath);
                remaining = rawTarget.split(splitSep).filter(Boolean);
            }
            let hops = 1;
            while (remaining.length > 0) {
                const seg = remaining.shift();
                if (seg === "." || seg === "") continue;
                if (seg === "..") {
                    current = path.dirname(current);
                    if (unsafe(current, lstatOrNull(current))) {
                        fail(label + " symlink traverses inside install directory: " + linkPath + " -> " + rawTarget);
                    }
                    continue;
                }
                const next = path.join(current, seg);
                const lst = lstatOrNull(next);
                if (!lst) {
                    fail(label + " symlink target does not exist (dangling): " + linkPath + " -> " + rawTarget);
                }
                if (unsafe(next, lst)) {
                    fail(label + " symlink depends on a path inside the install directory: " + linkPath + " -> " + rawTarget + " (via " + next + ")");
                }
                if (lst.isSymbolicLink()) {
                    hops += 1;
                    if (hops > MAX_SYMLINK_HOPS) {
                        fail(label + " symlink chain exceeds max hops: " + linkPath);
                    }
                    let hopTarget;
                    try {
                        hopTarget = fs.readlinkSync(next);
                    } catch (err) {
                        fail("cannot read symlink " + next + ": " + ((err && err.message) || err));
                    }
                    if (path.isAbsolute(hopTarget)) {
                        const parsed = splitPathParts(hopTarget);
                        current = parsed.root;
                        remaining.unshift(...parsed.parts);
                    } else {
                        remaining.unshift(...hopTarget.split(splitSep).filter(Boolean));
                    }
                    continue;
                }
                let realNext;
                try {
                    realNext = realpath(next);
                } catch (err) {
                    fail(label + " symlink target cannot be resolved: " + next + " (" + ((err && err.message) || err) + ")");
                }
                if (unsafe(realNext, lstatOrNull(realNext))) {
                    fail(label + " symlink resolves inside install directory: " + linkPath + " -> " + realNext);
                }
                current = next;
            }
            let finalReal;
            try {
                finalReal = realpath(linkPath);
            } catch (err) {
                fail(label + " symlink is dangling or unresolvable: " + linkPath + " (" + ((err && err.message) || err) + ")");
            }
            if (unsafe(finalReal, lstatOrNull(finalReal))) {
                fail(label + " symlink resolves inside install directory: " + linkPath + " -> " + finalReal);
            }
            if (!firstIsAbsolute) {
                const inputParentStat = statOrNull(path.dirname(path.resolve(baseInput)));
                const realParentStat = statOrNull(path.dirname(resolvedBase));
                if (!isSameStat(inputParentStat, realParentStat)) {
                    fail(label + " is a relative symlink and install dir parent differs from its physical parent; cannot safely move to sibling staging dir: " + linkPath + " -> " + rawTarget);
                }
            }
        }

        function checkStandardPaths() {
            for (const rel of STANDARD_PATHS) {
                const parts = rel.split(path.sep);
                let cur = baseInput;
                for (let i = 0; i < parts.length; i += 1) {
                    const next = path.join(cur, parts[i]);
                    const lst = lstatOrNull(next);
                    if (!lst) break;
                    if (lst.isSymbolicLink()) {
                        if (i < parts.length - 1) {
                            fail("cannot safely preserve " + rel + ": ancestor " + next + " is a symlink");
                        }
                        checkSymlinkTarget(next, rel);
                        break;
                    }
                    cur = next;
                }
            }
        }

        function checkCustomBackupRawSymlinks(rawPath) {
            const parsed = splitPathParts(rawPath);
            let current = parsed.root;
            let enteredBase = isInsideBase(current, lstatOrNull(current));
            let hops = 0;
            const remaining = [...parsed.parts];
            while (remaining.length > 0) {
                const seg = remaining.shift();
                if (seg === "." || seg === "") continue;
                if (seg === "..") {
                    current = path.dirname(current);
                    enteredBase = isInsideBase(current, lstatOrNull(current));
                    continue;
                }
                const next = path.join(current, seg);
                const lst = lstatOrNull(next);
                if (!lst) break;
                const nextIsBase = isSameStatAny(lst, baseStats) || key(next) === cmpBase;
                if (enteredBase && !nextIsBase && lst.isSymbolicLink()) {
                    const cmpSeg = key(seg);
                    const parentMatchesBase = isSameStatAny(statOrNull(current), baseStats);
                    if (!(STANDARD_TOP_LINKS.has(cmpSeg) && parentMatchesBase)) {
                        fail("custom backup path traverses symlink inside install directory: " + next);
                    }
                    hops += 1;
                    if (hops > MAX_SYMLINK_HOPS) {
                        fail("custom backup path symlink chain exceeds max hops: " + next);
                    }
                    let realNext;
                    try {
                        realNext = realpath(next);
                    } catch (err) {
                        fail("dangling or unresolvable symlink at: " + next);
                    }
                    if (isInsideBase(realNext, lstatOrNull(realNext))) {
                        fail("custom backup path traverses symlink pointing inside install directory: " + next + " -> " + realNext);
                    }
                    current = realNext;
                    enteredBase = false;
                    continue;
                }
                if (lst.isSymbolicLink()) {
                    hops += 1;
                    if (hops > MAX_SYMLINK_HOPS) {
                        fail("custom backup path symlink chain exceeds max hops: " + next);
                    }
                    let realNext;
                    try {
                        realNext = realpath(next);
                    } catch (err) {
                        fail("dangling or unresolvable symlink at: " + next);
                    }
                    current = realNext;
                    enteredBase = isInsideBase(current, lstatOrNull(current));
                    if (enteredBase && !(isSameStatAny(lstatOrNull(current), baseStats))) {
                        fail("custom backup path traverses external symlink pointing inside install directory: " + next + " -> " + realNext);
                    }
                    continue;
                }
                current = next;
                if (nextIsBase) {
                    enteredBase = true;
                }
            }
        }

        function configuredBackupTop() {
            if (!lstatOrNull(markerPath)) return;
            let raw;
            try {
                raw = fs.readFileSync(markerPath, "utf-8").trim();
            } catch (err) {
                fail("cannot read " + markerPath + ": " + ((err && err.message) || err));
            }
            if (!raw) return;
            if (!path.isAbsolute(raw)) {
                fail("custom backup path is not absolute: " + raw);
            }

            checkCustomBackupRawSymlinks(raw);
            const rawStat = lstatOrNull(raw);
            const resolvedBackup = resolvePhysical(raw);

            const cmpBackup = key(resolvedBackup);

            if (cmpBackup === cmpBase) {
                fail("custom backup path resolves to the install directory itself: " + raw);
            }
            if (!cmpBackup.startsWith(basePrefix)) return;
            const rel = resolvedBackup.slice(resolvedBase.endsWith(path.sep) ? resolvedBase.length : resolvedBase.length + 1);
            if (!rel || rel === "." || hasParentRef(rel) || path.isAbsolute(rel)) {
                fail("could not safely determine relative custom backup path for: " + raw);
            }
            const top = rel.split(splitSep)[0];
            if (!top || top === "." || top === ".." || /[\r\n]/.test(top)) {
                fail("could not safely determine top-level custom backup directory for: " + raw);
            }
            const cmpTop = key(top);
            if (MANAGED.has(cmpTop)) {
                fail("custom backup path is inside managed app directory \"" + top + "\": " + raw);
            }
            if (STANDARD_TOP_LINKS.has(cmpTop)) return;
            const topInResolved = path.join(resolvedBase, top);
            const topInInput = path.join(baseInput, top);
            const hasTopResolved = Boolean(lstatOrNull(topInResolved));
            const hasTopInput = Boolean(lstatOrNull(topInInput));
            if (rawStat && (!hasTopResolved || !hasTopInput)) {
                fail("configured backup exists but computed keep entry \"" + top + "\" was not found under " + baseInput);
            }
            if (!hasTopResolved || !hasTopInput) return;
            return top;
        }

        const backupRoots = new Map();

        function keepBackupRoot(top, source) {
            const name = key(top);
            if (MANAGED.has(name) || name === ".installed-manifest" || name === ".installed-version"
                || lstatOrNull(path.join(releaseDir, top))) {
                fail("Backup path conflicts with application files: " + source
                    + ". Move the backups outside the installation and update the backup path before retrying.");
            }
            backupRoots.set(name, top);
        }

        function readEntries(dir) {
            try {
                return fs.readdirSync(dir, { withFileTypes: true });
            } catch (err) {
                fail("Cannot verify user data in " + dir + ": " + err.message);
            }
        }

        // The marker only records the current location. Match the same regular
        // files as the server backup list, without following directory links.
        function findServerBackup(dir) {
            const pending = [dir];
            const certificate = key(path.join(resolvedBase, "server/node/ssl/certificate"));
            while (pending.length) {
                const parent = pending.pop();
                for (const entry of readEntries(parent)) {
                    if (entry.isFile() && BACKUP_FILENAME.test(entry.name)) {
                        return path.join(parent, entry.name);
                    }
                    if (entry.isDirectory()) {
                        const child = path.join(parent, entry.name);
                        if (key(child) !== certificate) pending.push(child);
                    }
                }
            }
        }

        function collectBackupRoots() {
            const configured = configuredBackupTop();
            if (configured) keepBackupRoot(configured, path.join(resolvedBase, configured));
            for (const entry of readEntries(resolvedBase)) {
                const name = key(entry.name);
                if (STANDARD_TOP_LINKS.has(name) || backupRoots.has(name)) continue;
                const item = path.join(resolvedBase, entry.name);
                if (entry.isDirectory()) {
                    const backup = findServerBackup(item);
                    if (backup) keepBackupRoot(entry.name, backup);
                } else if (entry.isFile() && BACKUP_FILENAME.test(entry.name)) {
                    keepBackupRoot(entry.name, item);
                }
            }
        }

        // A regular save directory can contain a linked SQLite file. Its raw
        // path (including intermediate links and "..") must survive as well.
        function checkSaveLinks() {
            const save = path.join(resolvedBase, "save");
            if (!lstatOrNull(save)) return;
            const physicalSave = realpath(save);
            function willBeRemoved(candidate, stat) {
                if (!isInsideBase(candidate, stat) || isSameStatAny(stat, baseStats)) return false;
                const top = key(path.resolve(candidate)).slice(basePrefix.length).split(path.sep)[0];
                return !STANDARD_TOP_LINKS.has(top) && !backupRoots.has(top);
            }
            // Check the main, job and log databases and their SQLite sidecars.
            // A directory link to external storage changes the base of relative links.
            for (const entry of readEntries(physicalSave)) {
                if (!entry.isSymbolicLink()) continue;
                const name = key(entry.name);
                if (name !== "__backup_path" && !/\.db(?:-(?:wal|shm|journal))?$/.test(name)) continue;
                checkSymlinkTarget(path.join(physicalSave, entry.name), "save/" + entry.name, willBeRemoved);
            }
        }

        if (isInsideBase(realpath(releaseDir))) {
            fail("Set TMPDIR outside the install directory before reinstalling: " + releaseDir);
        }
        checkStandardPaths();
        collectBackupRoots();
        checkSaveLinks();
        // A final empty record distinguishes a complete plan from a short read.
        fs.writeFileSync(1, [...backupRoots.values(), ""].join("\0") + "\0");
    ' "$base_dir" "$marker" "$release_dir"
}

# ── Install ────────────────────────────────────────────────────────────────────

# User data waits here during a reinstall: next to the install (same disk, so
# the move is a rename), not in TMP_DIR, which the EXIT trap removes and with
# it the user's data whenever the script stopped before putting it back.
KEEP_PATH="$(dirname "$INSTALL_DIR")/.$(basename "$INSTALL_DIR")-reinstall-keep"
# An empty one holds nothing to restore (stopped before the first move or
# after the last): remove it so it does not block this run.
rmdir "$KEEP_PATH" 2>/dev/null || true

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

    BACKUP_PLAN="$TMP_DIR/backup-roots"
    if ! plan_reinstall "$INSTALL_DIR" "$EXTRACTED_DIR" > "$BACKUP_PLAN"; then
        error "Could not safely verify existing user data or backup paths in $INSTALL_DIR. Nothing was moved or removed. Stop the server and check the paths above. Keep linked database files inside save/ or outside the installation before retrying."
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
    while true; do
        IFS= read -r -d '' top || error "Incomplete backup plan. Existing installation was not removed."
        [ -n "$top" ] || break
        mkdir -p "$KEEP_DIR/custom-backup"
        mv "$INSTALL_DIR/$top" "$KEEP_DIR/custom-backup/$top"
    done < "$BACKUP_PLAN"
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
    if [ -e "$KEEP_DIR/save" ] || [ -L "$KEEP_DIR/save" ]; then
        mv "$KEEP_DIR/save" "$INSTALL_DIR/save"
        info "Restored existing save/ data."
    fi
    if [ -e "$KEEP_DIR/backups" ] || [ -L "$KEEP_DIR/backups" ]; then
        mv "$KEEP_DIR/backups" "$INSTALL_DIR/backups"
        info "Restored existing backups/ data."
    fi
    if [ -e "$KEEP_DIR/ssl-certificate" ] || [ -L "$KEEP_DIR/ssl-certificate" ]; then
        mkdir -p "$INSTALL_DIR/server/node/ssl"
        mv "$KEEP_DIR/ssl-certificate" "$INSTALL_DIR/server/node/ssl/certificate"
        info "Restored existing TLS certificates."
    fi
    if [ -e "$KEEP_DIR/.env" ] || [ -L "$KEEP_DIR/.env" ]; then
        mv "$KEEP_DIR/.env" "$INSTALL_DIR/.env"
        info "Restored existing .env file."
    fi
    if [ -e "$KEEP_DIR/cloudflared" ] || [ -L "$KEEP_DIR/cloudflared" ]; then
        mkdir -p "$INSTALL_DIR/bin"
        mv "$KEEP_DIR/cloudflared" "$INSTALL_DIR/bin/cloudflared"
        info "Restored existing bin/cloudflared."
    fi
    CUSTOM_BACKUP_UNRESTORED=0
    if [ -d "$KEEP_DIR/custom-backup" ]; then
        for cb in "$KEEP_DIR/custom-backup"/* "$KEEP_DIR/custom-backup"/.[!.]* "$KEEP_DIR/custom-backup"/..?*; do
            [ -e "$cb" ] || [ -L "$cb" ] || continue
            cb_name=${cb##*/}
            if [ ! -e "$INSTALL_DIR/$cb_name" ] && [ ! -L "$INSTALL_DIR/$cb_name" ]; then
                mv "$cb" "$INSTALL_DIR/$cb_name"
                info "Restored backup path: $cb_name"
            else
                CUSTOM_BACKUP_UNRESTORED=1
                warn "Could not restore backup path \"$cb_name\" (collides with a release entry); kept in $KEEP_DIR/custom-backup/$cb_name"
            fi
        done
        rmdir "$KEEP_DIR/custom-backup" 2>/dev/null || CUSTOM_BACKUP_UNRESTORED=1
    fi
    if [ "$CUSTOM_BACKUP_UNRESTORED" -eq 1 ]; then
        warn "Some custom backup data was NOT restored and remains in $KEEP_DIR/custom-backup/. Do NOT delete $KEEP_DIR until you inspect and restore it."
    elif ! rmdir "$KEEP_DIR" 2>/dev/null; then
        warn "Some items remain in $KEEP_DIR and were NOT restored (including any unresolved files or symlinks). Do NOT delete $KEEP_DIR until you inspect and reconcile both $KEEP_DIR and $INSTALL_DIR."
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
