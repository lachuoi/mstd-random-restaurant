# mstd-random-restaurant — Mastodon random restaurant bot (WASI preview 3 component)
#
# The bot imports `lachuoi:alt-text/alt` and `lachuoi:place-random/place` and
# is linked (composed) with the `image-alt-text` and `place-random` p3
# components by `wac`. Alt-text generation and image fetch/decode live in
# `image-alt-text`; random place selection and the GeoNames data live in
# `place-random`; this repo owns restaurant search, photo download and the
# Mastodon posts.

# Default task
default: help

# Show available tasks
help:
    @just --list

# Pinned alt-text component (see README "Alt text" for the sha256).
alt_version := "v0.1.4"
alt_wasm := "dist/image_alt_text-" + alt_version + ".wasm"
alt_url := "https://github.com/lachuoi/image-alt-text/releases/download/" + alt_version + "/image_alt_text-" + alt_version + ".wasm"
alt_sha := "8ecc60cef4b794e4298f6567659be8a58abf1927af6d172dee65d3958ffeee0a"

# Pinned place-random component (see README "How the composition works").
place_version := "v0.0.3"
place_wasm := "dist/place_random-" + place_version + ".wasm"
place_url := "https://github.com/lachuoi/place-random/releases/download/" + place_version + "/place_random.wasm"
place_sha := "e38eb3b3867f2cd77bcc2ee6d283f9a29dff0f35beef493d2cad5497f46fc83e"

# wasmtime flags for WASI p3 + outbound HTTPS + env.
wt := "-S p3 -S http -S inherit-network=y -S allow-ip-name-lookup=y -S inherit-env=y"

# Check the project for errors
check:
    cargo check --lib

# Build the bot component (debug)
build:
    cargo build --lib

# Build the bot component (release)
build-release:
    cargo build --lib --release

# Host-side unit tests (no wasm runtime needed)
test:
    cargo test --lib --target x86_64-unknown-linux-gnu

# Fetch + verify the pinned image-alt-text release component into dist/
alt-text:
    @mkdir -p dist
    @if [ ! -f "{{ alt_wasm }}" ]; then \
      curl -fsSL -o "{{ alt_wasm }}" "{{ alt_url }}"; \
    fi
    @echo "{{ alt_sha }}  {{ alt_wasm }}" | sha256sum -c -

# Fetch + verify the pinned place-random release component into dist/
place-random:
    @mkdir -p dist
    @if [ ! -f "{{ place_wasm }}" ]; then \
      curl -fsSL -o "{{ place_wasm }}" "{{ place_url }}"; \
    fi
    @echo "{{ place_sha }}  {{ place_wasm }}" | sha256sum -c -

# Build the bot, then compose it with the alt-text and place-random components.
# dist/mstd-random-restaurant.wasm.  Usage: just compose [debug|release]
compose mode="debug": alt-text place-random
    cargo build --lib {{ if mode == "release" { "--release" } else { "" } }}
    wac plug target/wasm32-wasip3/{{ mode }}/mstd_random_restaurant.wasm \
        --plug {{ alt_wasm }} \
        --plug {{ place_wasm }} \
        -o dist/mstd-random-restaurant.wasm

# Clean the build artifacts
clean:
    cargo clean

# Run the project (composes, then runs the linked component)
run mode="debug": (compose mode)
    @wasmtime run {{ wt }} dist/mstd-random-restaurant.wasm

# Run the project in release mode
run-release: (run "release")
