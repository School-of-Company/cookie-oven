#!/bin/bash
# 로컬 툴체인 대신 Docker 이미지를 쓸 때 쓰는 공통 함수. 이미지 이름은 COOKIE_RUST_IMAGE 로 바꾼다.

HOOK_IMAGE="${COOKIE_RUST_IMAGE:-cookie-rust:1}"

# hook_posix_path <경로>: Windows 드라이브 경로(C:\... 또는 C:/...)를 Git Bash 경로(/c/...)로 바꾼다.
# 다른 경로는 그대로 출력한다.
hook_posix_path() {
    local re='^[A-Za-z]:[\\/]'
    if [[ "$1" =~ $re ]] && command -v cygpath > /dev/null 2>&1; then
        cygpath -u "$1"
    else
        printf '%s' "$1"
    fi
}

# hook_docker_ready: docker 와 이미지를 쓸 수 있으면 0. 아니면 이유를 HOOK_REASON 에 남기고 1 을 반환한다.
hook_docker_ready() {
    if ! command -v docker > /dev/null 2>&1; then
        HOOK_REASON="docker not found"
        return 1
    fi
    if ! docker image inspect "$HOOK_IMAGE" > /dev/null 2>&1; then
        HOOK_REASON="docker image $HOOK_IMAGE not available (see .claude/hooks/docker/README.md)"
        return 1
    fi
}

# hook_mount_dir <폴더>: docker -v 에 쓸 경로를 출력한다. Git Bash 에서는 Windows 형식(C:/...)이다.
hook_mount_dir() {
    (cd "$1" && (pwd -W 2> /dev/null || pwd))
}
