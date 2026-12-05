#!/usr/bin/env bash
# Bitmap index before/after measurement.
#
# Both arms (indexed / not indexed) live in one binary, so there is no cross-process
# ordering to alternate: each round re-runs the whole suite and the summarizer takes
# min-of-mean across rounds per case.
set -uo pipefail
OUT="benches/results/$(date +%Y-%m-%d)-bitmap-index-effect"
mkdir -p "$OUT"
N="${LIN_BENCH_N:-100000}"
ROUNDS="${ROUNDS:-9}"

echo "== build release bench ==" | tee "$OUT/build.log"
# This workspace lands bench binaries under target/release/build/lin/<hash>/out/, so read the
# path from cargo's JSON instead of globbing target/release/deps.
cargo build --release --bench bitmap --message-format json >"$OUT/build.json" 2>"$OUT/build.log"
BIN="$(python3 - "$OUT/build.json" <<'INNER'
import json, sys
found = ""
for line in open(sys.argv[1]):
    line = line.strip()
    if not line.startswith("{"):
        continue
    try:
        m = json.loads(line)
    except json.JSONDecodeError:
        continue
    if m.get("reason") == "compiler-artifact" and m.get("executable") \
            and m.get("target", {}).get("name") == "bitmap":
        found = m["executable"]
print(found)
INNER
)"
if [ ! -x "${BIN:-/nonexistent}" ]; then
  BIN="$(find target/release/build -name 'bitmap-*' -type f ! -name '*.d' 2>/dev/null | head -1)"
fi
if [ ! -x "${BIN:-/nonexistent}" ]; then
  echo "BUILD_FAILED: no bitmap bench binary" >&2
  tail -5 "$OUT/build.log" >&2
  exit 1
fi
echo "binary: $BIN" | tee -a "$OUT/build.log"
shasum -a 256 "$BIN" | tee "$OUT/provenance.txt"

# Effect proof must pass before any timing is meaningful.
if ! LIN_BENCH_N="$N" "$BIN" --list >"$OUT/effect-proof.log" 2>&1; then
  echo "EFFECT_PROOF_FAILED" >&2
  tail -25 "$OUT/effect-proof.log" >&2
  exit 1
fi
echo "== effect proof passed ==" | tee -a "$OUT/effect-proof.log"

for r in $(seq 1 "$ROUNDS"); do
  echo "-- round $r --"
  LIN_BENCH_N="$N" "$BIN" --profile quick --samples "${SAMPLES:-40}" --max-iterations 1 \
    >"$OUT/round-$r.log" 2>&1
done
echo "== rounds complete: $ROUNDS =="
python3 scripts/summarize_bitmap_effect.py "$OUT" | tee "$OUT/summary.md"
echo "== report dir: $OUT =="
