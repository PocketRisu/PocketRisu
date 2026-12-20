#!/bin/sh
set -eu

if [ "$(id -u)" = "0" ]; then
    for dir in /app/save /app/backups; do
        if [ -L "$dir" ]; then
            echo "Warning: refusing to chown symlink $dir" >&2
        elif [ -d "$dir" ] && [ -w "$dir" ]; then
            # Use physical non-dereferencing traversal (-h -P -R) and reject
            # symlinked mount roots so symlinks inside a volume cannot redirect
            # chown to files outside $dir.
            chown -hPR -- pocketrisu:pocketrisu "$dir" || echo "Warning: failed to chown $dir" >&2
        fi
    done
    exec setpriv --reuid=10001 --regid=10001 --init-groups --no-new-privs -- "$@"
fi

exec "$@"
