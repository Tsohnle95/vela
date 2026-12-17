#!/usr/bin/env bash
# Keep local Git auto-maintenance disarmed and report oversized loose-object piles.
# Agent snapshot/checkpoint tools can hash untracked generated trees into
# .git/objects; automatic repacking of those giant blobs can exhaust memory.
set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"

check=0
quiet=0
for argument in "$@"; do
  case "$argument" in
    --check)
      check=1
      ;;
    --quiet)
      quiet=1
      ;;
    -h|--help)
      cat <<'EOF'
Usage: bash scripts/git-safety.sh [--check] [--quiet]

Applies repo-local Git guards:
  gc.auto=0
  maintenance.auto=false
  core.bigFileThreshold=64m

--check verifies the guards and reports loose-object piles over the safe budget.
--quiet suppresses change output.
EOF
      exit 0
      ;;
    *)
      echo "unknown argument: $argument" >&2
      exit 2
      ;;
  esac
done

if ! command -v git >/dev/null 2>&1; then
  if [[ "$check" -eq 1 ]]; then
    echo "git-safety: git not found" >&2
    exit 1
  fi
  exit 0
fi

if ! git -C "$repo_root" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  if [[ "$check" -eq 1 ]]; then
    echo "git-safety: not a Git worktree: $repo_root" >&2
    exit 1
  fi
  exit 0
fi

failed=0
ensure_setting() {
  local key="$1" expected="$2" current
  current="$(git -C "$repo_root" config --local --get "$key" 2>/dev/null || true)"
  if [[ "$current" == "$expected" ]]; then
    return 0
  fi
  if [[ "$check" -eq 1 ]]; then
    echo "git-safety: $key is '${current:-<unset>}', expected '$expected'" >&2
    failed=1
    return 0
  fi
  git -C "$repo_root" config --local "$key" "$expected"
  if [[ "$quiet" -eq 0 ]]; then
    echo "git-safety: set $key=$expected"
  fi
}

ensure_setting gc.auto 0
ensure_setting maintenance.auto false
ensure_setting core.bigFileThreshold 64m

counts="$(git -C "$repo_root" count-objects -v)"
loose_count="$(awk '/^count:/ {print $2}' <<<"$counts")"
loose_kib="$(awk '/^size:/ {print $2}' <<<"$counts")"
loose_count="${loose_count:-0}"
loose_kib="${loose_kib:-0}"
if (( loose_count > 20000 || loose_kib > 1048576 )); then
  echo "git-safety: loose objects=${loose_count}, size=$((loose_kib / 1024)) MiB; avoid gc/repack over this pile (see docs/development.md#git-object-safety)" >&2
  failed=1
fi

if [[ "$check" -eq 1 ]]; then
  exit "$failed"
fi
