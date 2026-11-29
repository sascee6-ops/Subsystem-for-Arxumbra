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

