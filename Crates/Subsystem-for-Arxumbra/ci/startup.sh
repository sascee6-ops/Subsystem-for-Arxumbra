#!/usr/bin/env bash
set -u
BIN=$(readlink -f "$1")
LABEL=$2
WARM=${3:-15}
COLD=${4:-5}
HERE=$(dirname "$(readlink -f "$0")")
source "$HERE/setup.sh"

once() {
  sudo rm -rf /tmp/xdg
  sudo mkdir -p /tmp/xdg
  sudo chmod 700 /tmp/xdg
  if [ "$1" = cold ]; then
    sync
    echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null
  fi
  : > seen.out
  sudo timeout 30 python3 "$HERE/measure.py" seen /tmp/xdg/wayland-1 > seen.out &
  local poller=$!
  for i in $(seq 1 200); do grep -q ready seen.out && break; sleep 0.1; done
  local t0=$(date +%s%N)
  sudo env XDG_RUNTIME_DIR=/tmp/xdg LIBSEAT_BACKEND=seatd COMPOSITOR_DRM_DEVICE=$CARD "$BIN" > comp.log 2>&1 &
  CP=$!
  wait $poller
  if [ "$(wc -l < seen.out)" -ge 2 ]; then echo $(( ($(tail -n 1 seen.out) - t0) / 1000 )); else echo 99999999; tail -n 5 comp.log >&2; fi
  sleep 0.5
  echo "key ctrl alt bs" >&3
  for i in $(seq 1 100); do kill -0 $CP 2> /dev/null || break; sleep 0.1; done
  kill -0 $CP 2> /dev/null && sudo pkill -9 -f "^$BIN"
  sleep 0.3
}

series() {
  local values=()
  for i in $(seq 1 "$2"); do values+=("$(once "$1")"); done
  printf '%s\n' "${values[@]}" | sort -n | awk -v label="$LABEL" -v mode="$1" '{ v[NR]=$1; s+=$1 } END { if (NR) printf "E2E %s startup_%s n=%d min_ms=%.1f p50_ms=%.1f p95_ms=%.1f max_ms=%.1f mean_ms=%.1f\n", label, mode, NR, v[1]/1000, v[int((NR+1)/2)]/1000, v[int(NR*0.95+0.5)]/1000, v[NR]/1000, s/NR/1000 }'
}

once warm > /dev/null
series warm "$WARM"
series cold "$COLD"
sudo pkill seatd
sudo pkill -f uinput.py
exit 0
