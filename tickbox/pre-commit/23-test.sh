#!/usr/bin/env bash
set -euo pipefail
source "$TICKBOX_TEMPDIR/work/tickbox/common.sh"
cd "$TICKBOX_TEMPDIR/work"
tickbox_target "test.all-features"
cargo test --locked --all-features
if [[ ${CLEANUP:-} = true ]]; then
    rm -fr "${CARGO_TARGET_DIR?}"
fi
