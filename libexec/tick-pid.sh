#!/usr/bin/env bash
# `harness tick-pid` (docs/INSTANCE.md), for callers that name this script: the tick the caller runs under.
H=${HARNESS_HOME:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
bin=${HARNESS_BIN:-$H/target/release/harness}; [ -n "${HARNESS_BIN:-}" ] || [ -x "$bin" ] || bin=harness
HARNESS_HOME=$H exec "$bin" tick-pid "$@"
