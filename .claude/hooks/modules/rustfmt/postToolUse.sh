#!/bin/bash
# Format an edited .rs file with rustfmt. Uses a local rustfmt, or the Docker image when rustfmt is
# not installed. Exits 0 without acting when the file is not in a Cargo project, so installing this
# module in a non-Rust repo is harmless.
source "$(dirname "${BASH_SOURCE[0]}")/../../lib/input.sh"
source "$(dirname "${BASH_SOURCE[0]}")/../../lib/docker.sh"
INPUT=$(cat)
hook_detect || { echo "[Hook] rustfmt skipped: jq not installed" >&2; exit 0; }
TOOL_NAME=$(hook_get .tool_name)
if [[ "$TOOL_NAME" == "Edit" ]] || [[ "$TOOL_NAME" == "Write" ]]; then
    FILE_PATH=$(hook_get .tool_input.file_path)
    CWD=$(hook_posix_path "$(hook_get .cwd)")
    FILE_PATH=$(hook_posix_path "$FILE_PATH")
    [[ "$FILE_PATH" == /* || -z "$CWD" ]] || FILE_PATH="$CWD/$FILE_PATH"
    [[ "$FILE_PATH" == *.rs && -f "$FILE_PATH" ]] || exit 0

    # rustfmt on one file does not read Cargo.toml, so pass the crate's edition explicitly.
    DIR=$(dirname "$FILE_PATH")
    while [[ "$DIR" != "/" && "$DIR" != "." && ! -f "$DIR/Cargo.toml" ]]; do DIR=$(dirname "$DIR"); done
    [[ -f "$DIR/Cargo.toml" ]] || exit 0
    EDITION=$(grep -m1 -E '^\s*edition\s*=' "$DIR/Cargo.toml" | grep -oE '[0-9]{4}')

    if command -v rustfmt > /dev/null 2>&1; then
        echo "[Hook] Running rustfmt for $(basename "$FILE_PATH")" >&2
        rustfmt --edition "${EDITION:-2021}" "$FILE_PATH" 2>&1
        STATUS=$?
    else
        # 로컬 rustfmt 가 없으면 도커 이미지로 포맷한다. 마운트는 Cargo.toml 이 있는 폴더 전체다.
        hook_docker_ready || { echo "[Hook] rustfmt skipped: rustfmt not installed and $HOOK_REASON" >&2; exit 0; }
        REL="${FILE_PATH#"$DIR"/}"
        echo "[Hook] Running rustfmt in $HOOK_IMAGE for $(basename "$FILE_PATH")" >&2
        MSYS_NO_PATHCONV=1 docker run --rm -v "$(hook_mount_dir "$DIR"):/work" -w /work "$HOOK_IMAGE" \
            rustfmt --edition "${EDITION:-2021}" "/work/$REL" 2>&1
        STATUS=$?
    fi
    if [[ $STATUS -eq 0 ]]; then
        echo "[Hook] rustfmt OK" >&2
    else
        echo "[Hook] rustfmt failed" >&2
    fi
fi
exit 0
