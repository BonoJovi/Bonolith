#!/usr/bin/env bash
# PostToolUse: run the quick on_edit checks that match the edited file.
set -u
# shellcheck source-path=SCRIPTDIR source=lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
need_jq

file=$(realpath -m -- "$(jq -r '.tool_input.file_path // ""')")
root=$(realpath .)
[[ $file == "$root"/* && -f $file ]] || exit 0
file=${file#"$root"/}

status=0
for i in "${!edit_globs[@]}"; do
    # shellcheck disable=SC2053  # the right side is a glob on purpose
    [[ $file == ${edit_globs[$i]} ]] || continue
    if ! out=$(bash -c "${edit_cmds[$i]}" check "$file" 2>&1); then
        printf '%s failed its check:\n%s\n' "$file" "$out" >&2
        status=2
    fi
done
exit $status
