#!/bin/bash
# Temporary: which ill-treatment leaves VideoToolbox stuck on a CI runner. Remove with its CI job.
# Usage: probe-videotoolbox.sh SCENARIO, in any folder; it works in a new temporary one.
set -u
scenario=$1
cd "$(mktemp -d)" || exit 1

# Waits $1 seconds at most for the processes that follow; fails if one is still there.
ended() {
  local tries=$(($1 * 10)) pid left
  shift
  for _ in $(seq $tries); do
    left=0
    for pid in "$@"; do kill -0 "$pid" 2>/dev/null && left=1; done
    [ $left = 0 ] && return 0
    sleep 0.1
  done
  return 1
}

# Runs a command for $1 seconds at most, and never waits for one that does not die: 124 then.
bounded() {
  local limit=$1 pid sampler
  shift
  "$@" > last.log 2>&1 < /dev/null &
  pid=$!
  if ended "$limit" $pid; then wait $pid; return; fi
  echo "still running after $limit s: $*"
  ps -o pid,stat,time,command -p $pid
  sample $pid 2 -mayDie > sample.txt 2>&1 < /dev/null &
  sampler=$!
  ended 15 $sampler || kill -9 $sampler 2>/dev/null
  sed '/^Binary Images/,$d' sample.txt | head -80
  kill -9 $pid 2>/dev/null
  return 124
}

say() {
  echo "SCENARIO $scenario: $1"
  echo "::notice title=probe-videotoolbox::SCENARIO $scenario: $1"
}

wedged() {
  say "WEDGED at step $1"
  tail -20 last.log
  ps -A -o pid,ppid,stat,time,command | grep -i -e '[f]fmpeg' -e '[V]TDecoder' -e '[V]TEncoder' -e '[v]ideocodec'
  exit 0
}

# A hardware encoding and a decoding by AVFoundation, both small; $1 is the step.
check() {
  bounded 20 ffmpeg -nostdin -v error -y -f lavfi -i testsrc2=s=320x180:r=30:d=1 \
    -c:v h264_videotoolbox -q:v 65 -pix_fmt yuv420p small.mp4 || wedged "$1 (encoding, exit $?)"
  bounded 20 ./decode reference.mp4 || wedged "$1 (decoding, exit $?)"
  echo "step $1: encoded and decoded"
}

# Starts an encoding of ten minutes of $1 with the other arguments and waits for its first picture.
start_long() {
  local name=$1
  shift
  : > "$name.progress"
  ffmpeg -nostdin -v error -progress "$name.progress" -y -f lavfi -i testsrc2=s=1280x720:r=30:d=600 \
    -c:v h264_videotoolbox "$@" -pix_fmt yuv420p -f mp4 "$name.mp4" > "$name.log" 2>&1 < /dev/null &
  LONG=$!
  for _ in $(seq 200); do
    grep -q '^frame=[1-9]' "$name.progress" && return 0
    kill -0 $LONG 2>/dev/null || break
    sleep 0.1
  done
  echo "no picture from the long encoding"
  cat "$name.log"
  kill -9 $LONG 2>/dev/null
  say "NOT RUN, the encoding to end never drew"
  exit 0
}

# Sends signal $1 to the long encoding, in the middle of it.
end_long() {
  sleep 1
  kill -"$1" $LONG
  if ended 10 $LONG; then
    wait $LONG
    echo "SIG$1: exit $?"
  else
    echo "SIG$1: still running after 10 s"
    ps -o pid,stat,time,command -p $LONG
    kill -9 $LONG
  fi
}

# $1 encodings of 1280x720 at once, ten seconds each.
together() {
  local i pids=()
  for i in $(seq "$1"); do
    ffmpeg -nostdin -v error -y -f lavfi -i testsrc2=s=1280x720:r=30:d=10 -c:v h264_videotoolbox -q:v 65 \
      -pix_fmt yuv420p "together$i.mp4" > "together$i.log" 2>&1 < /dev/null &
    pids+=($!)
  done
  if ! ended 60 "${pids[@]}"; then
    ps -o pid,stat,time,command -p "$(IFS=,; echo "${pids[*]}")"
    kill -9 "${pids[@]}" 2>/dev/null
    wedged "0 ($1 encodings at once still running after 60 s)"
  fi
  for i in "${pids[@]}"; do wait "$i"; echo "one of $1 at once: exit $?"; done
}

cat > decode.swift <<'SWIFT'
import AVFoundation
let asset = AVURLAsset(url: URL(fileURLWithPath: CommandLine.arguments[1]))
do {
    let image = try AVAssetImageGenerator(asset: asset).copyCGImage(at: .zero, actualTime: nil)
    print(image.width, image.height)
} catch {
    print(error)
    exit(1)
}
SWIFT
swiftc -suppress-warnings -o decode decode.swift || { say "NOT RUN, no decoder"; exit 0; }
# Made without VideoToolbox, so that the decoding check does not depend on its encoder.
ffmpeg -nostdin -v error -y -f lavfi -i testsrc2=s=320x180:r=30:d=1 -c:v libx264 -pix_fmt yuv420p reference.mp4 \
  || { say "NOT RUN, no reference clip"; exit 0; }
check "before the scenario"

case $scenario in
  a-sigkill) start_long one -q:v 65; end_long KILL ;;
  b-sigterm) start_long one -q:v 65; end_long TERM ;;
  c-sigint) start_long one -q:v 65; end_long INT ;;
  d-oversize)
    for args in "-q:v 65" "-require_sw 1 -b:v 12M"; do
      # shellcheck disable=SC2086
      bounded 60 ffmpeg -nostdin -v error -y -f lavfi -i testsrc2=s=5000x3000:r=30:d=1 \
        -c:v h264_videotoolbox $args -pix_fmt yuv420p big.mp4
      echo "5000x3000 $args: exit $?"
    done
    ;;
  e-parallel) together 2; together 3 ;;
  f-sigkill-software) start_long one -require_sw 1 -b:v 8M; end_long KILL ;;
  g-sigkill-busy)
    # As the tests did: killed while another encodes, a third starting at once.
    start_long other -q:v 65
    other=$LONG
    start_long one -q:v 65
    end_long KILL
    together 1
    LONG=$other
    end_long TERM
    ;;
  *) say "NOT RUN, unknown scenario"; exit 0 ;;
esac

for step in 1 2 3; do check $step; done
say OK
