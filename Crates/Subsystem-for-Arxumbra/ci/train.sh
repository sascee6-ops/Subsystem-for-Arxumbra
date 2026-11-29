#!/usr/bin/env bash
set -u
BIN=$(readlink -f "$1")
HERE=$(dirname "$(readlink -f "$0")")
source "$HERE/setup.sh"

send() {
  local n
  n=$(grep -c "^done" uinput.log)
  echo "$1" >&3
  for i in $(seq 1 600); do
    [ "$(grep -c "^done" uinput.log)" -gt "$n" ] && break
    sleep 0.1
  done
}

client() {
  sudo env XDG_RUNTIME_DIR=/tmp/xdg WAYLAND_DISPLAY=wayland-1 "$@" > /dev/null 2>&1 &
}

drop() {
  sudo pkill -f "^weston-" 2> /dev/null
  sleep 1
}

session() {
  sudo rm -rf /tmp/xdg
  sudo mkdir -p /tmp/xdg
  sudo chmod 700 /tmp/xdg
  sudo env XDG_RUNTIME_DIR=/tmp/xdg LIBSEAT_BACKEND=seatd COMPOSITOR_DRM_DEVICE=$CARD "$BIN" > "comp.$1.log" 2>&1 &
  CP=$!
  for i in $(seq 1 100); do
    sudo test -S /tmp/xdg/wayland-1 && break
    sleep 0.1
  done
  sleep 1
  "$2"
  drop
  echo "key ctrl alt bs" >&3
  for i in $(seq 1 100); do kill -0 $CP 2> /dev/null || break; sleep 0.1; done
  if kill -0 $CP 2> /dev/null; then
    echo "TRAIN $1 quit FAILED"
    sudo pkill -9 -f "^$BIN"
  else
    echo "TRAIN $1 quit ok"
  fi
  tail -n 3 "comp.$1.log"
}

core() {
  send "move 5 3 60"
  send "move -4 2 60"
  send "click left"
  send "click right"
  send "key a"
  client weston-simple-shm
  client weston-simple-shm
  sleep 3
  echo "TRAIN core alive clients=$(pgrep -c -f '^weston-')"
  send "wiggle 3 60"
  send "move 6 -4 50"
  send "click left"
  for i in 1 2 3; do client weston-simple-shm; done
  sleep 3
  send "wiggle 3 90"
  send "move -8 5 80"
  send "click left"
  drop
  sleep 1
  for i in 1 2 3 4 5 6; do client weston-simple-shm; done
  sleep 3
  send "wiggle 2 120"
  drop
  sleep 2
}

extra() {
  for c in weston-smoke weston-flower weston-clickdot weston-simple-damage weston-resizor weston-stacking weston-subsurfaces weston-scaler weston-presentation-shm; do
    if command -v $c > /dev/null; then client $c; echo "TRAIN extra client $c started"; else echo "TRAIN extra client $c missing"; fi
  done
  sleep 3
  echo "TRAIN extra alive clients=$(pgrep -c -f '^weston-')"
  send "move 7 4 60"
  send "click left"
  send "wiggle 3 60"
  send "move -6 -3 60"
  send "click left"
  sleep 3
  drop
  sleep 1
}

session core core
session extra extra
sudo pkill -9 -x weston 2> /dev/null
sudo pkill seatd
sudo pkill -f uinput.py
exit 0
