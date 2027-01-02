#!/usr/bin/env bash
# Run the suites from .claude/checks.conf, in parallel.
#
#   run-checks.sh [NAME...]    run all (or the named) suites now
#   run-checks.sh --stop       Stop hook: run only the suites whose files changed
#                              since they last passed; exit 2 sends failures to Claude
#   run-checks.sh --baseline   SessionStart hook: take committed code as passed,
#                              so a session that changes nothing runs nothing
#
# A suite that exits 77 is skipped: it is recorded neither as passed nor as failed.
#
# Results are kept in .git/claude-checks: NAME.passed and NAME.failed hold a hash of
# the suite's files and definition, NAME.log the output. Hashing the files, rather than watching
# the Edit tool, also catches changes made through shell commands.
set -u
# shellcheck source-path=SCRIPTDIR source=lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

state=$(git rev-parse --absolute-git-dir)/claude-checks
mkdir -p "$state"

fingerprint() {
    # The definition is part of the hash: a changed command has not passed yet.
    # shellcheck disable=SC2086  # paths are a space-separated list
    {
        printf '%s\n' "${suite_cmd[$1]}" "${suite_paths[$1]}"
        git ls-files -z -co --exclude-standard -- ${suite_paths[$1]} | sort -zu |
            xargs -0 -r sha256sum 2>/dev/null
    } | sha256sum | cut -d' ' -f1
}

mode=manual
case "${1:-}" in
    --stop | --baseline) mode=${1#--}; shift ;;
esac

if [[ $mode == baseline ]]; then
    for name in "${suite_names[@]}"; do
        [[ -s $state/$name.passed || -s $state/$name.failed ]] && continue
        # shellcheck disable=SC2086
        [[ -z $(git status --porcelain -- ${suite_paths[$name]}) ]] || continue
        fingerprint "$name" >"$state/$name.passed"
    done
    exit 0
fi

names=("$@")
[[ $# -gt 0 ]] || names=("${suite_names[@]}")
for name in "${names[@]}"; do
    [[ -n ${suite_cmd[$name]:-} ]] || { echo "Unknown suite: $name (have: ${suite_names[*]})" >&2; exit 1; }
done

declare -A pid before
known_failed=()
for name in "${names[@]}"; do
    before[$name]=$(fingerprint "$name")
    if [[ $mode == stop ]]; then
        [[ ${before[$name]} == "$(cat "$state/$name.passed" 2>/dev/null)" ]] && continue
        # Already reported for exactly these files: tell the user, do not loop.
        if [[ ${before[$name]} == "$(cat "$state/$name.failed" 2>/dev/null)" ]]; then
            known_failed+=("$name")
            continue
        fi
    fi
    bash -c "${suite_cmd[$name]}" >"$state/$name.log" 2>&1 </dev/null &
    pid[$name]=$!
done

failed=()
for name in "${!pid[@]}"; do
    wait "${pid[$name]}"
    code=$?
    if [[ $code == 77 ]]; then
        # Skipped (for example a build that is not configured here): neither
        # passed nor failed, so it runs again next time.
        : >"$state/$name.passed"
        : >"$state/$name.failed"
        [[ $mode == stop ]] || echo "$name: skipped ($(tail -n 1 "$state/$name.log"))"
    elif [[ $code == 0 ]]; then
        # The hash from before the run: an edit made meanwhile stays unverified.
        echo "${before[$name]}" >"$state/$name.passed"
        : >"$state/$name.failed"
        [[ $mode == stop ]] || echo "$name: passed"
    else
        echo "${before[$name]}" >"$state/$name.failed"
        : >"$state/$name.passed"
        failed+=("$name")
    fi
done

if [[ ${#failed[@]} -gt 0 ]]; then
    {
        for name in "${failed[@]}"; do
            echo "=== $name FAILED: ${suite_cmd[$name]}"
            tail -n 60 "$state/$name.log"
            echo "(full log: $state/$name.log)"
        done
        echo "Fix the cause; do not skip or weaken tests. If it cannot be fixed here (such as a missing"
        echo "system library), tell the user. To run again by hand: .claude/hooks/run-checks.sh ${failed[*]}"
    } >&2
    exit 2
fi
if [[ ${#known_failed[@]} -gt 0 ]]; then
    printf '{"systemMessage":"Checks still failing: %s (.claude/hooks/run-checks.sh)"}\n' "${known_failed[*]}"
fi
exit 0
