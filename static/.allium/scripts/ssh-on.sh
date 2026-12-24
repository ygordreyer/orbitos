#!/bin/sh
# Returns at once: the caller must not wait for a network that may never come.
# SSH_FORCE=1 starts SSH even when Settings has it off (daemon recovery only).

dir=$(dirname "$0")
(
    "$dir"/wait-for-wifi.sh || exit 1
    # SSH may have been switched off in Settings during the wait.
    [ -n "$SSH_FORCE" ] || grep -q '"ssh" *: *true' "$ROOT/.allium/state/wifi.json" || exit 0
    mkdir -p "$ROOT/.allium/state/dropbear"
    # Bind-mount a /etc/passwd with a blank-password root.
    # That lets stock `dropbear -B` allow passwordless login.
    if ! mount | grep -q " /etc/passwd "; then
        mount -o bind "$ROOT/.allium/etc/passwd" /etc/passwd
    fi
    "$ROOT/.allium/bin/dropbear" -R -B -p 22
) >/dev/null 2>&1 </dev/null &

exit 0
