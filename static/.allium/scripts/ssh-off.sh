#!/bin/sh

killall dropbear
# Restore the original read-only /etc/passwd.
umount /etc/passwd 2>/dev/null

# Nothing mounted is fine: a failure here stops the daemon from starting SSH.
exit 0
