#!/usr/bin/env bash
set -u
BIN=$(readlink -f "$1")
LABEL=$2
HERE=$(dirname "$(readlink -f "$0")")
source "$HERE/setup.sh"

m() { sudo timeout 90 python3 "$HERE/measure.py" "$@"; }

sudo rm -rf /tmp/xdg
sudo mkdir -p /tmp/xdg
sudo chmod 700 /tmp/xdg
sudo env XDG_RUNTIME_DIR=/tmp/xdg LIBSEAT_BACKEND=seatd COMPOSITOR_DRM_DEVICE=$CARD "$BIN" > comp.log 2>&1 &
CP=$!
for i in $(seq 1 100); do sudo test -S /tmp/xdg/wayland-1 && break; sleep 0.1; done
sleep 1
RP=$(pgrep -n -f "^$BIN")
for i in 1 2 3 4 5 6 7 8; do
  sudo env XDG_RUNTIME_DIR=/tmp/xdg WAYLAND_DISPLAY=wayland-1 weston-simple-shm > /dev/null 2>&1 &
done
sleep 4
echo "E2E $LABEL loop_8clients $(m loop "$RP" 12)"
echo "wiggle 12 120" >&3
echo "E2E $LABEL loop_8clients_wiggle $(m loop "$RP" 12)"
sudo pkill -f "^weston-"
sleep 1
echo "E2E $LABEL loop_idle $(m loop "$RP" 6)"
echo "key ctrl alt bs" >&3
for i in $(seq 1 100); do kill -0 $CP 2> /dev/null || break; sleep 0.1; done
kill -0 $CP 2> /dev/null && sudo pkill -9 -f "^$BIN"
sudo pkill seatd
sudo pkill -f uinput.py
exit 0
