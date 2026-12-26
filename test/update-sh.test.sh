#!/usr/bin/env bash
set -euo pipefail

# Regression tests for update.sh:
#   1. Symlinked/non-directory SSL certificate path components fail closed
#      before replacing any files and report the affected path.
#   2. Individual symlinked cert files inside a real certificate directory
#      continue to be preserved across updates.
#   3. Invoking update.sh through a symlink to the installation root replaces
#      managed directories cleanly instead of leaving old server/ in place.
#
# Run: bash test/update-sh.test.sh

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
UPDATE_SH_SRC="$REPO_ROOT/update.sh"
[ -f "$UPDATE_SH_SRC" ] || { echo "FAIL: update.sh not found at $UPDATE_SH_SRC" >&2; exit 1; }

TEST_ROOT=$(mktemp -d)
trap 'rm -rf -- "$TEST_ROOT"' EXIT

PASS=0
FAIL=0

pass() {
    PASS=$((PASS + 1))
    printf 'PASS: %s\n' "$1"
}

fail() {
    FAIL=$((FAIL + 1))
    printf 'FAIL: %s\n' "$1" >&2
}

# Build a stub bin/ directory with fake curl, pnpm, and node so update.sh runs
# completely offline against a local release tarball.
make_stubs() {
    local stub_dir="$1"
    local tarball="$2"
    local version="$3"
    mkdir -p "$stub_dir"

    cat > "$stub_dir/curl" <<EOF
#!/usr/bin/env bash
set -euo pipefail
out=""
url=""
while [ \$# -gt 0 ]; do
    case "\$1" in
        -o) out="\$2"; shift 2 ;;
        -*) shift ;;
        *)  url="\$1"; shift ;;
    esac
done
if [ -n "\$out" ]; then
    cp -- "$tarball" "\$out"
else
    printf '{"tag_name":"%s"}\n' "$version"
fi
EOF

    cat > "$stub_dir/pnpm" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF

    cat > "$stub_dir/node" <<'EOF'
#!/usr/bin/env bash
echo "1.0.0"
EOF

    chmod +x "$stub_dir/curl" "$stub_dir/pnpm" "$stub_dir/node"
}

# Create a minimal v2.0.0 release tarball containing server/node/new.js,
# server/node/ssl/certificate/README.md, package.json, and update.sh.
make_release_tarball() {
    local tarball="$1"
    local stage="$TEST_ROOT/pkg-stage"
    rm -rf -- "$stage"
    mkdir -p "$stage/PocketRisu-v2.0.0/server/node/ssl/certificate"
    printf 'new server\n' > "$stage/PocketRisu-v2.0.0/server/node/new.js"
    printf 'shipped readme\n' > "$stage/PocketRisu-v2.0.0/server/node/ssl/certificate/README.md"
    printf '{"name":"pocketrisu","version":"2.0.0"}\n' > "$stage/PocketRisu-v2.0.0/package.json"
    cp -- "$UPDATE_SH_SRC" "$stage/PocketRisu-v2.0.0/update.sh"
    chmod +x "$stage/PocketRisu-v2.0.0/update.sh"
    tar -czf "$tarball" -C "$stage" PocketRisu-v2.0.0
}

# Create a baseline v1.0.0 installation directory.
make_install_dir() {
    local dir="$1"
    mkdir -p "$dir/server/node/ssl" "$dir/save"
    printf 'old server\n' > "$dir/server/node/old.js"
    printf 'save data\n' > "$dir/save/data.txt"
    printf 'user note\n' > "$dir/user-note.txt"
    printf '{"name":"pocketrisu","version":"1.0.0"}\n' > "$dir/package.json"
    printf 'v1.0.0\n' > "$dir/.installed-version"
    printf 'server\npackage.json\nupdate.sh\n' > "$dir/.installed-manifest"
    cp -- "$UPDATE_SH_SRC" "$dir/update.sh"
    chmod +x "$dir/update.sh"
}

run_update() {
    local invoke_path="$1"
    local stub_dir="$2"
    local log_file="$3"
    local cwd="${4:-$TEST_ROOT}"
    local rc=0
    (
        cd "$cwd"
        printf 'y\n' | PATH="$stub_dir:$PATH" bash "$invoke_path"
    ) >"$log_file" 2>&1 || rc=$?
    return "$rc"
}

assert_no_backup_left() {
    local dir="$1"
    local label="$2"
    local found
    found=$(find "$dir" -maxdepth 1 -name '.pocketrisu-ssl-backup-*' -print)
    if [ -n "$found" ]; then
        fail "$label: unexpected backup directory left behind: $found"
        return 1
    fi
    return 0
}

TARBALL="$TEST_ROOT/release-v2.0.0.tar.gz"
STUBS="$TEST_ROOT/stubs"
make_release_tarball "$TARBALL"
make_stubs "$STUBS" "$TARBALL" "v2.0.0"

# ── Test 1: Symlinked server/node/ssl/certificate directory ────────────────────
case_dir="$TEST_ROOT/case-cert-symlink"
install_dir="$case_dir/install"
ext_certs="$case_dir/ext-certs"
log="$case_dir/run.log"
mkdir -p "$ext_certs"
printf 'CERT\n' > "$ext_certs/server.crt"
printf 'KEY\n' > "$ext_certs/server.key"
make_install_dir "$install_dir"
ln -s "$ext_certs" "$install_dir/server/node/ssl/certificate"

rc=0
run_update "$install_dir/update.sh" "$STUBS" "$log" || rc=$?
if [ "$rc" -ne 0 ] \
    && grep -Fq "server/node/ssl/certificate" "$log" \
    && [ -L "$install_dir/server/node/ssl/certificate" ] \
    && [ "$(readlink "$install_dir/server/node/ssl/certificate")" = "$ext_certs" ] \
    && [ -f "$install_dir/server/node/old.js" ] \
    && [ ! -e "$install_dir/server/node/new.js" ] \
    && [ "$(cat "$install_dir/.installed-version")" = "v1.0.0" ] \
    && [ "$(cat "$ext_certs/server.crt")" = "CERT" ] \
    && [ "$(cat "$ext_certs/server.key")" = "KEY" ] \
    && assert_no_backup_left "$install_dir" "cert-symlink"; then
    pass "symlinked server/node/ssl/certificate aborts before replacing files and reports path"
else
    fail "symlinked server/node/ssl/certificate (rc=$rc)"
    sed 's/^/  | /' "$log" >&2
fi

# ── Test 2: Symlinked parent server/node/ssl directory ─────────────────────────
case_dir="$TEST_ROOT/case-parent-symlink"
install_dir="$case_dir/install"
ext_ssl="$case_dir/ext-ssl"
log="$case_dir/run.log"
mkdir -p "$ext_ssl/certificate"
printf 'CERT\n' > "$ext_ssl/certificate/server.crt"
make_install_dir "$install_dir"
rmdir "$install_dir/server/node/ssl"
ln -s "$ext_ssl" "$install_dir/server/node/ssl"

rc=0
run_update "$install_dir/update.sh" "$STUBS" "$log" || rc=$?
if [ "$rc" -ne 0 ] \
    && grep -Fq "server/node/ssl" "$log" \
    && [ -L "$install_dir/server/node/ssl" ] \
    && [ -f "$install_dir/server/node/old.js" ] \
    && [ ! -e "$install_dir/server/node/new.js" ] \
    && [ "$(cat "$ext_ssl/certificate/server.crt")" = "CERT" ] \
    && assert_no_backup_left "$install_dir" "parent-symlink"; then
    pass "symlinked server/node/ssl parent aborts before replacing files and reports path"
else
    fail "symlinked server/node/ssl parent (rc=$rc)"
    sed 's/^/  | /' "$log" >&2
fi

# ── Test 3: Dangling symlink at server/node/ssl/certificate ────────────────────
case_dir="$TEST_ROOT/case-dangling-symlink"
install_dir="$case_dir/install"
log="$case_dir/run.log"
make_install_dir "$install_dir"
ln -s "$case_dir/does-not-exist" "$install_dir/server/node/ssl/certificate"

rc=0
run_update "$install_dir/update.sh" "$STUBS" "$log" || rc=$?
if [ "$rc" -ne 0 ] \
    && grep -Fq "server/node/ssl/certificate" "$log" \
    && [ -L "$install_dir/server/node/ssl/certificate" ] \
    && [ -f "$install_dir/server/node/old.js" ] \
    && [ ! -e "$install_dir/server/node/new.js" ] \
    && assert_no_backup_left "$install_dir" "dangling-symlink"; then
    pass "dangling symlink at server/node/ssl/certificate aborts before replacing files and reports path"
else
    fail "dangling symlink at server/node/ssl/certificate (rc=$rc)"
    sed 's/^/  | /' "$log" >&2
fi

# ── Test 4: Regular file at server/node/ssl/certificate ────────────────────────
case_dir="$TEST_ROOT/case-file-not-dir"
install_dir="$case_dir/install"
log="$case_dir/run.log"
make_install_dir "$install_dir"
printf 'not a dir\n' > "$install_dir/server/node/ssl/certificate"

rc=0
run_update "$install_dir/update.sh" "$STUBS" "$log" || rc=$?
if [ "$rc" -ne 0 ] \
    && grep -Fq "server/node/ssl/certificate" "$log" \
    && [ -f "$install_dir/server/node/ssl/certificate" ] \
    && [ "$(cat "$install_dir/server/node/ssl/certificate")" = "not a dir" ] \
    && [ -f "$install_dir/server/node/old.js" ] \
    && [ ! -e "$install_dir/server/node/new.js" ] \
    && assert_no_backup_left "$install_dir" "file-not-dir"; then
    pass "non-directory server/node/ssl/certificate aborts before replacing files and reports path"
else
    fail "non-directory server/node/ssl/certificate (rc=$rc)"
    sed 's/^/  | /' "$log" >&2
fi

# ── Test 5: Real certificate dir with symlinked individual cert files ──────────
case_dir="$TEST_ROOT/case-file-symlinks"
install_dir="$case_dir/install"
ext_certs="$case_dir/ext-certs"
log="$case_dir/run.log"
mkdir -p "$ext_certs"
printf 'CERT\n' > "$ext_certs/server.crt"
printf 'KEY\n' > "$ext_certs/server.key"
make_install_dir "$install_dir"
mkdir -p "$install_dir/server/node/ssl/certificate"
ln -s "$ext_certs/server.crt" "$install_dir/server/node/ssl/certificate/server.crt"
ln -s "$ext_certs/server.key" "$install_dir/server/node/ssl/certificate/server.key"

rc=0
run_update "$install_dir/update.sh" "$STUBS" "$log" || rc=$?
if [ "$rc" -eq 0 ] \
    && [ -f "$install_dir/server/node/new.js" ] \
    && [ ! -e "$install_dir/server/node/old.js" ] \
    && [ -L "$install_dir/server/node/ssl/certificate/server.crt" ] \
    && [ -L "$install_dir/server/node/ssl/certificate/server.key" ] \
    && [ "$(cat "$install_dir/server/node/ssl/certificate/server.crt")" = "CERT" ] \
    && [ "$(cat "$install_dir/server/node/ssl/certificate/server.key")" = "KEY" ] \
    && [ "$(cat "$install_dir/server/node/ssl/certificate/README.md")" = "shipped readme" ] \
    && [ "$(cat "$install_dir/.installed-version")" = "v2.0.0" ] \
    && assert_no_backup_left "$install_dir" "file-symlinks"; then
    pass "real certificate directory with symlinked individual files stays preserved"
else
    fail "real certificate directory with symlinked individual files (rc=$rc)"
    sed 's/^/  | /' "$log" >&2
fi

# ── Test 6: Invoke update.sh through a symlink to the installation root ────────
case_dir="$TEST_ROOT/case-symlink-root"
real_dir="$case_dir/real"
link_dir="$case_dir/link"
ext_user="$case_dir/ext-user"
log="$case_dir/run.log"
mkdir -p "$ext_user"
printf 'keep me\n' > "$ext_user/secret.txt"
make_install_dir "$real_dir"
mkdir -p "$real_dir/server/node/ssl/certificate"
printf 'CERT\n' > "$real_dir/server/node/ssl/certificate/server.crt"
ln -s "$ext_user" "$real_dir/user-link"
ln -s "$real_dir" "$link_dir"

rc=0
run_update "$link_dir/update.sh" "$STUBS" "$log" "$case_dir" || rc=$?
if [ "$rc" -eq 0 ] \
    && [ -f "$real_dir/server/node/new.js" ] \
    && [ ! -e "$real_dir/server/node/old.js" ] \
    && [ "$(cat "$real_dir/server/node/ssl/certificate/server.crt")" = "CERT" ] \
    && [ "$(cat "$real_dir/server/node/ssl/certificate/README.md")" = "shipped readme" ] \
    && [ "$(cat "$real_dir/save/data.txt")" = "save data" ] \
    && [ "$(cat "$real_dir/user-note.txt")" = "user note" ] \
    && [ -L "$real_dir/user-link" ] \
    && [ "$(cat "$ext_user/secret.txt")" = "keep me" ] \
    && [ "$(cat "$real_dir/.installed-version")" = "v2.0.0" ] \
    && assert_no_backup_left "$real_dir" "symlink-root"; then
    pass "invoking update.sh via symlinked install root succeeds cleanly"
else
    fail "invoking update.sh via symlinked install root (rc=$rc)"
    sed 's/^/  | /' "$log" >&2
fi

# ── Test 7: cd into symlinked install root and run ./update.sh ─────────────────
case_dir="$TEST_ROOT/case-symlink-root-cwd"
real_dir="$case_dir/real"
link_dir="$case_dir/link"
log="$case_dir/run.log"
make_install_dir "$real_dir"
ln -s "$real_dir" "$link_dir"

rc=0
run_update "./update.sh" "$STUBS" "$log" "$link_dir" || rc=$?
if [ "$rc" -eq 0 ] \
    && [ -f "$real_dir/server/node/new.js" ] \
    && [ ! -e "$real_dir/server/node/old.js" ] \
    && [ "$(cat "$real_dir/save/data.txt")" = "save data" ] \
    && [ "$(cat "$real_dir/user-note.txt")" = "user note" ] \
    && [ "$(cat "$real_dir/.installed-version")" = "v2.0.0" ] \
    && assert_no_backup_left "$real_dir" "symlink-root-cwd"; then
    pass "running ./update.sh from inside symlinked install root succeeds cleanly"
else
    fail "running ./update.sh from inside symlinked install root (rc=$rc)"
    sed 's/^/  | /' "$log" >&2
fi

# ── Summary ────────────────────────────────────────────────────────────────────
printf '\nResult: %d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
