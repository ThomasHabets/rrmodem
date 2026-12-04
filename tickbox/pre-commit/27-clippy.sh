#!/usr/bin/env bash
set -ueo pipefail
source "$TICKBOX_TEMPDIR/work/tickbox/common.sh"
cd "$TICKBOX_TEMPDIR/work"
tickbox_target "clippy"
exec cargo clippy --locked --no-deps --all-targets --all-features -- -D warnings # -W clippy::pedantic
