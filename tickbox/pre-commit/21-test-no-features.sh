#!/usr/bin/env bash
set -ueo pipefail
source "$TICKBOX_TEMPDIR/work/tickbox/common.sh"
if [[ ${SLOW:-} = "true" ]]; then
        cd "$TICKBOX_TEMPDIR/work"
        tickbox_target "test.no-features"
        cargo test --locked --no-default-features
        if [[ ${CLEANUP:-} = true ]]; then
                rm -fr "${CARGO_TARGET_DIR?}"
        fi
fi
