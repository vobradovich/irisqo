#!/usr/bin/env bash
# Lints the chart, renders it and checks the manifests. Needs helm and docker.
set -euo pipefail
cd "$(dirname "$0")/../.."
chart=charts/irisqo
full=scripts/chart/full.yaml

fail() { echo "FAIL: $*" >&2; exit 1; }
has() { grep -qF -- "$2" <<< "$1" || fail "no '$2'"; }
render() { helm template irisqo "$chart" --kube-version 1.30.0 "$@"; }

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
grep -qx "appVersion: \"$version\"" $chart/Chart.yaml || fail "appVersion is not $version of Cargo.toml"

helm lint --strict "$chart" --set existingSecret=irisqo
helm lint --strict "$chart" -f $full

minimal=$(render --set existingSecret=irisqo)
custom=$(render -f $full)
docker run --rm -i ghcr.io/yannh/kubeconform:v0.8.0 -strict -summary -kubernetes-version 1.30.0 <<< "$minimal
$custom"

! render > /dev/null 2>&1 || fail "rendered without existingSecret"
has "$minimal" "image: \"ghcr.io/vobradovich/irisqo:$version\""
has "$minimal" "terminationGracePeriodSeconds: 60"
! grep -q IRISQO_ALLOW_TARGETS <<< "$minimal" || fail "targets allowed by default"
has "$custom" 'value: "10.96.0.0/12,127.0.0.1/32"'
has "$custom" "terminationGracePeriodSeconds: 340"
has "$custom" "--no-create-schema"
has "$custom" "name: irisqo-direct"
unmigrated=$(render -f $full --set migrations.enabled=false)
! grep -q 'kind: Job' <<< "$unmigrated" || fail "a Job with migrations.enabled=false"
echo OK
