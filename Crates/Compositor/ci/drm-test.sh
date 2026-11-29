#!/usr/bin/env bash
set -u
BIN=$(readlink -f "$1")
HERE=$(dirname "$(readlink -f "$0")")
W=$(mktemp -d)
cd "$W"
fail=0

check() {
  if "$@"; then echo "PASS: $*"; else echo "FAIL: $*"; fail=1; fi
}

sudo modprobe vkms
sudo modprobe uinput
sudo mount -t debugfs none /sys/kernel/debug 2>/dev/null
CARD=
IDX=
for c in /sys/class/drm/card[0-9]*; do
  case "$c" in *-*) continue ;; esac
  if [[ $(readlink -f "$c/device") == *vkms* ]]; then
    IDX=${c##*card}
    CARD=/dev/dri/card$IDX
  fi
done
echo "vkms device: $CARD (minor $IDX)"
check test -n "$CARD"
D=/sys/kernel/debug/dri/$IDX/crtc-0/crc

sudo seatd -g video -l debug > seatd.log 2>&1 &
sleep 1
mkfifo cmd
(sudo python3 "$HERE/uinput.py" < cmd > uinput.log 2>&1 &)
exec 3> cmd
for i in $(seq 1 50); do grep -q ready uinput.log && break; sleep 0.1; done
sudo udevadm settle
sleep 1

sudo mkdir -p /tmp/xdg
sudo chmod 700 /tmp/xdg
sudo env XDG_RUNTIME_DIR=/tmp/xdg LIBSEAT_BACKEND=seatd COMPOSITOR_DRM_DEVICE=$CARD RUST_BACKTRACE=1 "$BIN" > comp.log 2>&1 &
CP=$!
sleep 6
check kill -0 $CP
check sudo test -S /tmp/xdg/wayland-1

shot() {
  sudo python3 "$HERE/screenshot.py" "$CARD" "$1.png" >> shots.txt 2> "$1.err"
  cat "$1.err"
}
shot idle
check grep -Eq "dominant \(5[4-8], 5[4-8], 5[4-8]\)" idle.err
check grep -q "^size " idle.err

echo auto | sudo tee $D/control > /dev/null
snap() {
  for try in 1 2 3; do
    sudo timeout 4 cat $D/data > snap.out 2> snap.err &
    P=$!
    sleep 1
    echo "$1" >&3
    wait $P
    grep -q . snap.err || break
    sleep 1
  done
  awk 'NF>1{print $2}' snap.out | tail -n 1
}
A=$(snap "move 3 0 20")
B=$(snap "move 8 8 80")
sudo env XDG_RUNTIME_DIR=/tmp/xdg WAYLAND_DISPLAY=wayland-1 weston-simple-shm > client.log 2>&1 &
sleep 2
sudo timeout 4 cat $D/data > snap.out 2> snap.err
C=$(awk 'NF>1{print $2}' snap.out | sort -u | wc -l)
cat snap.err
echo "crc after small move: $A"
echo "crc after large move: $B"
echo "distinct crc with client: $C"
check test -n "$A"
check test -n "$B"
check test "$A" != "$B"
check test "$C" -ge 3
check pgrep -x weston-simple-s
echo "move -5 -5 100" >&3
sleep 2
shot client
check grep -Eq "distinct [0-9]{2,}" client.err
check pgrep -x weston-simple-s

if [ -n "${TELEMETRY:-}" ]; then
  echo "=== telemetry"
  RP=$(pgrep -n -f "^$BIN")
  ps -o pid,rss,vsz,pcpu,time,nlwp -p "$RP"
  sudo grep -E "VmHWM|VmRSS|Threads" /proc/$RP/status
fi
echo "key ctrl alt bs" >&3
for i in $(seq 1 60); do kill -0 $CP 2>/dev/null || break; sleep 0.1; done
check bash -c "! kill -0 $CP 2>/dev/null"
wait $CP
RC=$?
check test "$RC" -eq 0

sudo pkill weston-simple-s
sudo pkill seatd
sudo pkill -f uinput.py
echo "=== screenshots"; cat shots.txt
echo "=== compositor log"; cat comp.log
echo "=== client log"; head -20 client.log
echo "=== seatd log"; tail -30 seatd.log
echo "=== uinput log"; cat uinput.log
echo "=== dmesg"; sudo dmesg | tail -20
exit $fail
