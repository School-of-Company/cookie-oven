#!/bin/bash
# Run clippy on the crate that owns an edited .rs file. Uses a local cargo, or the Docker image when
# cargo is missing and COOKIE_HOOK_DOCKER_CLIPPY=1. Exits 0 without acting when the file is not in a
# Cargo project or clippy is not installed.
source "$(dirname "${BASH_SOURCE[0]}")/../../lib/input.sh"
source "$(dirname "${BASH_SOURCE[0]}")/../../lib/docker.sh"
INPUT=$(cat)
hook_detect || { echo "[Hook] clippy skipped: jq not installed" >&2; exit 0; }
TOOL_NAME=$(hook_get .tool_name)
if [[ "$TOOL_NAME" == "Edit" ]] || [[ "$TOOL_NAME" == "Write" ]]; then
    FILE_PATH=$(hook_get .tool_input.file_path)
    CWD=$(hook_posix_path "$(hook_get .cwd)")
    FILE_PATH=$(hook_posix_path "$FILE_PATH")
    [[ "$FILE_PATH" == /* || -z "$CWD" ]] || FILE_PATH="$CWD/$FILE_PATH"
    [[ "$FILE_PATH" == *.rs ]] || exit 0

    DIR=$(dirname "$FILE_PATH")
    while [[ "$DIR" != "/" && "$DIR" != "." && ! -f "$DIR/Cargo.toml" ]]; do DIR=$(dirname "$DIR"); done
    [[ -f "$DIR/Cargo.toml" ]] || exit 0
    if command -v cargo > /dev/null 2>&1; then
        cd "$DIR" || exit 0
        cargo clippy --version > /dev/null 2>&1 || exit 0

        echo "[Hook] Running cargo clippy in $(basename "$DIR")" >&2
        OUTPUT=$(cargo clippy -q --message-format short 2>&1)
    else
        # Docker 는 편집마다 워크스페이스 clippy 를 돌리면 느리므로 옵트인이다.
        if [[ "${COOKIE_HOOK_DOCKER_CLIPPY:-}" != 1 ]]; then
            echo "[Hook] clippy skipped: cargo not installed (set COOKIE_HOOK_DOCKER_CLIPPY=1 to use Docker)" >&2
            exit 0
        fi
        hook_docker_ready || { echo "[Hook] clippy skipped: cargo not installed and $HOOK_REASON" >&2; exit 0; }
        echo "[Hook] Running cargo clippy in $HOOK_IMAGE for $(basename "$DIR")" >&2
        OUTPUT=$(MSYS_NO_PATHCONV=1 docker run --rm -v "$(hook_mount_dir "$DIR"):/work" -w /work \
            "$HOOK_IMAGE" cargo clippy -q --message-format short 2>&1)
    fi
    STATUS=$?
    # clippy exits 0 on warnings, so "OK" also needs empty output.
    if [[ $STATUS -eq 0 && -z "$OUTPUT" ]]; then
        echo "[Hook] clippy OK" >&2
    else
        printf '%s\n' "$OUTPUT" | tail -n 40 >&2
        echo "[Hook] clippy reported issues" >&2
    fi
fi
exit 0
