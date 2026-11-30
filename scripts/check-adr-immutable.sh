#!/bin/sh
# Fail when an ADR's Status is not one of the values listed in
# docs/architecture/README.md, or when an ADR that is no longer a draft is
# changed in any way other than its Status row moving from Accepted to
# "Superseded by [ADR-NNN](ADR-NNN-title.md)" or to "Deprecated". ADRs are
# not rewritten; a changed decision is a new ADR that supersedes the old one.
#
# Draft and Proposed ADRs may change freely, including to Withdrawn.
# Superseded, Deprecated and Withdrawn ADRs are frozen. On every run, the
# chain of replacements from each Superseded ADR must end at an ADR that
# is Draft, Proposed, Accepted or Deprecated, and the Status column of the
# README's index must match each ADR's Status row.
#
# Compares the working tree (committed and uncommitted changes) against the
# merge base with the base ref: the first argument, else origin/main if
# present, else main. Portable POSIX sh: no shell-specific syntax, and no
# variable names or glob handling that differ between shells.
#
#   scripts/check-adr-immutable.sh [base-ref]
set -eu
cd "$(dirname "$0")/.."

base_ref=${1:-}
if [ -z "$base_ref" ]; then
  if git rev-parse --verify -q origin/main >/dev/null; then
    base_ref=origin/main
  else
    base_ref=main
  fi
fi
if ! git rev-parse --verify -q "$base_ref^{commit}" >/dev/null; then
  echo "base ref '$base_ref' is not a commit in this clone; fetch it or pass another" >&2
  exit 2
fi
base=$(git merge-base "$base_ref" HEAD)

adr_dir=docs/architecture
adr_glob="$adr_dir/ADR-[0-9]*.md"
tab=$(printf '\t')
nl='
'
failures=
fail() { failures="$failures  $1: $2$nl"; }

# The Status value of the first Status row in $1; empty when there is none.
# sed reads its whole input, so no writer upstream is cut off early.
status_of() {
  printf '%s\n' "$1" \
    | sed -n -E 's/^\| \*\*Status\*\* \| (.*) \|$/\1/p' \
    | sed -n 1p
}

# "label target number" for a "Superseded by [ADR-NNN](ADR-NNN-title.md)"
# status in $1; empty for anything else.
superseded_parts() {
  printf '%s\n' "$1" \
    | sed -n -E 's/^Superseded by \[(ADR-[0-9]{3})\]\(((ADR-[0-9]{3})-[A-Za-z0-9-]+\.md)\)$/\1 \2 \3/p'
}

# Statuses from the table in docs/architecture/README.md.
is_known_status() {
  case "$1" in
    Draft | Proposed | Accepted | Deprecated | Withdrawn) return 0 ;;
  esac
  [ -n "$(superseded_parts "$1")" ]
}

# For a Superseded ADR $1 with status $2: the link text matches its
# target, the target exists and is another ADR, and the chain of
# replacements from it ends at an ADR that is Draft, Proposed, Accepted
# or Deprecated. Checked on every run, not only when the status moves, so
# withdrawing a replacement fails while an ADR still points at it, and an
# ADR that replaced another can itself be superseded or deprecated. A
# chain that reaches an ADR it has already passed through is a loop.
check_superseded() {
  # shellcheck disable=SC2046 # split "label target number" into $2..$4
  set -- "$1" $(superseded_parts "$2")
  if [ "$2" != "$4" ]; then
    fail "$1" "link text $2 does not match its target $3"
    return
  elif [ "$adr_dir/$3" = "$1" ]; then
    fail "$1" "an ADR cannot supersede itself"
    return
  fi
  chain=$3
  next=$3
  while :; do
    if [ ! -f "$adr_dir/$next" ]; then
      fail "$1" "superseding ADR $adr_dir/$next does not exist (chain: $chain)"
      return
    fi
    next_status=$(status_of "$(cat "$adr_dir/$next")")
    case "$next_status" in
      Draft | Proposed | Accepted | Deprecated) return ;;
    esac
    parts=$(superseded_parts "$next_status")
    if [ -z "$parts" ]; then
      fail "$1" "chain of superseding ADRs ends at $next with status '$next_status' (chain: $chain)"
      return
    fi
    next=${parts#* }
    next=${next%% *}
    case " -> $chain -> " in
      *" -> $next -> "*)
        fail "$1" "chain of superseding ADRs loops: $chain -> $next"
        return
        ;;
    esac
    chain="$chain -> $next"
  done
}

# "file<TAB>status" for each row of the README's ADR index. The status is
# the second-to-last column, counted from the end so a title holding a
# pipe cannot shift it.
index_rows=$(awk -F'|' -v OFS="$tab" '
  /^\| \[ADR-[0-9][0-9][0-9]\]\(ADR-[0-9][0-9][0-9]-/ {
    file = $2; sub(/^[^(]*\(/, "", file); sub(/\).*$/, "", file)
    st = $(NF - 2); gsub(/^ +| +$/, "", st)
    print file, st
  }' "$adr_dir/README.md")

# Every ADR in the working tree carries a known status, matched by its
# row in the README's index.
for adr in "$adr_dir"/ADR-[0-9]*.md; do
  [ -f "$adr" ] || continue
  adr_status=$(status_of "$(cat "$adr")")
  if [ -z "$adr_status" ]; then
    fail "$adr" "no '| **Status** | ... |' row"
  elif ! is_known_status "$adr_status"; then
    fail "$adr" "status '$adr_status' is not one listed in $adr_dir/README.md"
  elif [ -n "$(superseded_parts "$adr_status")" ]; then
    check_superseded "$adr" "$adr_status"
  fi
  indexed=$(printf '%s\n' "$index_rows" \
    | awk -F"$tab" -v f="${adr##*/}" '$1 == f { print $2; n++ } END { if (n == 0) print "(not indexed)" }')
  if [ "$indexed" = "(not indexed)" ]; then
    fail "$adr" "no row in the $adr_dir/README.md index"
  elif [ "$indexed" != "$adr_status" ]; then
    fail "$adr" "status '$adr_status' but the $adr_dir/README.md index says '$indexed'"
  fi
done

changes=$(git diff --name-status -M "$base" -- "$adr_glob")

while IFS="$tab" read -r change adr new_path; do
  [ -n "$change" ] || continue
  base_status=$(status_of "$(git show "$base:$adr" 2>/dev/null || true)")
  case "$base_status" in
    Draft | Proposed | "") continue ;;
  esac

  case "$change" in
    D)
      fail "$adr" "an ADR with status '$base_status' cannot be deleted"
      continue
      ;;
    R*)
      fail "$adr" "an ADR with status '$base_status' cannot be renamed (to $new_path)"
      continue
      ;;
  esac

  diff=$(git diff -U0 "$base" -- "$adr")
  # Only lines after the first hunk marker: the ---/+++ file headers come
  # before it, and a content line that itself starts with "-- " or "++ "
  # must still count.
  hunks=$(printf '%s\n' "$diff" | sed -n '/^@@/,$p')
  removed=$(printf '%s\n' "$hunks" | sed -n '/^-/p')
  added=$(printf '%s\n' "$hunks" | sed -n '/^+/p')
  [ -z "$removed$added" ] && continue

  if [ "$base_status" != Accepted ]; then
    fail "$adr" "status is '$base_status'; the ADR is frozen"
    continue
  fi

  # Exactly one line out and one line in, and the line out is the Status row.
  case "$removed$added" in
    *"$nl"*) single=no ;;
    *) single=yes ;;
  esac
  if [ "$single" = no ] || [ -z "$removed" ] || [ -z "$added" ] \
     || [ -z "$(status_of "${removed#-}")" ]; then
    fail "$adr" "only the Status row of an Accepted ADR may change"
    continue
  fi

  new_status=$(status_of "${added#+}")
  [ "$new_status" = Deprecated ] && continue

  parts=$(superseded_parts "$new_status")
  if [ -z "$parts" ]; then
    fail "$adr" "an Accepted ADR may only become 'Deprecated' or 'Superseded by [ADR-NNN](ADR-NNN-title.md)', not '$new_status'"
    continue
  fi
  # The superseding ADR itself is checked for every Superseded ADR above.
done <<EOF
$changes
EOF

if [ -n "$failures" ]; then
  echo "ADR status check failed (vs $base_ref):"
  printf '%s' "$failures"
  echo "A changed decision is a new ADR that supersedes the old one; see $adr_dir/README.md."
  exit 1
fi
echo "ADR statuses valid; no ADR changed beyond a permitted status move (vs $base_ref)"
