#!/bin/bash
# Spooled Backend - Backup Verification Script
#
# Verifies database backup integrity by restoring to a test database.
#
# Usage:
#   ./scripts/verify_backup.sh [backup_file]
#
# If no backup file specified, uses the latest backup.
#
# Run monthly to ensure backups are restorable.

set -euo pipefail

# Configuration
BACKUP_DIR="${BACKUP_DIR:-/var/backups/spooled}"
TEST_DB="spooled_backup_test_$$"

# Logging
log() {
    echo "[$(date '+%Y-%m-%d %H:%M:%S')] $1"
}

error() {
    echo "[$(date '+%Y-%m-%d %H:%M:%S')] ERROR: $1" >&2
}

TEST_DB_CREATED=0
WORK_LOG=$(mktemp)

cleanup() {
    rm -f "$WORK_LOG"
    [ "$TEST_DB_CREATED" = 1 ] || return 0
    log "Cleaning up test database..."
    # The test database is a full copy of the data: a failed drop must be seen.
    if ! psql "$DB_URL" -v ON_ERROR_STOP=1 -q -c "DROP DATABASE IF EXISTS $TEST_DB"; then
        error "Could not drop $TEST_DB: it holds a copy of your data, drop it by hand"
        exit 1
    fi
}

# Get backup file
BACKUP_FILE="${1:-$BACKUP_DIR/latest.dump}"

if [ ! -f "$BACKUP_FILE" ]; then
    error "Backup file not found: $BACKUP_FILE"
    exit 1
fi

# Get database connection (need admin access to create test db)
if [ -z "${DATABASE_DIRECT_URL:-}" ]; then
    if [ -z "${DATABASE_URL:-}" ]; then
        error "DATABASE_DIRECT_URL or DATABASE_URL must be set"
        exit 1
    fi
    DB_URL="$DATABASE_URL"
else
    DB_URL="$DATABASE_DIRECT_URL"
fi

# The test database is reached like the given one: same host, port, user,
# password and parameters, only the database name differs.
URL_PATTERN='^(postgres(ql)?://[^/?]*)(/[^?]*)?(\?.*)?$'
if [[ ! "$DB_URL" =~ $URL_PATTERN ]]; then
    error "The database URL must have the form postgres://user[:password]@host[:port]/database"
    exit 1
fi
TEST_URL="${BASH_REMATCH[1]}/$TEST_DB${BASH_REMATCH[4]}"
trap cleanup EXIT

log "Starting backup verification..."
log "Backup file: $BACKUP_FILE"
log "File size: $(du -h "$BACKUP_FILE" | cut -f1)"
log "File date: $(stat -c %y "$BACKUP_FILE" 2>/dev/null || stat -f %Sm "$BACKUP_FILE")"

# Create test database
log "Creating test database: $TEST_DB"
psql "$DB_URL" -v ON_ERROR_STOP=1 -q -c "CREATE DATABASE $TEST_DB"
TEST_DB_CREATED=1

# Restore backup
log "Restoring backup to test database..."
START_TIME=$(date +%s)

# A cut or damaged dump restores its tables and then fails on the data: stop there.
if ! pg_restore \
    --dbname="$TEST_URL" \
    --exit-on-error \
    --no-owner \
    --no-privileges \
    "$BACKUP_FILE" > "$WORK_LOG" 2>&1; then
    error "Restore failed:"
    tail -20 "$WORK_LOG" >&2
    exit 1
fi

END_TIME=$(date +%s)
DURATION=$((END_TIME - START_TIME))
log "Restore completed in ${DURATION}s"

# Verify data integrity
log "Verifying data integrity..."

JOBS_COUNT=$(psql "$TEST_URL" -t -c "SELECT COUNT(*) FROM jobs;" | tr -d ' ')
ORGS_COUNT=$(psql "$TEST_URL" -t -c "SELECT COUNT(*) FROM organizations;" | tr -d ' ')
WORKERS_COUNT=$(psql "$TEST_URL" -t -c "SELECT COUNT(*) FROM workers;" | tr -d ' ')
SCHEDULES_COUNT=$(psql "$TEST_URL" -t -c "SELECT COUNT(*) FROM schedules;" | tr -d ' ')

log "Data counts:"
log "  - Jobs: $JOBS_COUNT"
log "  - Organizations: $ORGS_COUNT"
log "  - Workers: $WORKERS_COUNT"
log "  - Schedules: $SCHEDULES_COUNT"

# Check for critical tables
TABLES=$(psql "$TEST_URL" -t -c "
    SELECT COUNT(*) FROM information_schema.tables 
    WHERE table_schema = 'public' AND table_type = 'BASE TABLE';
" | tr -d ' ')

log "  - Total tables: $TABLES"

if [ "$TABLES" -lt 5 ]; then
    error "Expected at least 5 tables, found $TABLES"
    exit 1
fi

# Check constraints
CONSTRAINTS=$(psql "$TEST_URL" -t -c "
    SELECT COUNT(*) FROM information_schema.table_constraints 
    WHERE table_schema = 'public';
" | tr -d ' ')

log "  - Constraints: $CONSTRAINTS"

log "=========================================="
log "BACKUP VERIFICATION SUCCESSFUL"
log "=========================================="
log "Backup: $BACKUP_FILE"
log "Restore time: ${DURATION}s"
log "Records verified: jobs=$JOBS_COUNT, orgs=$ORGS_COUNT"

echo "VERIFY_SUCCESS backup=$BACKUP_FILE tables=$TABLES jobs=$JOBS_COUNT"
