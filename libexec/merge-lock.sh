#!/usr/bin/env bash
# `harness merge-lock` (docs/INSTANCE.md), for callers that name this script: the merge slot's lock.
H=${HARNESS_HOME:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
bin=${HARNESS_BIN:-$H/target/release/harness}; [ -n "${HARNESS_BIN:-}" ] || [ -x "$bin" ] || bin=harness
HARNESS_HOME=$H exec "$bin" merge-lock "$@"
