#!/usr/bin/env bash
# Compile-time budget: an A/B comparison, not an absolute gate.
#
# Builds examples/bench-resources (23 Resource models, a 221-route
# `routes!` table, both `path!` spellings) twice on THIS machine, in one run: at the
# base revision and at HEAD. Dependencies are prebuilt for each side first, so the
# number is the cost of expanding the derive and `routes!` and type-checking their
# output. The figure compared is the median CPU time (user + sys) of N clean builds
# per side, runs interleaved (base, head, base, head, ...) so machine drift hits both
# sides alike. HEAD is flagged when it costs more than THRESHOLD times the base.
#
#   scripts/compile-budget.sh                 # base = merge-base with origin/main
#   BUDGET_BASE_REF=<sha> scripts/compile-budget.sh
#
# Non-blocking by design: a regression prints a `::warning::` annotation (under
# GitHub Actions) and a table in $GITHUB_STEP_SUMMARY, and the script still exits 0.
# BUDGET_STRICT=1 turns a regression into exit status 1 for local use.
#
# Environment:
#   BUDGET_BASE_REF   revision to compare against (default: merge-base of HEAD and
#                     origin/main; HEAD~1 when that is HEAD itself)
#   BUDGET_RUNS       clean builds per side (default 3)
#   BUDGET_THRESHOLD  warn above this HEAD/base CPU ratio (default 1.15)
#   BUDGET_STRICT     1 = exit 1 on a regression
#   CARGO_TARGET_DIR  root of the build directories. Defaults to a DEDICATED directory,
#                     target/compile-budget (with base/ and head/ below it), so the
#                     measurement never shares build products with the everyday
#                     target/ directory or between the two sides
#
# Same flags on both sides, pinned so the compile cannot be hidden: no rustc wrapper
# (a wrapper such as sccache turns the rebuild into a cache hit, or runs it in a
# server process whose CPU time is invisible here), CARGO_INCREMENTAL=0, and
# line-tables-only debug info.
#
# Transition: if the base revision predates the fixture (this crate was added together
# with this script), the fixture is copied into the base checkout and its `path!`
# samples are rewritten to the base's `p!` spelling. Once the base contains the
# fixture, this is skipped and both sides build their own copy untouched.
set -euo pipefail

cd "$(dirname "$0")/.."
root="$(pwd)"

crate="bench-resources"
runs="${BUDGET_RUNS:-3}"
threshold="${BUDGET_THRESHOLD:-1.15}"
strict="${BUDGET_STRICT:-0}"

# Two target directories under one dedicated root: cargo derives a workspace member's
# artifact hash from its path *relative to the workspace root*, so two checkouts sharing
# one target dir would reuse each other's proc-macro build and measure the wrong code.
budget_target="${CARGO_TARGET_DIR:-$root/target/compile-budget}"
unset CARGO_TARGET_DIR
export RUSTC_WRAPPER=""
export CARGO_BUILD_RUSTC_WRAPPER=""
export CARGO_INCREMENTAL=0
export CARGO_PROFILE_DEV_DEBUG=line-tables-only

head_rev="$(git rev-parse HEAD)"
base_ref="${BUDGET_BASE_REF:-}"
if [[ -z "$base_ref" ]]; then
  base_ref="$(git merge-base HEAD origin/main 2>/dev/null || true)"
  if [[ -z "$base_ref" || "$base_ref" == "$head_rev" ]]; then
    base_ref="$(git rev-parse HEAD~1 2>/dev/null || true)"
  fi
fi
if [[ -z "$base_ref" ]] || ! git cat-file -e "$base_ref^{commit}" 2>/dev/null; then
  echo "compile-budget: cannot resolve a base revision (shallow clone? set BUDGET_BASE_REF)"
  exit 0
fi
base_rev="$(git rev-parse "$base_ref")"
echo "==> base ${base_rev:0:12}  vs  head ${head_rev:0:12}  (target dirs under $budget_target)"

base_dir="$(mktemp -d)"
cleanup() {
  git -C "$root" worktree remove --force "$base_dir" >/dev/null 2>&1 || true
  rm -rf "$base_dir"
}
trap cleanup EXIT
git worktree add --detach "$base_dir" "$base_rev" >/dev/null

if [[ ! -d "$base_dir/examples/$crate" ]]; then
  echo "==> base predates the fixture: overlaying it, with p! samples"
  cp -R "examples/$crate" "$base_dir/examples/$crate"
  sed -i 's|^    "examples/site",$|    "examples/site",\n    "examples/bench-resources",|' "$base_dir/Cargo.toml"
  python3 -I - "$base_dir/examples/$crate/src/samples.rs" <<'PY'
import re, sys
path = sys.argv[1]
src = open(path).read()
# `path!("/a/{id}", id = x)` -> `p!("/a/{}", x)`: the base only knows `p!` and the
# normalized spelling, positional.
src = src.replace("path!(", "p!(")
src = re.sub(r'"(/[^"]*)"', lambda m: '"' + re.sub(r"\{\*?\w+\}", lambda g: "{*}" if g.group(0).startswith("{*") else "{}", m.group(1)) + '"', src)
src = re.sub(r"(?<![?\w])[a-z_]+ = (?=[a-z_0-9])", "", src)
open(path, "w").write(src)
PY
fi

# CPU seconds (user + sys) of the cargo/rustc children, not wall-clock: shared runners
# swing wall time by 2x while the CPU time of the same compile stays within a few percent.
measure() { # <workspace dir> <target dir>
  CARGO_TARGET_DIR="$2" python3 -I - "$1" "$crate" <<'PY'
import resource, subprocess, sys
ws, crate = sys.argv[1], sys.argv[2]
subprocess.run(["cargo", "clean", "-p", crate], cwd=ws,
               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
before = resource.getrusage(resource.RUSAGE_CHILDREN)
subprocess.run(["cargo", "build", "-p", crate], cwd=ws,
               stdout=subprocess.DEVNULL, stderr=sys.stderr, check=True)
after = resource.getrusage(resource.RUSAGE_CHILDREN)
print("%.2f" % ((after.ru_utime - before.ru_utime) + (after.ru_stime - before.ru_stime)))
PY
}

echo "==> prebuilding dependencies on both sides (not measured)"
(cd "$base_dir" && CARGO_TARGET_DIR="$budget_target/base" cargo build -p "$crate")
CARGO_TARGET_DIR="$budget_target/head" cargo build -p "$crate"

base_samples=()
head_samples=()
for i in $(seq 1 "$runs"); do
  b="$(measure "$base_dir" "$budget_target/base")"
  h="$(measure "$root" "$budget_target/head")"
  echo "run $i: base ${b}s  head ${h}s"
  base_samples+=("$b")
  head_samples+=("$h")
done

median() { printf '%s\n' "$@" | sort -n | awk '{ a[NR] = $1 } END { print a[int((NR + 1) / 2)] }'; }
base_med="$(median "${base_samples[@]}")"
head_med="$(median "${head_samples[@]}")"
ratio="$(awk -v h="$head_med" -v b="$base_med" 'BEGIN { printf "%.3f", h / b }')"
delta="$(awk -v r="$ratio" 'BEGIN { printf "%+.1f", (r - 1) * 100 }')"
regressed=0
if awk -v r="$ratio" -v t="$threshold" 'BEGIN { exit !(r > t) }'; then regressed=1; fi

echo "median CPU over $runs clean builds of $crate: base ${base_med}s, head ${head_med}s, ratio ${ratio} (${delta}%), threshold ${threshold}"

if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
  {
    echo "### Compile-time budget: \`$crate\`"
    echo
    echo "| | revision | median CPU (s) |"
    echo "|---|---|---|"
    echo "| base | \`${base_rev:0:12}\` | ${base_med} |"
    echo "| head | \`${head_rev:0:12}\` | ${head_med} |"
    echo
    echo "Ratio **${ratio}** (${delta}%), warning threshold ${threshold}. Clean builds, deps prebuilt, no rustc wrapper, ${runs} interleaved runs per side, same runner."
    if [[ $regressed -eq 1 ]]; then echo; echo "**Regression above threshold.**"; fi
  } >> "$GITHUB_STEP_SUMMARY"
fi

if [[ $regressed -eq 1 ]]; then
  msg="${crate} compiles ${delta}% slower than its base (CPU ratio ${ratio} > ${threshold}); base ${base_med}s, head ${head_med}s"
  if [[ -n "${GITHUB_ACTIONS:-}" ]]; then
    echo "::warning title=compile-time budget::${msg}"
  else
    echo "WARNING: ${msg}"
  fi
  [[ "$strict" == "1" ]] && exit 1
fi
exit 0
