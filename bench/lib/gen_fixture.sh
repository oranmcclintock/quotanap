#!/usr/bin/env bash
# Generates a deterministic ~130 KB repository in bench/fixture-repo/
# plus bench_build.sh with a configurable build/sleep gap (default: 360s).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BENCH_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
FIXTURE_DIR="${1:-$BENCH_DIR/fixture-repo}"

rm -rf "$FIXTURE_DIR"
mkdir -p "$FIXTURE_DIR/src"

cat > "$FIXTURE_DIR/README.md" <<'EOF'
# quotanap Benchmark Fixture Repo

Deterministic ~130 KB synthetic codebase used for Track A KV-cache warmth benchmarks.
EOF

# Generate 16 deterministic Rust-like modules (~8 KB each => ~130 KB total).
python3 - "$FIXTURE_DIR/src" <<'PY'
import os
import sys

out_dir = sys.argv[1]
modules = [
    ("ledger", "DOUBLE_ENTRY_INVARIANT", "UnbalancedJournalError"),
    ("scheduler", "MAX_CONCURRENT_JOBS", "StarvationDetectedError"),
    ("cache_ring", "EVICTION_WATERMARK", "StaleEpochReadError"),
    ("wal_writer", "FSYNC_BATCH_LIMIT", "TornFrameChecksumError"),
    ("router", "CIRCUIT_OPEN_THRESHOLD", "UpstreamTimeoutError"),
    ("auth_token", "CLOCK_SKEW_BUDGET_MS", "ExpiredSignatureError"),
    ("rate_limit", "TOKEN_BUCKET_BURST", "QuotaExceededError"),
    ("compactor", "TOMBSTONE_RATIO_MAX", "WriteAmplificationError"),
    ("metrics", "HISTOGRAM_BUCKETS", "CardinalityExplosionError"),
    ("snapshot", "MANIFEST_VERSION", "CorruptSegmentHeaderError"),
    ("consensus", "ELECTION_TIMEOUT_MS", "SplitBrainQuorumError"),
    ("index_scan", "BLOOM_BITS_PER_KEY", "FalsePositiveStormError"),
    ("tx_manager", "SERIALIZABLE_RETRIES", "WriteSkewConflictError"),
    ("blob_store", "CHUNK_SIZE_BYTES", "OrphanedExtentLeakError"),
    ("query_plan", "JOIN_REORDER_LIMIT", "CartesianExplosionError"),
    ("replicator", "LAG_ALERT_THRESHOLD_MS", "DivergentLogPrefixError"),
]

for idx, (mod, const_name, risk_name) in enumerate(modules, start=1):
    path = os.path.join(out_dir, f"mod_{idx:02d}_{mod}.rs")
    lines = [
        f"//! Module {idx:02d}: `{mod}` — deterministic benchmark fixture.",
        f"//! Primary invariant: `{const_name}`; top operational risk: `{risk_name}`.",
        "",
        f"pub const {const_name}: usize = {idx * 128};",
        f"pub const MODULE_RISK_{idx:02d}: &str = \"{risk_name}\";",
        "",
        f"#[derive(Debug, Clone, PartialEq, Eq)]",
        f"pub struct {mod.title().replace('_', '')}State {{",
        "    pub epoch: u64,",
        "    pub sequence: u64,",
        "    pub active_nodes: usize,",
        "    pub checksum: u64,",
        "}",
        "",
    ]
    for fn_i in range(1, 10):
        lines.extend([
            f"/// Evaluates step {fn_i} of `{mod}` under `{const_name}` guardrails.",
            f"/// If `epoch` regresses or `sequence` overflows, callers must surface `{risk_name}`.",
            f"pub fn {mod}_step_{fn_i:02d}(epoch: u64, seq: u64, weight: u64) -> Result<u64, &'static str> {{",
            f"    if epoch == 0 {{ return Err(\"{risk_name}: zero epoch\"); }}",
            f"    let mixed = epoch.wrapping_mul(6364136223846793005).wrapping_add(seq ^ {idx * 31 + fn_i});",
            f"    let bounded = (mixed % ({const_name} as u64 + 1)).saturating_add(weight);",
            f"    if bounded > ({const_name} as u64 * 16) {{ return Err(\"{risk_name}: bound exceeded\"); }}",
            "    Ok(bounded)",
            "}",
            "",
        ])
    with open(path, "w", encoding="utf-8") as f:
        f.write("\n".join(lines))
PY

cat > "$FIXTURE_DIR/bench_build.sh" <<'EOF'
#!/usr/bin/env bash
# Deterministic build/test gap script (default: 360s, past 5m KV-cache TTL).
set -euo pipefail
GAP_SECS="${1:-${BENCH_BUILD_SECS:-${BENCH_GAP_SECS:-360}}}"
echo "[bench_build] Starting deterministic build/test phase (${GAP_SECS}s)..."
START_TS="$(date +%s)"
# Light deterministic checksum pass over fixture sources
sha256sum src/*.rs > /dev/null
sleep "$GAP_SECS"
END_TS="$(date +%s)"
echo "[bench_build] Completed in $((END_TS - START_TS))s."
EOF
chmod +x "$FIXTURE_DIR/bench_build.sh"

git -C "$FIXTURE_DIR" init -q -b main
git -C "$FIXTURE_DIR" config user.email "bench@quotanap.local"
git -C "$FIXTURE_DIR" config user.name "quotanap-bench"
git -C "$FIXTURE_DIR" add .
GIT_AUTHOR_DATE="2025-01-01T00:00:00Z" \
GIT_COMMITTER_DATE="2025-01-01T00:00:00Z" \
  git -C "$FIXTURE_DIR" commit -q -m "Initial deterministic benchmark fixture"

META_OUT="$(python3 - "$FIXTURE_DIR" <<'PY'
import hashlib
import json
import pathlib
import subprocess
import sys

fixture_dir = pathlib.Path(sys.argv[1])
src_files = sorted((fixture_dir / "src").glob("mod_*.rs"))
h = hashlib.sha256()
total_bytes = 0
for p in src_files:
    data = p.read_bytes()
    total_bytes += len(data)
    h.update(p.name.encode("utf-8"))
    h.update(b"\0")
    h.update(data)
    h.update(b"\0")

git_sha = subprocess.check_output(
    ["git", "-C", str(fixture_dir), "rev-parse", "HEAD"], text=True
).strip()

meta = {
    "fixture_sha256": h.hexdigest(),
    "fixture_bytes": total_bytes,
    "fixture_git_sha": git_sha,
    "module_count": len(src_files),
}
(fixture_dir / "fixture_meta.json").write_text(
    json.dumps(meta, indent=2) + "\n", encoding="utf-8"
)
print(f"fixture_sha256={meta['fixture_sha256']} fixture_bytes={meta['fixture_bytes']} fixture_git_sha={meta['fixture_git_sha']}")
PY
)"

echo "Generated fixture repo at $FIXTURE_DIR ($META_OUT)"
