#!/usr/bin/env bash
# Discovers harness example crate directories (one absolute path per line).
#
# An "example crate" is a top-level directory under examples/ that contains a
# Cargo.toml. The harness workspace excludes examples/* (see Cargo.toml), so
# `cargo fmt --all` will not touch them; this helper is how non-workspace
# crates are picked up.
set -euo pipefail

REPO_ROOT="${MISE_PROJECT_ROOT:-$(git rev-parse --show-toplevel 2>/dev/null || pwd)}"
EXAMPLES_DIR="${REPO_ROOT}/examples"

[ -d "${EXAMPLES_DIR}" ] || exit 0

find "${EXAMPLES_DIR}" -mindepth 2 -maxdepth 2 -name 'Cargo.toml' -exec dirname {} \;
