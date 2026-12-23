#!/usr/bin/env bash
# The published set, about an hour: full.sh results/<name>. IRISQO_IMAGE=... for a release. One scenario after another:
# two at a time would measure each other.
set -uo pipefail
export OUT=$1 REPS=${REPS:-3}
run() { "$(dirname "${BASH_SOURCE[0]}")/run.sh" "$@" || failed=1; }
failed=0
run storm M
run kill9 L
run drain S
run drain M
run flows M
DURATION=60 run enqueue M
VARIANTS=sql DURATION=60 run latency M
run drain L
VARIANTS=http DURATION=300 run latency M
exit $failed
