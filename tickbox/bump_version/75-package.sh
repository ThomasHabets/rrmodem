#!/usr/bin/env bash
set -euo pipefail
exec cargo publish --dry-run --allow-dirty --locked
