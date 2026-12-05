#!/usr/bin/env bash
# Alternating A/B for the join index-pushdown ceiling probe.
#
# Both arms are prebuilt and copied next to this script's output dir, so no compilation ever
# overlaps timing, and the order flips with round parity so host drift cannot land on one arm.
# Peer cases (sqlite/duckdb) run in both arms unchanged and act as the drift control: if they move,
# read the lin delta against them, not in absolute terms.
set -uo pipefail
D="benches/results/2026-12-05-join-pushdown-ceiling"
ROUNDS="${ROUNDS:-12}"
# Log prefix, so a later round cannot overwrite the logs an existing report cites
# (ab- = the 12-round specialized-site run; ext- = the extended generic + disk probe).
PREFIX="${PREFIX:-ab-}"
# Refuse to time a machine that is busy elsewhere: absolute timings drift ~2x under background load,
# and a saturated host makes the min-of-mean comparison meaningless rather than merely noisy.
CORES=$(sysctl -n hw.ncpu 2>/dev/null || nproc 2>/dev/null || getconf _NPROCESSORS_ONLN)
LOAD=$(uptime | awk -F'load averages?:' '{print $2}' | awk '{print $1}' | tr -d ',')
OVER=${MAX_LOAD:-$(echo "$CORES" | awk '{print $1*1.25}')}
if [ "$(echo "$LOAD > $OVER" | bc -l)" = "1" ] && [ -z "${SKIP_LOAD_CHECK:-}" ]; then
  echo "ABORT: 1-minute load $LOAD exceeds ${OVER} of $CORES cores." >&2
  echo "       Wait for the host to quiet down, or set SKIP_LOAD_CHECK=1 to override deliberately." >&2
  exit 3
fi
printf 'host ok: load %s / %s cores\n' "$LOAD" "$CORES"
[ -x "$D/bin-nopush" ] && [ -x "$D/bin-pushdown" ] || {
  echo "missing saved binaries in $D" >&2
  exit 1
}
# Provenance, not mtime: restoring a probe patch by copy makes src/*.rs newer than the arm built from
# the patched file, so an mtime comparison against engine sources is backwards by construction. Only
# the bench source is mtime-checked (the probe never touches it); the engine-side identity is carried
# by arms-manifest.txt, written when each arm was saved, and is echoed per round into the logs.
[ -f "$D/arms-manifest.txt" ] || {
  echo "ABORT: $D/arms-manifest.txt is missing - no provenance for the arms, so the A/B is unquotable" >&2
  exit 2
}
for arm in nopush pushdown; do
  [ "$D/bin-$arm" -nt benches/compare.rs ] || {
    echo "ABORT: $D/bin-$arm is older than benches/compare.rs - rebuild the arm" >&2
    exit 2
  }
done
for r in $(seq 1 "$ROUNDS"); do
  if [ $((r % 2)) -eq 0 ]; then ORDER="pushdown nopush"; else ORDER="nopush pushdown"; fi
  for arm in $ORDER; do
    shasum -a 256 "$D/bin-$arm" | cut -c1-16
    # Covariate per round: this round ran under load, so absolute ns is not comparable across days.
    # It must land *inside* the log, after the truncate below - writing it to stdout only (as this
    # script did until round 3) leaves the artifact without the covariate it claims to carry.
    ROUND_LOAD=$(uptime | awk -F'load averages?:' '{print $2}' | awk '{print $1}')
    echo "load: $ROUND_LOAD"
    { echo "--- arms-manifest ---"; cat "$D/arms-manifest.txt"; echo "load: $ROUND_LOAD"; } >"$D/$PREFIX$arm-r$r.log"
    "$D/bin-$arm" --filter join --profile quick >>"$D/$PREFIX$arm-r$r.log" 2>&1 || {
      echo "ROUND_FAILED: $arm $r" >&2
      exit 1
    }
    printf "round %s %-9s rows %s\n" "$r" "$arm" "$(grep -c '^| compare/' "$D/$PREFIX$arm-r$r.log")"
  done
done
python3 scripts/summarize_join_pushdown.py "$D" "$PREFIX" | tee "$D/summary-${PREFIX%-}.txt"
