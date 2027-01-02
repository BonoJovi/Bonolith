# Shared by the hook scripts: loads .claude/checks.conf. Generic, no project specifics.
# shellcheck shell=bash disable=SC2034

cd "${CLAUDE_PROJECT_DIR:-$(dirname "${BASH_SOURCE[0]}")/../..}" || exit 1

protected_branches=""
suite_names=()
declare -A suite_cmd suite_paths
edit_globs=()
edit_cmds=()
deny_patterns=()
deny_reasons=()
generated_globs=()
generated_reasons=()

suite() {
    local name=$1
    suite_names+=("$name")
    suite_cmd[$name]=$2
    shift 2
    suite_paths[$name]="$*"
}

on_edit() {
    edit_globs+=("$1")
    edit_cmds+=("$2")
}

deny_command() {
    deny_patterns+=("$1")
    deny_reasons+=("$2")
}

generated() {
    generated_globs+=("$1")
    generated_reasons+=("$2")
}

# shellcheck source=/dev/null
source .claude/checks.conf

need_jq() {
    command -v jq >/dev/null || { echo "jq is not installed, so $(basename "$0") cannot run." >&2; exit 1; }
}
