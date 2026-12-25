#!/bin/sh
# Leaves the SD card marked clean, then runs the power-off command in $1.
# A card that stays busy never blocks the power-off.
exec </dev/null >/tmp/clean-shutdown.log 2>&1
card=/mnt/SDCARD
cd /
unset LD_PRELOAD

# The shells that started the daemon would reboot, or start it again, once it is gone.
ancestors=
pid=$PPID
while [ "${pid:-0}" -gt 1 ]; do
    ancestors="$pid $ancestors"
    pid=$(awk '/^PPid:/ { print $2 }' "/proc/$pid/status")
done
[ -z "$ancestors" ] || kill -STOP $ancestors

(sleep 10; "$1") &

# Processes with a file on the card open for writing.
writers() {
    ls -l /proc/[0-9]*/fd 2>/dev/null | awk -F/ -v card="-> $card/" '
        /^\/proc\// { pid = $3 }
        /^l.w/ && index($0, card) && pid > 1 && !seen[pid]++ { print pid }'
}

swapoff "$card/cachefile" 2>/dev/null
for signal in TERM KILL KILL; do
    sync
    mount -o remount,ro "$card" && break
    pids=$(writers)
    echo "SIG$signal to:" $pids
    [ -z "$pids" ] || kill -"$signal" $pids
    sleep 1
done
mount -o remount,ro "$card" || echo "card still busy"
sync
exec "$1"
