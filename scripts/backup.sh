#!/bin/sh
# Take a consistent backup of the Carbonis data: the SQLite database and the
# uploaded files.
#
# Usage: scripts/backup.sh [backup-dir]     (default: ./backups)
#
# The database snapshot uses SQLite's online backup API, so it is safe to run
# while the server is up. Copies are written to the backup directory on the
# host and kept in the carbonis-data volume (/data/backups) as well.
#
# Restore with: scripts/restore.sh <db-file> [uploads-tgz]
set -eu

DIR="${1:-./backups}"
STAMP=$(date +%Y%m%d-%H%M%S)
mkdir -p "$DIR"

# Consistent SQLite snapshot (safe while the server runs).
docker compose exec -T carbonis mkdir -p /data/backups
docker compose exec -T carbonis \
    sqlite3 /data/carbonis.db ".backup '/data/backups/carbonis-$STAMP.db'"
docker compose cp "carbonis:/data/backups/carbonis-$STAMP.db" \
    "$DIR/carbonis-$STAMP.db"

# Uploaded files.
docker compose exec -T carbonis \
    tar czf "/data/backups/uploads-$STAMP.tgz" -C /data uploads
docker compose cp "carbonis:/data/backups/uploads-$STAMP.tgz" \
    "$DIR/uploads-$STAMP.tgz"

echo "backup written:"
echo "  $DIR/carbonis-$STAMP.db"
echo "  $DIR/uploads-$STAMP.tgz"
echo "(also kept in the carbonis-data volume under /data/backups)"