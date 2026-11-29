#!/usr/bin/env bash
set -u
BIN=$1
LABEL=$2
if [ "$BIN" != weston ]; then BIN=$(readlink -f "$BIN"); fi
HERE=$(dirname "$(readlink -f "$0")")
source "$HERE/setup.sh"

m() { sudo timeout 90 python3 "$HERE/measure.py" "$@"; }
emit() { echo "E2E $LABEL $*"; }
uin() {
  local key=$1 n
  n=$(grep -c "^done" uinput.log)
  echo "$2" >&3
  for i in $(seq 1 900); do
    [ "$(grep -c "^done" uinput.log)" -gt "$n" ] && break
    sleep 0.1
  done
  grep -E "^($key|error)" uinput.log | tail -n 1
}

sudo rm -rf /tmp/xdg
sudo mkdir -p /tmp/xdg
sudo chmod 700 /tmp/xdg
if [ "$BIN" = weston ]; then
  LAUNCH=(weston --backend=drm --drm-device=card$IDX --renderer=pixman --socket=wayland-1 --no-config)
  find_pid() { pgrep -n -x weston; }
else
  LAUNCH=("$BIN")
  find_pid() { pgrep -n -f "^$BIN"; }
fi

T0=$(date +%s%N)
sudo env XDG_RUNTIME_DIR=/tmp/xdg LIBSEAT_BACKEND=seatd COMPOSITOR_DRM_DEVICE=$CARD MIMALLOC_SHOW_STATS=1 "${LAUNCH[@]}" > comp.log 2>&1 &
CP=$!
emit startup_socket_ms "$(m socket "$T0" /tmp/xdg/wayland-1)"
sleep 3
RP=$(find_pid)
if [ -z "$RP" ] || ! sudo test -S /tmp/xdg/wayland-1; then
  emit startup FAILED
  cat comp.log
  sudo pkill seatd
  sudo pkill -f uinput.py
  exit 0
fi
emit pid "$RP"
echo auto | sudo tee $D/control > /dev/null
sleep 1

emit idle "$(m cpu "$RP" 5)"
emit input_latency_idle "$(uin latency "latency $D/data 40")"

pointer_load() {
  m crc $D/data 5 > crc.out &
  local waiter=$!
  echo "wiggle 5 120" >&3
  emit "pointer_wiggle_120hz_cpu" "$(m cpu "$RP" 5)"
  wait $waiter
  emit "pointer_wiggle_120hz_display" "$(cat crc.out)"
}
pointer_load

anim() {
  for i in $(seq 1 "$1"); do
    sudo env XDG_RUNTIME_DIR=/tmp/xdg WAYLAND_DISPLAY=wayland-1 weston-simple-shm > /dev/null 2>&1 &
  done
  sleep 3
  m crc $D/data 8 > crc.out &
  local waiter=$!
  emit "clients_$1_cpu" "$(m cpu "$RP" 8)"
  wait $waiter
  emit "clients_$1_display" "$(cat crc.out)"
  if [ "$1" = 1 ]; then
    emit input_latency_1_client "$(uin latency "latency $D/data 40")"
    if command -v strace > /dev/null; then
      sudo timeout -s INT 4 strace -c -f -p "$RP" -o strace.txt
      echo "E2E_STRACE $LABEL"
      head -n 14 strace.txt
    fi
  fi
  sudo pkill weston-simple-s
  sleep 2
}
anim 1
anim 4
anim 8
emit idle_after_clients "$(m cpu "$RP" 3)"

if [ "$BIN" = weston ]; then
  sudo kill "$RP"
else
  echo "key ctrl alt bs" >&3
fi
for i in $(seq 1 100); do kill -0 $CP 2>/dev/null || break; sleep 0.1; done
if kill -0 $CP 2>/dev/null; then
  echo "E2E $LABEL quit FAILED, killing"
  sudo kill -9 "$RP"
else
  emit quit ok
fi
sudo pkill -9 -x weston
sudo pkill seatd
sudo pkill -f uinput.py
echo "E2E_LOG $LABEL"
tail -n 30 comp.log
sleep 1
exit 0
