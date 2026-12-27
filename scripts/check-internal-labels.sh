#!/bin/sh
# Fail when tracked files carry internal planning labels that mean nothing
# to a reader outside the project: delivery-slice names, work-item codes,
# private note names or links, and personal paths. Comments and docs should
# describe the code and the decision, not the plan that produced them.
#
# Not checked, because they cannot change: applied migrations (sqlx
# checksums each one) and ADRs whose status is neither Draft nor Proposed
# (Accepted ADRs change only by a status move). Cargo.lock and this script
# are skipped too.
#
# The check flags likely leftovers; it does not replace reading the diff.
# POSIX sh, so it gives the same result whichever shell runs it.
set -eu
cd "$(dirname "$0")/.."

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

# Positional parameters hold one exclude pathspec per frozen ADR (any
# status other than Draft or Proposed). Using "$@" rather than a split
# string keeps word splitting out of it, which shells handle differently.
set --
for adr in docs/architecture/ADR-[0-9][0-9][0-9]-*.md; do
  [ -f "$adr" ] || continue
  adr_status=$(sed -n 's/^| \*\*Status\*\* | \(.*\) |$/\1/p' "$adr" | head -n 1)
  case "$adr_status" in
    Draft | Proposed) ;;
    *) set -- "$@" ":(exclude)$adr" ;;
  esac
done

hits=0
while IFS="$tab" read -r name pattern; do
  [ -n "$name" ] || continue
  found=$(git grep -nIE -e "$pattern" -- . \
    ':(exclude)crates/flight-academy-db/migrations/' \
    ':(exclude)Cargo.lock' \
    ':(exclude)scripts/check-internal-labels.sh' \
    "$@" || true)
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
