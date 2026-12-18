#!/bin/sh
set -eu

if [ "$(id -u)" = "0" ]; then
    for dir in /app/save /app/backups; do
        if [ -d "$dir" ] && [ -w "$dir" ]; then
            chown -R pocketrisu:pocketrisu "$dir" || echo "Warning: failed to chown $dir" >&2
        fi
    done
    exec setpriv --reuid=10001 --regid=10001 --init-groups "$@"
fi

exec "$@"
