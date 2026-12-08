# Sandbox for 카라멜 coding: git, gh, Rust. No host files beyond /workspace.
FROM rust:1-bookworm
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends gh ca-certificates curl jq \
 && rm -rf /var/lib/apt/lists/* && rustup component add clippy rustfmt
ENV CARGO_HOME=/workspace/.cargo-home
WORKDIR /workspace
