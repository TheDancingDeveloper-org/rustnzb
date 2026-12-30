#!/usr/bin/env bash
set -euo pipefail

forbidden="$(printf '%s%s%s' 'sp' 'roo' 'ty')"
failures=0
fail() { printf 'migration policy: %s\n' "$1" >&2; failures=$((failures + 1)); }

if git grep -Iqi -- "$forbidden" HEAD --; then
  git grep -Ini -- "$forbidden" HEAD -- >&2 || true
  fail 'forbidden legacy identifier found in tracked content'
fi

workflow_matches="$(git grep -nE 'runs-on:[[:space:]]*(ubuntu|windows|macos)-|runs-on:[[:space:]]*.*(ubuntu|windows|macos|arm).*latest|runs-on:[[:space:]]*\$\{\{' HEAD -- '.github/workflows/*.yml' '.github/workflows/*.yaml' || true)"
# The shared runner policy also validates the job names within these files.
workflow_matches="$(grep -vE '^HEAD:\.github/workflows/(ci|policy|dependency-review|codeql|quality-schedule)\.yml:[0-9]+:[[:space:]]+runs-on: ubuntu-24\.04$' <<<"$workflow_matches" || true)"
workflow_matches="$(grep -vE '^HEAD:\.github/workflows/macos-dmg\.yml:[0-9]+:[[:space:]]+runs-on: macos-15$' <<<"$workflow_matches" || true)"
macos_other="$(git grep -nE 'runs-on:' HEAD -- .github/workflows/macos-dmg.yml | grep -vE ':[[:space:]]+runs-on: macos-15$' || true)"
if [[ -n "$macos_other" ]]; then
  printf '%s\n' "$macos_other" >&2
  fail 'macos-dmg.yml may only use macos-15'
fi
if [[ -n "$workflow_matches" ]]; then
  printf '%s\n' "$workflow_matches" >&2
  fail 'workflow selects an unapproved hosted or unresolved dynamic runner'
fi

if [[ -n "${GITHUB_BASE_REF:-}" ]]; then
  # Keep the base branch's ancestry available so rev-list only examines the
  # commits introduced by this pull request, even after the base advances.
  git fetch --no-tags origin "${GITHUB_BASE_REF}" >/dev/null 2>&1 || true
  base="origin/${GITHUB_BASE_REF}"
  commits="$(git rev-list --reverse "$base..HEAD" 2>/dev/null || git rev-list --reverse HEAD~1..HEAD 2>/dev/null || git rev-list --reverse HEAD)"
elif [[ "${GITHUB_EVENT_NAME:-}" == push && "${GITHUB_BEFORE:-}" != 0000000000000000000000000000000000000000 ]]; then
  commits="$(git rev-list --reverse "${GITHUB_BEFORE:-}..HEAD" 2>/dev/null || git rev-list --reverse HEAD~1..HEAD 2>/dev/null || git rev-list --reverse HEAD)"
else
  commits="$(git rev-list --reverse HEAD~1..HEAD 2>/dev/null || git rev-list --reverse HEAD)"
fi
while IFS= read -r commit; do
  [[ -n "$commit" ]] || continue
  metadata="$(git show -s --format='%an%n%ae%n%cn%n%ce%n%B' "$commit")"
  if grep -qi -- "$forbidden" <<<"$metadata"; then
    printf '%s\n' "$commit" >&2
    fail 'forbidden legacy identifier found in commit metadata'
  fi
done <<<"$commits"

(( failures == 0 )) || exit 1
printf 'migration policy passed\n'
