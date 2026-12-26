#!/usr/bin/env sh
set -eu

CHECK=0
SYNC=0
REPO_URL="${RHWP_REPO_URL:-https://github.com/dlrmsah0603-rgb/rhwp-for-hanwordcraft}"

for arg in "$@"; do
    case "$arg" in
        --check) CHECK=1 ;;
        --sync) SYNC=1 ;;
        -h|--help)
            echo "usage: $0 [--check] [--sync]"
            echo "  RHWP_REPO_URL overrides the clone source."
            exit 0
            ;;
        *)
            echo "error: unknown argument: $arg" >&2
            exit 1
            ;;
    esac
done

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
REPO_ROOT="$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)"
REV_FILE="$REPO_ROOT/rhwp-original.rev"
TARGET_DIR="$REPO_ROOT/rhwp_original"
SPARSE_PATHS="src crates vendor assets ttfs saved tools bindings"

if [ ! -f "$REV_FILE" ]; then
    echo "error: missing revision pin file: $REV_FILE" >&2
    exit 1
fi

EXPECTED="$(tr -d '[:space:]' < "$REV_FILE" | tr '[:upper:]' '[:lower:]')"
case "$EXPECTED" in
    [0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]) ;;
    *)
        echo "error: invalid commit SHA in $REV_FILE: '$EXPECTED'" >&2
        exit 1
        ;;
esac

missing_paths() {
    missing=""
    if [ ! -f "$TARGET_DIR/Cargo.toml" ]; then
        missing="Cargo.toml"
    fi
    for p in $SPARSE_PATHS; do
        if [ ! -e "$TARGET_DIR/$p" ]; then
            missing="${missing:+$missing, }$p"
        fi
    done
    printf '%s' "$missing"
}

current_head() {
    git -C "$TARGET_DIR" rev-parse HEAD 2>/dev/null | tr '[:upper:]' '[:lower:]'
}

if [ "$CHECK" -eq 1 ]; then
    if [ ! -e "$TARGET_DIR/.git" ]; then
        echo "FAIL: rhwp_original is not a git checkout at $TARGET_DIR"
        echo "Run: ./scripts/setup-rhwp.sh"
        exit 1
    fi
    ACTUAL="$(current_head || true)"
    if [ -z "$ACTUAL" ]; then
        echo "FAIL: could not read HEAD commit of $TARGET_DIR"
        exit 1
    fi
    if [ "$ACTUAL" != "$EXPECTED" ]; then
        echo "FAIL: rhwp_original HEAD mismatch"
        echo "  expected: $EXPECTED"
        echo "  actual:   $ACTUAL"
        echo "Run: ./scripts/setup-rhwp.sh --sync"
        exit 1
    fi
    MISSING="$(missing_paths)"
    if [ -n "$MISSING" ]; then
        echo "FAIL: rhwp_original is missing required paths: $MISSING"
        echo "Run: ./scripts/setup-rhwp.sh --sync"
        exit 1
    fi
    echo "PASS: rhwp_original matches pinned commit $EXPECTED"
    exit 0
fi

if [ -d "$TARGET_DIR" ] && [ ! -e "$TARGET_DIR/.git" ]; then
    if [ -n "$(ls -A "$TARGET_DIR" 2>/dev/null || true)" ]; then
        echo "error: rhwp_original exists and is non-empty without a .git directory; refusing to overwrite: $TARGET_DIR" >&2
        exit 1
    fi
    rmdir "$TARGET_DIR"
fi

if [ ! -d "$TARGET_DIR" ]; then
    echo "Cloning pinned rhwp_original ($EXPECTED) from $REPO_URL ..."
    git clone --filter=blob:none --no-checkout --sparse "$REPO_URL" "$TARGET_DIR"
    # shellcheck disable=SC2086
    git -C "$TARGET_DIR" sparse-checkout set --cone $SPARSE_PATHS
    git -C "$TARGET_DIR" fetch --depth=1 origin "$EXPECTED"
    git -C "$TARGET_DIR" checkout --detach "$EXPECTED"
else
    ACTUAL="$(current_head || true)"
    MISSING="$(missing_paths)"
    if [ "$ACTUAL" = "$EXPECTED" ] && [ -z "$MISSING" ]; then
        echo "OK: rhwp_original already at pinned commit $EXPECTED"
        exit 0
    fi
    if [ "$SYNC" -ne 1 ]; then
        echo "FAIL: rhwp_original differs from pinned commit $EXPECTED (actual: ${ACTUAL:-unknown})"
        if [ -n "$MISSING" ]; then
            echo "  missing paths: $MISSING"
        fi
        echo "Run with --sync to fetch and check out the pinned commit."
        exit 1
    fi
    DIRTY="$(git -C "$TARGET_DIR" status --porcelain)"
    if [ -n "$DIRTY" ]; then
        echo "error: rhwp_original has uncommitted changes; refusing to overwrite. Commit or stash them first." >&2
        exit 1
    fi
    # shellcheck disable=SC2086
    git -C "$TARGET_DIR" sparse-checkout set --cone $SPARSE_PATHS
    git -C "$TARGET_DIR" fetch --depth=1 origin "$EXPECTED"
    git -C "$TARGET_DIR" checkout --detach "$EXPECTED"
fi

FINAL_HEAD="$(current_head || true)"
FINAL_MISSING="$(missing_paths)"
if [ "$FINAL_HEAD" != "$EXPECTED" ] || [ -n "$FINAL_MISSING" ]; then
    echo "error: verification failed after setup. HEAD=${FINAL_HEAD:-unknown} expected=$EXPECTED missing=${FINAL_MISSING:-none}" >&2
    exit 1
fi

echo "OK: rhwp_original synced to pinned commit $EXPECTED"
