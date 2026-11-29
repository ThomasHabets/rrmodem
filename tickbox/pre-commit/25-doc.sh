#!/usr/bin/env bash
set -ueo pipefail
source "$TICKBOX_TEMPDIR/work/tickbox/common.sh"
cd "$TICKBOX_TEMPDIR/work"
tickbox_target "doc"
export RUSTDOCFLAGS="${RUSTDOCFLAGS:-} --deny warnings"
exec cargo doc --locked --all-features --no-deps
