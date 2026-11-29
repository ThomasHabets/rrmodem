#!/usr/bin/env bash
set -euo pipefail
source "$TICKBOX_TEMPDIR/work/tickbox/common.sh"
if [[ ${SLOW:-} = true ]]; then
    cd "$TICKBOX_TEMPDIR/work"
    for feature in audio nix pipewire soapysdr; do
        echo "Testing feature $feature"
        tickbox_target "test.feature.$feature"
        cargo test --locked --no-default-features --features "$feature"
        if [[ ${CLEANUP:-} = true ]]; then
            rm -fr "${CARGO_TARGET_DIR?}"
        fi
    done
fi
