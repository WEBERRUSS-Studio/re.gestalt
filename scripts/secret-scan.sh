#!/usr/bin/env bash
#
# scripts/secret-scan.sh — the credential guard.
#
# It runs on every push and pull request (the CI job "Secret scan") and
# locally — a hook baked into one checkout dies with that checkout, so the
# guard lives in the repo and runs in CI. The shape set is narrowed to what
# this repo's surface can carry.
#
# What it scans, and what it does not:
#   tree      every tracked file in the working tree (git grep, binaries skipped)
#   history   every revision reachable from HEAD (git rev-list HEAD — the
#             pushed line, not --all: --all is a full pre-publish sweep's
#             scope, this is the verification scope)
#   messages  every commit message reachable from HEAD
#   NOT raw objects or unpacked containers — that is a pre-publish sweep's
#   territory, run before a publish, not per push. A pattern that never
#   fires is untested, so --self-test proves every shape fires on a synthetic
#   sample, stays quiet on a near-miss, and every allow entry is a live
#   exception to at least one shape.
#
# The run is two phases, detection-then-triage: phase 1 extracts the unique
# match values per scope (one git invocation each) and audits them against
# the allow list; phase 2 — locations, the expensive per-revision pass — runs
# only where phase 1 found a non-allowed value. On a clean tree the whole run
# is three git passes.
#
# Hit triage: a pattern hit is not a leak until the complete shape is there.
# Every shape here requires the complete stored form — algorithm, parameters,
# salt AND checksum for the hash shapes, prefix plus token-length segment for
# the token shapes. Prose that *mentions* a shape (a docblock, a note
# describing the rule) is noise, decided here by the exact-string allow list,
# never by loosening a shape.
#
# Output is masked: violations report location, shape and value length — never
# the value. Printing a live credential to classify it writes the secret into
# the terminal, a CI log and a chat transcript.
#
# Parsing assumption: no tracked path contains a colon (verify after adding
# odd paths: `git ls-files | grep -c ':'`). A hit that does not parse is
# reported raw-masked, never dropped silently.
#
# Scope note: git grep sees tracked files only — which is exactly what can
# enter the public history. A file you are about to commit is covered once it
# is staged (`git add`), before it is committed.
#
# Usage: scripts/secret-scan.sh [--tree|--history|--messages|--self-test]
#        no scope argument = all three scopes. Exit 0 clean, 1 violation.

set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

# --- The shapes -------------------------------------------------------------
# Label and regex run in parallel; both arrays are indexed by the same i.
SHAPE_LABELS=(
  "argon2id hash"
  "bcrypt hash"
  "private key block"
  "url with embedded credential"
  "github classic token"
  "github fine-grained token"
)
SHAPES=(
  # A complete stored password hash: algorithm + parameters + salt + checksum.
  '\$argon2(id|i|d)\$v=[0-9]+\$m=[0-9]+,t=[0-9]+,p=[0-9]+\$[.A-Za-z0-9/+]{8,}\$[.A-Za-z0-9/+]{10,}'
  # …or bcrypt: cost prefix + 53-char salt-and-checksum.
  '\$2[aby]\$[0-9]{2}\$[./A-Za-z0-9]{53}'
  # Private key material of any shape.
  'BEGIN [A-Z ]*PRIVATE KEY'
  # A credential embedded in a URL. No scheme is spelled out on purpose: a
  # clone URL carries its credential under any scheme, and the allow list,
  # not the shape, decides the prose mentions.
  '://[^/@[:space:]]+:[^/@[:space:]]{4,}@'
  # The repo publishes on GitHub: its token families. The complete
  # shape is the prefix plus a token-length segment — a prose mention of the
  # bare prefix alone is not a shape (triage: shape, not keyword).
  'gh[pousr]_[A-Za-z0-9]{20,}'
  'github_pat_[A-Za-z0-9_]{20,}'
)

COMBINED="$(IFS='|'; echo "${SHAPES[*]}")"

# --- The reviewed exceptions -------------------------------------------------
# Exact strings only — never by file, never by pattern, or the exception
# becomes the hole. A match value must EQUAL one of these to be skipped; a
# real credential in the same position presents a different value and still
# fires. Every entry is proven a live exception by --self-test. Measured
# 2026-12-16: the tree carries no shape hit, so the list starts empty — it
# exists for the fixtures the suite may one day carry.
ALLOWS=(
)

# --- Phase 1: value audit ------------------------------------------------------
# One pass per scope extracts the unique match values; each is checked against
# the allow list. Non-allowed values accumulate (in memory, masked at every
# print) and trigger phase 2 for their scope.

declare -A BAD_VALUES=()   # value => scope label where first seen

audit_values() {
  # audit_values <scope label> — stdin: unique match values, one per line.
  local scope="$1" value
  while IFS= read -r value; do
    [ -z "$value" ] && continue
    if is_allowed "$value"; then
      continue
    fi
    if [ -z "${BAD_VALUES[$value]+x}" ]; then
      BAD_VALUES["$value"]="$scope"
    fi
  done
}

is_allowed() {
  local value="$1" allow
  for allow in "${ALLOWS[@]}"; do
    if [ "$value" = "$allow" ]; then
      return 0
    fi
  done
  return 1
}

# shape_of <value> — prints the label of the first shape the value matches.
# The value is INPUT here, never a pattern: it carries regex metacharacters.
shape_of() {
  local value="$1" i
  for i in "${!SHAPES[@]}"; do
    if printf '%s' "$value" | grep -qE "${SHAPES[$i]}"; then
      printf '%s' "${SHAPE_LABELS[$i]}"
      return 0
    fi
  done
  printf 'unknown'
}

# --- Phase 2: location report (only for scopes with a non-allowed value) -------
# explain_line <content> <location>
# Prints one report line per non-allowed match value found in <content>;
# prints nothing when every match is a reviewed exception. Never prints a value.
explain_line() {
  local content="$1" loc="$2" shape value i matched
  for i in "${!SHAPES[@]}"; do
    shape="${SHAPES[$i]}"
    matched="$(printf '%s' "$content" | grep -oE "$shape" || true)"
    [ -z "$matched" ] && continue
    while IFS= read -r value; do
      [ -z "$value" ] && continue
      if is_allowed "$value"; then
        continue
      fi
      printf 'VIOLATION %s [%s] (value redacted, %d chars)\n' \
        "$loc" "${SHAPE_LABELS[$i]}" "${#value}"
    done <<< "$matched"
  done
}

VIOLATIONS=0

report() {
  printf '%s\n' "$1" >&2
  VIOLATIONS=$((VIOLATIONS + 1))
}

report_tree_locations() {
  local hits hit file lineno content explained
  hits="$(git grep -nIE "$COMBINED" || true)"
  while IFS= read -r hit; do
    [ -z "$hit" ] && continue
    # Tree format: file:line:content
    if [[ "$hit" =~ ^([^:]+):([0-9]+):(.*)$ ]]; then
      file="${BASH_REMATCH[1]}"
      lineno="${BASH_REMATCH[2]}"
      content="${BASH_REMATCH[3]}"
      explained="$(explain_line "$content" "tree ${file}:${lineno}")" || true
      if [ -n "$explained" ]; then
        while IFS= read -r line; do report "$line"; done <<< "$explained"
      fi
    else
      # Unparseable (a colon in the path): report masked, never drop; a guard
      # that skips what it cannot parse is a hole.
      report "VIOLATION tree <unparsed location> (raw hit redacted)"
    fi
  done <<< "$hits"
}

report_history_locations() {
  local hits hit file lineno content explained
  local -a revs
  local -A seen=()
  mapfile -t revs < <(git rev-list HEAD)
  # The verification scope: the pushed line (HEAD's reachable history), not
  # --all. At hundreds of revisions the argument list is small — one git grep
  # pass. At tens of thousands switch to a batched pipeline instead.
  hits="$(git grep -nIE "$COMBINED" "${revs[@]}" || true)"
  while IFS= read -r hit; do
    [ -z "$hit" ] && continue
    # History format: rev:file:line:content
    if [[ "$hit" =~ ^([0-9a-f]+):([^:]+):([0-9]+):(.*)$ ]]; then
      file="${BASH_REMATCH[2]}"
      lineno="${BASH_REMATCH[3]}"
      content="${BASH_REMATCH[4]}"
      explained="$(explain_line "$content" "history ${file}:${lineno}")" || true
      if [ -n "$explained" ]; then
        # The same violation sits in every revision of the offending file;
        # dedupe the report by its text (the revisions are the noise).
        while IFS= read -r line; do
          if [ -z "${seen[$line]+x}" ]; then
            seen["$line"]=1
            report "$line"
          fi
        done <<< "$explained"
      fi
    else
      report "VIOLATION history <unparsed location> (raw hit redacted)"
    fi
  done <<< "$hits"
}

report_message_locations() {
  # git log --grep is the per-commit locator; the allow check runs per flagged
  # commit, so the locate cost lands only where a violation actually exists.
  local shas sha body explained
  shas="$(git log --grep="$COMBINED" -E --format='%H' HEAD || true)"
  [ -z "$shas" ] && return 0
  while IFS= read -r sha; do
    body="$(git log -1 --format=%B "$sha")"
    explained="$(explain_line "$body" "commit message ${sha:0:8}")" || true
    if [ -n "$explained" ]; then
      while IFS= read -r line; do report "$line"; done <<< "$explained"
    fi
  done <<< "$shas"
}

# --- Self-test ------------------------------------------------------------------
# A pattern that never fires is untested, and a dead allow entry is a hole that
# has stopped being reviewed. Both are proven here.

# fill <char> <count> — a run of one character. It exists so the self-test
# samples are built at runtime and never written as literals: this script is
# tracked, and the scanner scans itself like any other tracked file — a literal
# complete-shape sample here is a violation the guard would (correctly) report.
# The quote boundaries below interrupt every shape's character class, so the
# source text carries no complete shape; --tree staying clean with this file
# tracked is the empirical proof, and any future literal reintroduction turns
# CI red the same way.
fill() {
  local char="$1" count="$2" out="" i
  for ((i = 0; i < count; i++)); do
    out+="$char"
  done
  printf '%s' "$out"
}

self_test() {
  local failures=0
  local -a samples=(
    '$argon2id$v=19$m=65536,t=4,p=1$'"$(fill a 16)"'$'"$(fill b 31)"
    '$2y$10$'"$(fill . 53)"
    '-----BEGIN '"RSA PRIVATE KEY-----"
    '://user:'"$(fill s 9)"'@host'
    'ghp_'"$(fill a 36)"
    'github_pat_'"$(fill a 22)"
  )
  local -a near_misses=(
    '$argon2id$v='
    '$2y$10$short'
    'private key'
    '://user@host'
    'ghp_short'
    'github_pat_x'
  )
  local i shape sample near
  for i in "${!SHAPES[@]}"; do
    shape="${SHAPES[$i]}"
    sample="${samples[$i]}"
    near="${near_misses[$i]}"
    if ! printf '%s' "$sample" | grep -qE "$shape"; then
      echo "SELF-TEST FAIL: shape '${SHAPE_LABELS[$i]}' does not fire on its sample" >&2
      failures=$((failures + 1))
    fi
    if printf '%s' "$near" | grep -qE "$shape"; then
      echo "SELF-TEST FAIL: shape '${SHAPE_LABELS[$i]}' fires on its near-miss (too broad)" >&2
      failures=$((failures + 1))
    fi
  done
  local allow live
  for allow in "${ALLOWS[@]}"; do
    live=0
    for i in "${!SHAPES[@]}"; do
      if printf '%s' "$allow" | grep -qE "${SHAPES[$i]}"; then
        live=1
        break
      fi
    done
    if [ "$live" -eq 0 ]; then
      echo "SELF-TEST FAIL: allow entry is a dead exception (matches no shape)" >&2
      failures=$((failures + 1))
    fi
  done
  if [ "$failures" -gt 0 ]; then
    echo "SELF-TEST: $failures failure(s)" >&2
    return 1
  fi
  echo "SELF-TEST: ${#SHAPES[@]} shapes fire and stay quiet; ${#ALLOWS[@]} allow entries are live exceptions."
  return 0
}

# --- Main ------------------------------------------------------------------------

SCOPES=("$@")
if [ "${#SCOPES[@]}" -eq 0 ]; then
  SCOPES=(--tree --history --messages)
fi

if [ "${SCOPES[0]}" = "--self-test" ] && [ "${#SCOPES[@]}" -eq 1 ]; then
  self_test
  exit $?
fi

# Every scan run proves the contract first: a pattern that never fires is
# untested, a dead allow entry is a hole that stopped being reviewed.
self_test

want_tree=0 want_history=0 want_messages=0
for scope in "${SCOPES[@]}"; do
  case "$scope" in
    --tree) want_tree=1 ;;
    --history) want_history=1 ;;
    --messages) want_messages=1 ;;
    *) echo "usage: $0 [--tree|--history|--messages|--self-test]" >&2; exit 2 ;;
  esac
done

# Phase 1 — value audit, one pass per requested scope. The audit function runs
# on a here-string, never as a pipeline element: a pipeline would run it in a
# subshell and the accumulated violations would die with it.
if [ "$want_tree" -eq 1 ]; then
  tree_values="$(git grep -ohIE "$COMBINED" || true)"
  if [ -n "$tree_values" ]; then
    audit_values "tree" <<< "$(printf '%s\n' "$tree_values" | sort -u)"
  fi
fi
if [ "$want_history" -eq 1 ]; then
  rev_count="$(git rev-list --count HEAD)"
  if [ "$rev_count" -lt 2 ]; then
    # The fresh public history is a single commit: the tree scope
    # carries that whole surface, so this is a note, not a failure.
    echo "secret-scan: HEAD has $rev_count revision(s) — a single-commit or shallow checkout; the history scope adds nothing here (CI checks out with fetch-depth: 0)." >&2
  else
    mapfile -t revs < <(git rev-list HEAD)
    history_values="$(git grep -ohIE "$COMBINED" "${revs[@]}" || true)"
    if [ -n "$history_values" ]; then
      audit_values "history" <<< "$(printf '%s\n' "$history_values" | sort -u)"
    fi
  fi
fi
if [ "$want_messages" -eq 1 ]; then
  message_values="$(git log --format=%B HEAD | grep -oE "$COMBINED" || true)"
  if [ -n "$message_values" ]; then
    audit_values "messages" <<< "$(printf '%s\n' "$message_values" | sort -u)"
  fi
fi

if [ "${#BAD_VALUES[@]}" -eq 0 ]; then
  echo "secret-scan: clean (${SCOPES[*]}, ${#ALLOWS[@]} reviewed allows)."
  exit 0
fi

# Phase 2 — locations, only for the scopes phase 1 flagged.
echo "secret-scan: non-allowed credential shape(s) found — locating:" >&2
while IFS= read -r value; do
  printf '  [%s] %s (%d chars)\n' "${BAD_VALUES[$value]}" "$(shape_of "$value")" "${#value}" >&2
done < <(printf '%s\n' "${!BAD_VALUES[@]}")
if [ "$want_tree" -eq 1 ]; then report_tree_locations; fi
if [ "$want_history" -eq 1 ]; then report_history_locations; fi
if [ "$want_messages" -eq 1 ]; then report_message_locations; fi

echo "secret-scan: $VIOLATIONS violation(s) — remove the value, or add a reviewed exact-string allow entry with its reason." >&2
exit 1
