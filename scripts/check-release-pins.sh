#!/usr/bin/env bash
# Validate release versions and documentation. Git installs pin the CLI build's
# immutable source commit; the release-guard workflow checks actual emitted revs.
set -euo pipefail

cd "$(dirname "$0")/.."

expected_tag="${1:-}"
failures=0
warnings=0

red=''; green=''; yellow=''; bold=''; off=''
if [[ -t 1 ]]; then
  red=$'\033[31m'; green=$'\033[32m'; yellow=$'\033[33m'; bold=$'\033[1m'; off=$'\033[0m'
fi

fail() { printf '%sFAIL%s %s\n' "$red" "$off" "$1"; failures=$((failures + 1)); }
warn() { printf '%sWARN%s %s\n' "$yellow" "$off" "$1"; warnings=$((warnings + 1)); }
pass() { printf '%s ok %s %s\n' "$green" "$off" "$1"; }
note() { printf '     %s\n' "$1"; }

# Documents that record what *past* releases pinned. RELEASING.md step 3 calls
# these out explicitly: a statement of fact about an older release
# ("presence ships in v0.4.0") and historical records must not be rewritten to
# the new version, so they must not be checked against it either. Anything not
# on this list is treated as a live pin — so a new file with a stale pin fails
# loudly rather than being silently tolerated.
historical=(
  CHANGELOG.md
)

# ---------------------------------------------------------------------------
# 1. The CLI version that the release tag must name.
# ---------------------------------------------------------------------------
# Read through `cargo metadata` rather than grepping Cargo.toml: that resolves
# `version.workspace = true` the same way rustc does, so this is the literal
# CARGO_PKG_VERSION reported by the CLI. Grepping the root manifest would
# pass while onrush-cli quietly carried a version of its own.
cli_version="$(
  cargo metadata --no-deps --format-version 1 2>/dev/null | python3 -c '
import json, sys
pkgs = {p["name"]: p["version"] for p in json.load(sys.stdin)["packages"]}
print(pkgs.get("onrush-cli", ""))'
)"

if [[ -z "$cli_version" ]]; then
  fail "could not read onrush-cli's version from \`cargo metadata\` (does the workspace resolve?)"
  printf '\n%sguard could not run%s\n' "$bold" "$off"
  exit 1
fi

derived_tag="v${cli_version}"
printf '%sonrush-cli %s → release tag %s%s\n\n' "$bold" "$cli_version" "$derived_tag" "$off"

if [[ -n "$expected_tag" ]]; then
  if [[ "$expected_tag" == "$derived_tag" ]]; then
    pass "tag $expected_tag matches the CLI version"
  else
    fail "tag $expected_tag does NOT match the CLI version ($derived_tag)"
    note "The release tag and the CLI version must agree."
    note "Bump [workspace.package] version to ${expected_tag#v} first (RELEASING.md step 1),"
    note "then tag the merge commit."
  fi
else
  note "no tag argument — checking internal consistency and that $derived_tag is published on origin."
  note "The published-tag check fails until the tag is pushed; on a bump branch pass the tag instead."
  note "Pass the tag you intend to cut to check that too: $0 $derived_tag"
fi

# ---------------------------------------------------------------------------
# 2. Internal [workspace.dependencies] version entries.
# ---------------------------------------------------------------------------
# Cargo refuses to resolve if these disagree with the inherited version, so this
# mostly duplicates check 4 — but it names the offending line, which a cargo
# resolution error does not always do clearly.
stale_ws="$(
  grep -nE '^onrush[a-z-]* = \{[^}]*version = "[0-9]+\.[0-9]+\.[0-9]+"' Cargo.toml |
    grep -v "version = \"${cli_version}\"" || true
)"
if [[ -z "$stale_ws" ]]; then
  pass "[workspace.dependencies] internal versions all $cli_version"
else
  fail "[workspace.dependencies] entries not at $cli_version:"
  while IFS= read -r line; do note "Cargo.toml:$line"; done <<< "$stale_ws"
fi

# ---------------------------------------------------------------------------
# 3. The one hand-written version that cannot inherit.
# ---------------------------------------------------------------------------
# crates/onrush-mailer/Cargo.toml's onrush-jobs entry is a direct path dep with
# its own version, because a member cannot narrow an inherited dependency's
# default-features. It is the single easiest thing to miss in a bump, and it
# breaks `cargo metadata` rather than any test.
mailer_manifest=crates/onrush-mailer/Cargo.toml
mailer_jobs="$(grep -nE '^onrush-jobs = \{[^}]*version = "[0-9]+\.[0-9]+\.[0-9]+"' "$mailer_manifest" || true)"
if [[ -z "$mailer_jobs" ]]; then
  warn "no versioned onrush-jobs entry found in $mailer_manifest — did it change shape?"
  note "This check exists because that entry cannot use \`workspace = true\`."
elif [[ "$mailer_jobs" == *"version = \"${cli_version}\""* ]]; then
  pass "$mailer_manifest's hand-written onrush-jobs pin is $cli_version"
else
  fail "$mailer_manifest's onrush-jobs pin is not $cli_version:"
  note "$mailer_manifest:$mailer_jobs"
  note "It cannot inherit from the workspace — bump it by hand (RELEASING.md step 1)."
fi

# crates/onrush/src/lib.rs's `html_root_url` is the docs.rs base rustdoc uses to
# resolve intra-doc links from dependent crates. Nothing compiles differently when
# it is stale and no test reads it, so it sat at 0.1.0 through eight releases
# before anyone noticed — the exact rot profile the hand-written pins above have.
root_url_manifest=crates/onrush/src/lib.rs
root_url="$(grep -noE 'html_root_url = "https://docs\.rs/onrush/[0-9]+\.[0-9]+\.[0-9]+"' "$root_url_manifest" || true)"
if [[ -z "$root_url" ]]; then
  warn "no html_root_url found in $root_url_manifest — did it change shape?"
  note "This check exists because a stale one is invisible to the compiler."
elif [[ "$root_url" == *"/onrush/${cli_version}\""* ]]; then
  pass "$root_url_manifest's html_root_url is $cli_version"
else
  fail "$root_url_manifest's html_root_url is not $cli_version:"
  note "$root_url_manifest:$root_url"
  note "Bump it alongside the workspace version (RELEASING.md step 3)."
fi

# ---------------------------------------------------------------------------
# 4. The workspace resolves at all.
# ---------------------------------------------------------------------------
if cargo metadata -q --format-version 1 >/dev/null 2>&1; then
  pass "workspace resolves (\`cargo metadata\`)"
else
  fail "\`cargo metadata\` does not resolve — a version entry disagrees somewhere"
  note "Run \`cargo metadata\` directly for cargo's own message."
fi

# ---------------------------------------------------------------------------
# A versioned test dependency can require an unpublished sibling even when
# the local workspace builds. Check the manifests before tagging.
if cargo metadata --format-version 1 --no-deps | python3 -c '
import json, sys
packages = json.load(sys.stdin)["packages"]
names = {p["name"] for p in packages}
bad = [(p["name"], d["name"]) for p in packages if p["publish"] != []
       for d in p["dependencies"] if d["kind"] == "dev"
       and d["name"] in names and (not d.get("path") or d["req"] != "*")]
for source, target in bad:
    print(f"{source} -> {target} needs a path-only test dependency", file=sys.stderr)
sys.exit(bool(bad))
'; then
  pass "internal dev-dependencies are path-only"
else
  fail "check the internal dev-dependencies in RELEASING.md"
fi

# 5. Hand-written doc pins.
# ---------------------------------------------------------------------------
# Only pin-*shaped* occurrences: `tag = "vX.Y.Z"` and `--tag vX.Y.Z`. Prose that
# merely mentions a version ("presence ships in v0.4.0") is not written this way,
# which is what makes matching on shape safe where matching on the bare version
# string would not be.
# Audit reports and evidence preserve the dependency pins actually reviewed.
# They are historical records, not installation instructions for this release.
exclude_args=(--exclude-dir=audit --exclude-dir=target --exclude-dir=.git --exclude-dir=book --exclude-dir=node_modules)
for doc in "${historical[@]}"; do
  exclude_args+=("--exclude=$doc")
done

stale_pins="$(
  grep -rnoE '(tag = "v[0-9]+\.[0-9]+\.[0-9]+"|--tag v[0-9]+\.[0-9]+\.[0-9]+)' "${exclude_args[@]}" . |
    grep -vE "(tag = \"${derived_tag//./\\.}\"|--tag ${derived_tag//./\\.})" || true
)"
registry_pins="$(
  grep -rnoE 'onrush(-[a-z-]+)? = \{ version = "=[0-9]+\.[0-9]+\.[0-9]+"' "${exclude_args[@]}" . |
    grep -vF "version = \"=${cli_version}\"" || true
)"
stale_pins="$stale_pins$registry_pins"
if [[ -z "$stale_pins" ]]; then
  pass "hand-written doc pins all $derived_tag"
else
  fail "doc pins not at $derived_tag (RELEASING.md step 3):"
  while IFS= read -r line; do note "${line#./}"; done <<< "$stale_pins"
  note "If a hit is a statement of fact about an older release, it belongs in a"
  note "historical document — see this script's \`historical\` list."
fi

# ---------------------------------------------------------------------------
# 6. The changelog section is dated, not still "unreleased".
# ---------------------------------------------------------------------------
if grep -qE "^## ${cli_version//./\\.} — [0-9]{4}-[0-9]{2}-[0-9]{2}$" CHANGELOG.md; then
  pass "CHANGELOG.md has a dated ## $cli_version section"
  # The tag must point at the commit that dated the section. An
  # `## X (unreleased)` section above it that already holds bullets would ship
  # inside this tag (v0.16.0 did: its tag already carried the 0.17.0 entries).
  # Empty placeholders above it are fine.
  unreleased_bullets="$(
    awk -v dated="## ${cli_version} — " '
      index($0, dated) == 1 { exit }
      /^## .* \(unreleased\)$/ { sec = $0; next }
      /^## / { sec = ""; next }
      sec != "" && /^[-*] / { count[sec]++ }
      END { for (s in count) print s " (" count[s] " bullet(s))" }
    ' CHANGELOG.md
  )"
  if [[ -z "$unreleased_bullets" ]]; then
    pass "no unreleased CHANGELOG.md entries sit above ## $cli_version"
  else
    fail "CHANGELOG.md has unreleased entries above the dated $cli_version section:"
    while IFS= read -r line; do note "$line"; done <<< "$unreleased_bullets"
    note "bump the workspace version and date the section first (RELEASING.md step 2)."
  fi
elif grep -qE "^## ${cli_version//./\\.} \(unreleased\)$" CHANGELOG.md; then
  fail "CHANGELOG.md still marks $cli_version as (unreleased)"
  note "Retitle it to \`## $cli_version — $(date -u +%Y-%m-%d)\` and open a fresh"
  note "unreleased section above it (RELEASING.md step 2)."
else
  fail "CHANGELOG.md has no \`## $cli_version\` section at all"
  note "RELEASING.md step 2: every tagged version gets its own dated section."
fi

# Changelog fragments are folded into CHANGELOG.md before the section is dated;
# one left in changelog.d/ would be missing from this release's notes.
leftover="$(find changelog.d -maxdepth 1 -name '*.md' ! -name README.md 2>/dev/null | sort)"
if [[ -z "$leftover" ]]; then
  pass "no uncollected changelog fragments in changelog.d/"
else
  fail "changelog.d/ still holds fragments CHANGELOG.md does not have yet:"
  while IFS= read -r line; do note "$line"; done <<< "$leftover"
  note "run \`python3 scripts/changelog.py collect\` (RELEASING.md step 2)."
fi

# ---------------------------------------------------------------------------
# 7. Advisory: git pins on a branch rather than a tag.
# ---------------------------------------------------------------------------
# A crate added after the last tag may tell readers to use `branch = "main"`
# because no tag contains it yet. Once a release ships that crate the note is
# wrong. Advisory, because during development it is the correct instruction.
#
# Matched on the same line as `git = `, so this finds real dependency
# declarations and not prose that merely mentions the phrase — including this
# script's own comment, and RELEASING.md's description of the case.
branch_pins="$(
  grep -rn 'branch = "main"' "${exclude_args[@]}" --include='*.md' --include='*.toml' . |
    grep 'git = ' || true
)"
if [[ -n "$branch_pins" ]]; then
  warn "git pins on \`branch = \"main\"\` — if $derived_tag ships these, point them at the tag:"
  while IFS= read -r line; do note "${line#./}"; done <<< "$branch_pins"
fi

# ---------------------------------------------------------------------------
# 8. The tag the docs pin is actually published.
# ---------------------------------------------------------------------------
# Every check above is internal to the checkout, so a bump can land on main with
# docs telling people to depend on `tag = "vX.Y.Z"` while that tag was never
# pushed: v0.16.0 sat in that state for weeks and every copied dependency line
# failed to resolve. Ask the remote. Only in no-argument mode: with a tag
# argument the caller is either about to cut it (absent is correct) or the
# release-guard workflow is already running on it (present by construction).
# Offline (git exit 128) is a warning, not a failure, unless
# ONRUSH_REQUIRE_REMOTE_TAG=1 (for whoever scripts this where the network is
# expected to work). Any other exit code is a hard failure, never "offline".
# No `timeout` wrapper: it is GNU-only and missing on stock macOS.
if [[ -z "$expected_tag" ]]; then
  ls_rc=0
  GIT_TERMINAL_PROMPT=0 git ls-remote --exit-code --tags origin "refs/tags/${derived_tag}" \
    >/dev/null 2>&1 || ls_rc=$?
  if (( ls_rc == 0 )); then
    pass "tag $derived_tag is published on origin"
  elif (( ls_rc == 2 )); then
    fail "docs pin $derived_tag but \`git ls-remote --tags origin\` does not list it"
    note "After the bump is merged, tag the merge commit and push the tag (RELEASING.md step 5), or the pinned"
    note "dependency lines in README.md and docs/src fail to resolve."
  elif (( ls_rc != 128 )); then
    fail "\`git ls-remote --tags origin\` exited $ls_rc unexpectedly; cannot tell whether $derived_tag is published"
  elif [[ "${ONRUSH_REQUIRE_REMOTE_TAG:-}" == 1 ]]; then
    fail "could not reach origin to check that $derived_tag is published (ONRUSH_REQUIRE_REMOTE_TAG=1)"
  else
    warn "skipped the published-tag check: could not reach origin (offline?)"
    note "Re-run online, or set ONRUSH_REQUIRE_REMOTE_TAG=1 to make this a failure."
  fi
fi

# ---------------------------------------------------------------------------

printf '\n'
if (( failures > 0 )); then
  printf '%s%d check(s) failed%s' "$red" "$failures" "$off"
  (( warnings > 0 )) && printf ', %d warning(s)' "$warnings"
  printf '\n'
  exit 1
fi

printf '%sall checks passed%s' "$green" "$off"
(( warnings > 0 )) && printf ' (%d warning(s))' "$warnings"
printf '\n'
