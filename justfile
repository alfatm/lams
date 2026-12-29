# Format, lint and the tests that need no database: run before every commit.
check:
    cargo fmt --check
    cargo clippy --all-targets --locked -- -D warnings
    cargo nextest run --lib --locked
    shellcheck scripts/*.sh bench/*.sh probes/pgrust/*.sh

# How well the search finds, by words and by meaning. Needs `lams model install`.
eval:
    scripts/test.sh --locked --release --no-capture --run-ignored all --test search

# Every test, against a throwaway pgrust.
test *args:
    scripts/test.sh --locked {{ args }}

# Known holes, licences and sources of the dependencies.
deny:
    cargo deny --locked check

# The archive of a release, in target/dist. Needs cargo-zigbuild and zig.
dist *target:
    scripts/dist.sh {{ target }}
