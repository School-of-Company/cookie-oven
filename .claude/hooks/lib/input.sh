#!/bin/bash
# 훅 입력(JSON 문자열 $INPUT)에서 필드를 읽는 공통 함수.
#
# jq 가 있으면 jq 로 읽고, 없으면 python 으로 같은 값을 읽는다. 둘 다 없으면 hook_detect 가 실패한다.
# 호출하는 쪽이 `INPUT=$(cat)` 으로 입력을 먼저 읽어 둔다.
#
# 사용법:
#   hook_detect || { echo "...skipped..." >&2; exit 0; }
#   TOOL_NAME=$(hook_get .tool_name)
#   CONTENT=$(hook_get .tool_input.content .tool_input.new_string)   # 앞에서부터 처음 값이 있는 것

HOOK_READER=""

# HOOK_READER 를 정한다: "jq" 또는 python 실행 파일 이름. 둘 다 없으면 1 을 반환한다.
# 호출 결과를 $(...) 로 받으면 변수가 부모 셸에 남지 않으므로, 이 함수는 그냥 호출한다.
hook_detect() {
    [[ -n "$HOOK_READER" ]] && return 0
    if command -v jq > /dev/null 2>&1; then
        HOOK_READER=jq
        return 0
    fi
    local py
    for py in python3 python; do
        if "$py" -c "import sys" > /dev/null 2>&1; then
            HOOK_READER=$py
            return 0
        fi
    done
    return 1
}

# python 쪽 읽기 코드. 인자는 .a.b 형식의 경로다. jq 의 `//` 와 같이 null·false 는 건너뛰고,
# 값이 없으면 아무것도 쓰지 않는다. 한글이 깨지지 않도록 UTF-8 로 읽고 쓴다.
HOOK_PY_READ='
import json, sys
try:
    data = json.loads(sys.stdin.buffer.read().decode("utf-8", "replace"))
except ValueError:
    sys.exit(0)
for path in sys.argv[1:]:
    cur = data
    for key in path.lstrip(".").split("."):
        cur = cur.get(key) if isinstance(cur, dict) else None
    if cur is None or cur is False:
        continue
    out = cur if isinstance(cur, str) else json.dumps(cur, ensure_ascii=False)
    sys.stdout.buffer.write(out.encode("utf-8"))
    break
'

# hook_get <경로>...: 경로 중 처음으로 값이 있는 것을 출력한다. 경로는 jq 형식(.tool_input.command).
hook_get() {
    hook_detect || return 0
    local filter="" p
    if [[ "$HOOK_READER" == jq ]]; then
        for p in "$@"; do filter+="${filter:+ // }$p"; done
        printf '%s\n' "$INPUT" | jq -r "$filter // empty"
    else
        printf '%s' "$INPUT" | "$HOOK_READER" -c "$HOOK_PY_READ" "$@"
    fi
}
