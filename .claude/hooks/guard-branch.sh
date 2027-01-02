#!/usr/bin/env bash
# PreToolUse: block edits and `git commit` while a protected branch is checked out.
# This catches slips; it is not a security boundary. Files changed through the
# shell (sed -i) are not detected until the commit.
set -u
# shellcheck source-path=SCRIPTDIR source=lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
need_jq

input=$(cat)
branch=$(git symbolic-ref --quiet --short HEAD) || exit 0
[[ " $protected_branches " == *" $branch "* ]] || exit 0

if [[ $(jq -r '.tool_name' <<<"$input") == Bash ]]; then
    jq -r '.tool_input.command // ""' <<<"$input" |
        grep -qE '(^|[^[:alnum:]_-])git([[:space:]]+-[cC][[:space:]]+[^[:space:]]+)*[[:space:]]+commit([[:space:]]|$)' || exit 0
else
    file=$(realpath -m -- "$(jq -r '.tool_input.file_path // ""' <<<"$input")")
    [[ $file == "$(realpath .)"/* ]] || exit 0
fi

echo "Branch '$branch' is protected (.claude/checks.conf). Switch to a development branch first." >&2
exit 2
