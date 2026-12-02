#!/bin/bash
INPUT=$(cat)
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MODULES_DIR="$SCRIPT_DIR/modules"

[[ -d "$MODULES_DIR" ]] || exit 0
source "$SCRIPT_DIR/lib/input.sh"
# jq 와 python 이 모두 없으면 모듈이 입력을 읽지 못한다. 모듈마다 줄을 쓰지 않도록 여기서 한 번만 알린다.
hook_detect || { echo "[Hook] preToolUse skipped: jq not installed" >&2; exit 0; }

for hook in "$MODULES_DIR"/*/preToolUse.sh; do
    [[ -f "$hook" ]] || continue
    printf "%s\n" "$INPUT" | bash "$hook"
    [[ $? -eq 2 ]] && exit 2
done

exit 0