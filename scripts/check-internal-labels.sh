#!/bin/sh
# Fail when tracked files carry internal planning labels that mean nothing
# to a reader outside the project: delivery-slice names, work-item codes,
# private note names or links, and personal paths. Comments and docs should
# describe the code and the decision, not the plan that produced them.
#
# Not checked, because they cannot change: migrations already on the base
# ref (sqlx checksums each applied migration) and ADRs whose status is
# Accepted, Superseded, Deprecated or Withdrawn (an Accepted ADR changes
# only by a status move). Cargo.lock and this script are skipped too.
#
# Usage: check-internal-labels.sh [base-ref]. The base ref defaults to
# origin/main, else main. Without one, every migration is skipped.
#
# The check flags likely leftovers; it does not replace reading the diff.
# POSIX sh, so it gives the same result whichever shell runs it.
set -eu
cd "$(dirname "$0")/.."

migrations=crates/flight-academy-db/migrations/
base="${1:-}"
if [ -z "$base" ]; then
  for candidate in origin/main main; do
    if git rev-parse --verify -q "$candidate^{commit}" >/dev/null; then
      base=$candidate
      break
    fi
  done
fi

# One extended regular expression per line: a short name, a tab, the pattern.
tab=$(printf '\t')
patterns="slice-name${tab}Slice [A-Z]([^A-Za-z0-9]|\$)
work-item${tab}(^|[^A-Za-z0-9])C[12][a-z](\.[0-9]+)?([^A-Za-z0-9]|\$)
walking-skeleton-commit${tab}WS#[0-9]
walking-skeleton${tab}[Ww]alking[- ]skeleton
note-name${tab}feedback_[a-z_]+
lettered-pr${tab}(^|[^A-Za-z0-9])PR [A-Z]([^A-Za-z0-9]|\$)
note-link${tab}\[\[[a-z0-9]+(-[a-z0-9]+)+\]\]
personal-path${tab}/home/[a-z][a-z0-9_-]*/(Programming|\.[a-z])"

# Positional parameters hold the exclude pathspecs. Using "$@" rather than
# a split string keeps word splitting out of it, which shells handle
# differently.
set --

# Migrations already on the base are applied somewhere and cannot change;
# a migration new in this change is checked like any other file.
if [ -n "$base" ]; then
  if ! git rev-parse --verify -q "$base^{commit}" >/dev/null; then
    echo "base ref '$base' is not a commit in this clone" >&2
    exit 2
  fi
  applied=$(git ls-tree -r --name-only "$base" -- "$migrations")
  while IFS= read -r file; do
    [ -n "$file" ] && set -- "$@" ":(exclude)$file"
  done <<EOF
$applied
EOF
else
  echo "no base ref: skipping every migration" >&2
  set -- "$@" ":(exclude)$migrations"
fi

# Frozen ADRs. The Status row is read loosely (spacing, a trailing note, a
# CRLF line ending), and an ADR is skipped only when its status clearly
# names a frozen state, so an unreadable row is checked, not skipped.
for adr in docs/architecture/ADR-[0-9][0-9][0-9]-*.md; do
  [ -f "$adr" ] || continue
  adr_status=$(tr -d '\r' <"$adr" |
    sed -n 's/^|[[:space:]]*\*\*Status\*\*[[:space:]]*|[[:space:]]*\([^|]*\)|.*$/\1/p' |
    head -n 1)
  case "$adr_status" in
    Accepted* | Superseded* | Deprecated* | Withdrawn*)
      set -- "$@" ":(exclude)$adr" ;;
  esac
done

hits=0
while IFS="$tab" read -r name pattern; do
  [ -n "$name" ] || continue
  # git grep exits 1 for no match; anything higher is an error (a bad
  # pattern or pathspec) and must not read as "none".
  rc=0
  found=$(git grep -nIE -e "$pattern" -- . \
    ':(exclude)Cargo.lock' \
    ':(exclude)scripts/check-internal-labels.sh' \
    "$@") || rc=$?
  if [ "$rc" -gt 1 ]; then
    echo "git grep failed (exit $rc) on pattern '$name'" >&2
    exit 2
  fi
  if [ -n "$found" ]; then
    printf '%s\n' "$found" | while IFS= read -r line; do
      printf '%s  [%s]\n' "$line" "$name"
    done
    hits=$((hits + $(printf '%s\n' "$found" | wc -l)))
  fi
done <<EOF
$patterns
EOF

if [ "$hits" -gt 0 ]; then
  echo "internal labels: $hits line(s) above; describe the code or decision instead" >&2
  exit 1
fi
echo "internal labels: none"
