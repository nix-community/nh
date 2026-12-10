#! /usr/bin/env -S just --justfile

# Recipes to check correctness
check: cargo-check clippy-check fmt-check taplo-check rumdl-check biome-check
cargo-check:
    RUSTFLAGS="-Dwarnings" cargo check

clippy-check:
    cargo clippy -- -W clippy::pedantic -W clippy::correctness -W clippy::suspicious -W clippy::cargo

fmt-check:
    cargo fmt --check

taplo-check:
    taplo fmt --check

rumdl-check:
    rumdl check .

biome-check:
    biome format

# Automatic fixup recipes
fix: cargo-fix clippy-fix fmt-fix taplo-fmt rumdl-fmt biome-fmt
cargo-fix:
    cargo fix --allow-dirty

clippy-fix:
    cargo clippy --fix --allow-dirty -- -W clippy::pedantic -W clippy::correctness -W clippy::suspicious -W clippy::cargo

fmt-fix:
    cargo fmt

taplo-fmt:
    taplo fmt

rumdl-fmt:
    rumdl fmt .

biome-fmt:
    biome format --write

test:
    cargo nextest run
