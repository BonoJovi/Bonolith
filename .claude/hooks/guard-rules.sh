#!/usr/bin/env bash
# PreToolUse: block shell commands matching a deny_command pattern, and edits to
# files declared `generated`, both from .claude/checks.conf. The reason is sent
# back to Claude so it can take the supported route instead.
# This catches slips; it is not a security boundary.
set -u
# shellcheck source-path=SCRIPTDIR source=lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
need_jq

input=$(cat)
tool=$(jq -r '.tool_name' <<<"$input")

if [[ $tool == Bash ]]; then
    command=$(jq -r '.tool_input.command // ""' <<<"$input")
    for i in "${!deny_patterns[@]}"; do
        if grep -qE -- "${deny_patterns[$i]}" <<<"$command"; then
            echo "Blocked by .claude/checks.conf: ${deny_reasons[$i]}" >&2
            exit 2
        fi
    done
    exit 0
fi

file=$(realpath -m -- "$(jq -r '.tool_input.file_path // ""' <<<"$input")")
root=$(realpath .)
[[ $file == "$root"/* ]] || exit 0
file=${file#"$root"/}
for i in "${!generated_globs[@]}"; do
    # shellcheck disable=SC2053  # the right side is a glob on purpose
    if [[ $file == ${generated_globs[$i]} ]]; then
        echo "$file is generated, do not edit it by hand: ${generated_reasons[$i]}" >&2
        exit 2
    fi
done
exit 0
