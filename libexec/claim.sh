#!/usr/bin/env bash
# `harness claim` (docs/INSTANCE.md), for callers that name this script: a tick's claim on an issue.
H=${HARNESS_HOME:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
bin=${HARNESS_BIN:-$H/target/release/harness}; [ -n "${HARNESS_BIN:-}" ] || [ -x "$bin" ] || bin=harness
HARNESS_HOME=$H exec "$bin" claim "$@"
