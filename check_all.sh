#!/bin/bash
set -e

# Colors for output
GREEN='\033[0;32m'
RED='\033[0;31m'
BLUE='\033[0;34m'
NC='\033[0m' # No Color

# Temporary file for logs
LOG_FILE=$(mktemp)
trap "rm -f $LOG_FILE" EXIT

print_header() {
    echo -e "\n${BLUE}=== $@ ===${NC}"
}

run_logged() {
    local desc="$1"
    shift
    printf "%-80s " "$desc"
    if "$@" > "$LOG_FILE" 2>&1; then
        echo -e "${GREEN}OK${NC}"
    else
        echo -e "${RED}FAILED${NC}"
        echo -e "\n--- Log Output ---"
        cat "$LOG_FILE"
        echo -e "------------------\n"
        exit 1
    fi
}

run_check() {
    local features="$@"
    local feat_desc="${features:-no-default-features}"

    # Check moonbeam library
    run_logged "moonbeam (clippy) [$feat_desc]" \
        cargo clippy -p moonbeam $features -- -D warnings

    # Run library unit tests
    run_logged "moonbeam (test-lib) [$feat_desc]" \
        cargo test -p moonbeam $features --lib

    # Run documentation tests
    run_logged "moonbeam (test-doc) [$feat_desc]" \
        cargo test -p moonbeam $features --doc

    # Check integration tests (features mapped 1:1)
    run_logged "tests-integration (clippy) [$feat_desc]" \
        cargo clippy -p tests-integration $features -- -D warnings

    # Run integration tests
    run_logged "tests-integration (test) [$feat_desc]" \
        cargo test -p tests-integration $features
}

echo -e "${GREEN}Starting comprehensive check suite...${NC}"

# 1. Check Examples
print_header "Examples"
EXAMPLES=(
    "examples-basic"
    "examples-routing"
    "examples-concurrent"
    "examples-tls"
    "examples-tracing"
    "examples-sse"
)

for example in "${EXAMPLES[@]}"; do
    run_logged "check $example" cargo check -p "$example"
done

# 2. Check moonbeam-serde and moonbeam-forms
print_header "Support Crates"
run_logged "moonbeam-serde (clippy, no default features)" cargo clippy -p moonbeam-serde --no-default-features -- -D warnings
run_logged "moonbeam-serde (test, no default features)" cargo test -p moonbeam-serde --no-default-features
run_logged "moonbeam-serde (clippy, all features)" cargo clippy -p moonbeam-serde --all-features -- -D warnings
run_logged "moonbeam-serde (test, all features)" cargo test -p moonbeam-serde --all-features
run_logged "moonbeam-forms (clippy)" cargo clippy -p moonbeam-forms -- -D warnings
run_logged "moonbeam-forms (test)" cargo test -p moonbeam-forms

# 3. No default features (Baseline)
print_header "Baseline (No Features)"
run_check --no-default-features

# 4. All features (Full coverage)
print_header "Full Coverage (All Features)"
run_check --all-features

# 5. Individual features (Moonbeam)
print_header "Individual Features"
FEATURES=(
    "assets"
    "macros"
    "catchpanic"
    "signals"
    "tracing"
    "compress"
    "router"
    "mt"
    "disable-simd"
    "tls"
)

for feature in "${FEATURES[@]}"; do
    run_check --no-default-features --features "$feature"
done

# 6. Logical Feature Groups
print_header "Feature Groups"
# mt + tls compiles serve_multi_tls; checking without signals verifies fallback signals implementation
run_check --no-default-features --features "mt,tls"

# 7. Moonbeam Attributes specific checks
print_header "Moonbeam Attributes"
run_logged "moonbeam-attributes (no-features)" \
    cargo clippy -p moonbeam-attributes --no-default-features -- -D warnings
run_logged "moonbeam-attributes (router)" \
    cargo clippy -p moonbeam-attributes --no-default-features --features router -- -D warnings
run_logged "moonbeam-attributes (autohead)" \
    cargo clippy -p moonbeam-attributes --no-default-features --features autohead,router -- -D warnings

# 8. Check for missing documentation
print_header "Missing Documentation Check"
run_logged "missing documentation check" \
    cargo clippy -p moonbeam -p moonbeam-attributes -p moonbeam-serde -p moonbeam-forms --all-features -- -D missing_docs

# 9. Validate MSRV
print_header "MSRV Validation"
if ! command -v cargo-msrv &> /dev/null; then
    echo -e "${RED}Error: cargo-msrv is not installed.${NC}"
    echo "Please install it by running: cargo install cargo-msrv"
    exit 1
fi

MSRV=$(grep -E '^\s*rust-version\s*=' Cargo.toml | head -n 1 | cut -d'"' -f2)
if [ -z "$MSRV" ]; then
    MSRV="1.88.0"
fi
# --no-log and --release-source bundled avoid writing logs/caches outside the workspace
run_logged "msrv validation ($MSRV)" \
    cargo msrv verify --rust-version "$MSRV" --no-log --release-source bundled -- cargo check --workspace --all-features

echo
echo -e "${GREEN}All tests passed.${NC}"
