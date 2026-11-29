#!/usr/bin/env bash
set -u
HERE=$(dirname "$(readlink -f "$0")")
ROOT=$(cd "$HERE/../../.." && pwd)
OUT=${PGO_OUT:-$ROOT/pgo-out}
BOLT=${BOLT_DIR:-/usr/lib/llvm-20/bin}
mkdir -p "$OUT"
T=$(rustc +nightly -vV | sed -n 's/^host: //p')
export RUSTUP_MAX_RETRIES=10
rustup component add llvm-tools --toolchain nightly
PROFDATA=$(rustc +nightly --print sysroot)/lib/rustlib/$T/bin/llvm-profdata
RELOCS='"-C","link-arg=-Wl,--emit-relocs"'
BOLT_FULL="-reorder-blocks=ext-tsp -reorder-functions=hfsort -split-functions -split-all-cold -split-eh -icf=1 -use-gnu-stack -dyno-stats"
BOLT_MIN="-reorder-blocks=ext-tsp -reorder-functions=hfsort -icf=1 -use-gnu-stack -dyno-stats"

build() {
  (cd "$ROOT" && cargo +nightly build --bin subsystem-for-arxumbra --target "$T" --config net.retry=10 --release \
    --config profile.release.debug=false --config profile.release.opt-level=3 --config 'profile.release.lto="fat"' \
    --config profile.release.codegen-units=1 --config 'profile.release.panic="abort"' --config profile.release.strip=false \
    --config "target.$T.rustflags=[$1]") || return 1
  cp "$ROOT/target/$T/release/subsystem-for-arxumbra" "$2"
}

train() {
  bash "$HERE/train.sh" "$1" 2>&1 | tee "$1.train.log" | grep -E '^(TRAIN|FAIL)'
}

do_plain() {
  build "$RELOCS" "$OUT/plain.full" && strip -s -o "$OUT/plain" "$OUT/plain.full"
}

do_pgo() {
  rm -rf "$OUT/raw"
  build "\"-C\",\"profile-generate=$OUT/raw\"" "$OUT/pgo.inst" || return 1
  train "$OUT/pgo.inst"
  ls "$OUT"/raw/*.profraw > /dev/null 2>&1 || { echo "PGO no profraw written"; return 1; }
  echo "PGO profraw files=$(ls "$OUT"/raw/*.profraw | wc -l) bytes=$(cat "$OUT"/raw/*.profraw | wc -c)"
  "$PROFDATA" merge -o "$OUT/pgo.profdata" "$OUT/raw" || return 1
  build "\"-C\",\"profile-use=$OUT/pgo.profdata\",$RELOCS" "$OUT/pgo.full" && strip -s -o "$OUT/pgo" "$OUT/pgo.full"
}

do_bolt() {
  [ -x "$BOLT/llvm-bolt" ] || { echo "PGO llvm-bolt missing at $BOLT"; ls /usr/lib/llvm-*/bin/llvm-bolt; return 1; }
  rm -f "$OUT/$2".fdata*
  "$BOLT/llvm-bolt" "$1" -instrument -instrumentation-file="$OUT/$2.fdata" -instrumentation-file-append-pid -instrumentation-sleep-time=5 -instrumentation-no-counters-clear -o "$OUT/$2.inst" 2>&1 | tail -n 5
  [ -x "$OUT/$2.inst" ] || return 1
  train "$OUT/$2.inst"
  ls "$OUT/$2".fdata.* > /dev/null 2>&1 || { echo "PGO no bolt profile written"; return 1; }
  echo "PGO bolt profile files=$(ls "$OUT/$2".fdata.* | wc -l) bytes=$(cat "$OUT/$2".fdata.* | wc -c)"
  "$BOLT/merge-fdata" "$OUT/$2".fdata.* > "$OUT/$2.merged" || return 1
  "$BOLT/llvm-bolt" "$1" -data="$OUT/$2.merged" -o "$OUT/$2.full" $BOLT_FULL > "$OUT/$2.bolt.log" 2>&1 \
    || "$BOLT/llvm-bolt" "$1" -data="$OUT/$2.merged" -o "$OUT/$2.full" $BOLT_MIN > "$OUT/$2.bolt.log" 2>&1 \
    || { tail -n 20 "$OUT/$2.bolt.log"; return 1; }
  grep -E "^BOLT-(INFO|WARNING): (.*(functions|basic blocks|profile)|[0-9])" "$OUT/$2.bolt.log" | head -n 12
  strip -s -o "$OUT/$2" "$OUT/$2.full"
}

for v in "$@"; do
  S=$(date +%s)
  case $v in
    plain) do_plain ;;
    pgo) do_pgo ;;
    bolt) { [ -f "$OUT/plain.full" ] || do_plain; } && do_bolt "$OUT/plain.full" bolt ;;
    pgobolt) { [ -f "$OUT/pgo.full" ] || do_pgo; } && do_bolt "$OUT/pgo.full" pgobolt ;;
  esac
  if [ -x "$OUT/$v" ]; then
    echo "PGO $v ok seconds=$(( $(date +%s) - S )) binary_bytes=$(stat -c %s "$OUT/$v")"
  else
    echo "PGO $v FAILED seconds=$(( $(date +%s) - S ))"
  fi
done
exit 0
