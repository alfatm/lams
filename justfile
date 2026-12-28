# Format, lint and the tests that need no database: run before every commit.
check:
    cargo fmt --check
    cargo clippy --all-targets --locked -- -D warnings
    cargo nextest run --lib --locked
    shellcheck scripts/*.sh probes/pgrust/*.sh

# Every test, against a throwaway pgrust.
test *args:
    scripts/test.sh --locked {{ args }}
