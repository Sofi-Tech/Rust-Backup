#!/bin/bash
# Stops a stuck rust_backup run and its own mongodump, then clears the lock.
set -u
STATE_DIR="${STATE_DIR:-/run/rust_backup}"
LOCK="$STATE_DIR/lock"

if [ -f "$LOCK" ]; then
    PID=$(cat "$LOCK")
    if grep -qa rust_backup "/proc/$PID/cmdline" 2>/dev/null; then
        echo "Stopping rust_backup (PID $PID)"
        kill -TERM "$PID"
        sleep 5
    fi
fi

for PGID in $(pgrep -f "mongodump --config=$STATE_DIR/mongodump.yaml" | xargs -r -n1 ps -o pgid= -p | sort -u); do
    echo "Stopping backup mongodump (process group $PGID)"
    kill -TERM -- "-$PGID" 2>/dev/null || true
done

if [ -S "$STATE_DIR/ssh.sock" ] && [ -n "${SSH_ORIGIN:-}" ]; then
    ssh -O exit -o "ControlPath=$STATE_DIR/ssh.sock" "$SSH_ORIGIN" 2>/dev/null || true
fi
rm -f "$LOCK" "$STATE_DIR/mongodump.yaml" "$STATE_DIR/ssh.sock" "$STATE_DIR/ssh.stderr"
echo "Cleanup complete."
