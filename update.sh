#!/bin/bash
# Every 5 minutes (interface-stock-update.timer): deploy master once CI on it is
# green (scripts/autodeploy.sh, which runs deploy.sh), and OS updates once a month.
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
"$DIR/scripts/autodeploy.sh"
# The apt timers are off (pi/setup.sh): OS updates once a month, at 01:00 on the 1st.
# With the read-only overlay on, an upgrade would be lost at the next boot, so:
# overlay off + reboot, the next run upgrades, overlay on + reboot.
# A failed upgrade leaves the card writable and does not reboot.
stamp=/var/tmp/apt-upgrade-$(date +%Y-%m)
if [ "$(date +%d%H)" = 0101 ] && [ ! -e "$stamp" ]; then
    if "$DIR/pi/overlay.sh" status | grep -q "now: on"; then
        "$DIR/pi/overlay.sh" off && sudo systemctl reboot
    else
        # /boot/firmware stays read-only without the overlay; a new kernel writes there.
        sudo mount -o remount,rw /boot/firmware &&
        sudo dpkg --configure -a &&
        sudo apt-get update -q &&
        sudo DEBIAN_FRONTEND=noninteractive apt-get -y -q -o Dpkg::Options::=--force-confold upgrade &&
        touch "$stamp" &&
        "$DIR/pi/overlay.sh" on && sudo systemctl reboot
    fi
fi
