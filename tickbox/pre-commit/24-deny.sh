#!/usr/bin/env bash
set -ueo pipefail
source "$TICKBOX_TEMPDIR/work/tickbox/common.sh"
cd "$TICKBOX_TEMPDIR/work"
tickbox_target "deny"
if [[ "${NO_NET:-}" = "true" ]]; then
        exec cargo deny --locked --all-features --offline check
fi
exec cargo deny --locked --all-features check
