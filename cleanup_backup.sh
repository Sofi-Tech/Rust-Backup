#!/bin/bash

echo "Cleaning up backup processes..."

# Kill rust_backup processes
pkill -f rust_backup

# Kill mongodump processes  
pkill -f mongodump

# Read mongodump PID from file and kill it specifically
if [ -f "/tmp/rust_backup_mongodump.pid" ]; then
    MONGODUMP_PID=$(cat /tmp/rust_backup_mongodump.pid)
    echo "Killing mongodump PID: $MONGODUMP_PID"
    kill -KILL -$MONGODUMP_PID 2>/dev/null || true
    kill -9 $MONGODUMP_PID 2>/dev/null || true
fi

# Remove lock files
rm -f /tmp/rust_backup_pid.lock
rm -f /tmp/rust_backup_mongodump.pid

# Force kill any remaining mongodump processes
pkill -9 -f mongodump

echo "Cleanup complete!"
