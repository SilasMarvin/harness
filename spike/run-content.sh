#!/usr/bin/env bash
set -euo pipefail
# The synchronous source and artifact are preserved in the PR checkout.
exec "$(dirname "$0")/run-async.sh" "$@"
