#!/usr/bin/env bash
# `harness usage check` (docs/INSTANCE.md), for callers that name this script: a tick's notes and stand-down test.
H=${HARNESS_HOME:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
bin=${HARNESS_BIN:-$H/target/release/harness}; [ -n "${HARNESS_BIN:-}" ] || [ -x "$bin" ] || bin=harness
HARNESS_HOME=$H exec "$bin" usage check "$@"
