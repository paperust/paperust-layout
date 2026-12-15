# paperust-layout: text layout and pagination.
# Host recipes run inside `nix develop`.

# The directory that holds this checkout and the other Paperust repositories (see README.md).
siblings := env("PAPERUST_SIBLINGS", parent_directory(justfile_directory()))

default:
    @just --list

# Format, lint and test.
check:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace

test:
    cargo test --workspace

# Rewrite the page snapshot from the current layout: `testdata/golden/pages/reference.txt.txt` of
# the paperust-formats checkout (PAPERUST_FORMATS_DIR).
bless:
    PAPERUST_BLESS=1 cargo test --workspace
