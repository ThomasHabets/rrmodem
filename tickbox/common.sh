#!/usr/bin/env bash

tickbox_target() {
    local task="$1"
    if [[ ${CI:-} = true && ${CLEANUP:-} != true ]]; then
        export CARGO_TARGET_DIR="$TICKBOX_CWD/target/tickbox"
    else
        export CARGO_TARGET_DIR="$TICKBOX_CWD/target/${TICKBOX_BRANCH}.$task"
    fi
}
