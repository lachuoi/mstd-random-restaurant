# Stage 1: build the bot and compose it with the image-alt-text and
# place-random p3 components.
FROM rust:latest AS builder

# WASI preview 3 is nightly-only; `rust-toolchain.toml` pins the channel and
# targets, and rustup installs them on first use.
RUN rustup toolchain install nightly-2026-12-06 \
    --profile minimal \
    --component rustfmt \
    --target wasm32-wasip3 --target x86_64-unknown-linux-gnu

# wac links the bot with the alt-text and place-random components; just drives
# the recipes.
RUN cargo install wac-cli --locked && cargo install just --locked

WORKDIR /usr/src/app
COPY . .

RUN just compose release

# Stage 2: run the composed component on wasmtime (>=48 for -S p3).
FROM alpine:edge

RUN apk add --no-cache wasmtime ca-certificates

COPY --from=builder /usr/src/app/dist/mstd-random-restaurant.wasm /mstd-random-restaurant.wasm

ENTRYPOINT ["wasmtime", "run", \
    "-S", "p3", "-S", "http", \
    "-S", "inherit-network=y", "-S", "allow-ip-name-lookup=y", \
    "-S", "inherit-env=y", \
    "/mstd-random-restaurant.wasm"]
