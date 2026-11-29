#!/usr/bin/env bash
set -euo pipefail
mkdir "$TICKBOX_TEMPDIR/work"
git checkout-index --all --prefix="$TICKBOX_TEMPDIR/work/"
