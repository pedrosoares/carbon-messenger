#!/bin/sh
# Restore a backup taken by scripts/backup.sh.
#
# Usage: scripts/restore.sh <db-file> [uploads-tgz]
#
# The server is stopped while the database is replaced, then started again.
# Pass the uploads archive too if you also want to restore uploaded files.
set -eu

DB="${1:?usage: scripts/restore.sh <db-file> [uploads-tgz]}"
UPLOADS="${2:-}"

# Make sure the carbonis container exists (docker compose cp needs it) but
# is not running, so the database file is not being written.
docker compose up -d --no-start carbonis
docker compose stop carbonis

# Copy the database in and put it in place. The WAL/SHM side files of the old
# database are removed so the restored file is used as-is, and ownership is
# fixed for the container's carbonis user (uid 10001). Files go through the
# shared /data volume (docker compose run gets a fresh /tmp), and
# --entrypoint sh is needed because the image's entrypoint is the server.
docker compose cp "$DB" carbonis:/data/carbonis.db.restore
docker compose run -T --rm --no-deps --user root --entrypoint sh carbonis -c '
    mv /data/carbonis.db.restore /data/carbonis.db
    rm -f /data/carbonis.db-wal /data/carbonis.db-shm
    chown 10001:10001 /data/carbonis.db
'

if [ -n "$UPLOADS" ]; then
    docker compose cp "$UPLOADS" carbonis:/data/uploads.tgz.restore
    docker compose run -T --rm --no-deps --user root --entrypoint sh carbonis -c '
        rm -rf /data/uploads
        tar xzf /data/uploads.tgz.restore -C /data
        rm -f /data/uploads.tgz.restore
        chown -R 10001:10001 /data/uploads
    '
fi

docker compose start carbonis
echo "restored; server restarted"