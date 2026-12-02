#!/bin/sh
# Wrap any command so ferroping knows when it starts, how long it took, whether it
# failed, and what it printed.
#
#   PING_URL=https://ping.example.com/ping/<ping-key> cron-wrapper.sh /usr/local/bin/backup.sh
#
# crontab:  0 3 * * *  PING_URL=https://... /usr/local/bin/cron-wrapper.sh /usr/local/bin/backup.sh
set -u
: "${PING_URL:?set PING_URL to the ping URL of the check}"
[ "$#" -gt 0 ] || { echo "usage: PING_URL=... $0 command [args...]" >&2; exit 64; }

# A run id ties /start to its completion even if runs overlap.
rid=$(cat /proc/sys/kernel/random/uuid 2>/dev/null || uuidgen 2>/dev/null || date +%s%N)
out=$(mktemp) || exit 1
trap 'rm -f "$out"' EXIT

curl -fsS -m 10 --retry 5 -o /dev/null "$PING_URL/start?rid=$rid" || true

"$@" >"$out" 2>&1
code=$?
cat "$out"

# Report the exit code, with the last 10 KB of output as the body.
tail -c 10240 "$out" | curl -fsS -m 10 --retry 5 -o /dev/null \
    --data-binary @- "$PING_URL/$code?rid=$rid" || true
exit "$code"
