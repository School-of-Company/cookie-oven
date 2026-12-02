# cookie-rust

로컬에 `rustfmt` 나 `cargo` 가 없는 PC 에서 Rust 훅을 대신 돌리는 Docker 이미지다.

## Use

저장소 루트에서 빌드한다.

```sh
docker build -t cookie-rust:1 -f .claude/hooks/docker/Dockerfile.rust .claude/hooks/docker
```

이미지가 있는지 확인한다.

```sh
docker image inspect cookie-rust:1
```

## Behavior

- rustfmt 훅: 로컬 `rustfmt` 가 없고 이미지가 있으면, `.rs` 파일을 고칠 때 Cargo.toml 이 있는 폴더를 `/work` 에 마운트해 그 파일만 포맷한다.
- clippy 훅: 로컬 `cargo` 가 없을 때는 `COOKIE_HOOK_DOCKER_CLIPPY=1` 일 때만 Docker 로 돌린다. 편집마다 돌리면 느리기 때문이다.
- 이미지나 Docker 가 없으면 훅이 이유를 한 줄 남기고 통과한다.
- jq 가 없으면 훅은 `python` 으로 입력을 읽는다. 둘 다 없으면 `[Hook] ... skipped: jq not installed` 한 줄을 남기고 통과한다. jq 설치: `winget install jqlang.jq`

## Environment

| 이름 | 기본값 | 뜻 |
|---|---|---|
| `COOKIE_RUST_IMAGE` | `cookie-rust:1` | 훅이 쓸 이미지 이름 |
| `COOKIE_HOOK_DOCKER_CLIPPY` | 없음 | `1` 이면 cargo 가 없을 때 clippy 를 Docker 로 돌린다 |
