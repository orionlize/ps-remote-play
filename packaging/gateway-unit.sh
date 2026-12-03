#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
# deploy/ps-gateway.service for packages, which put the binary in /usr/bin.
set -eu
cd "$(dirname "$0")"
mkdir -p out
sed 's|/usr/local/bin/|/usr/bin/|' ../deploy/ps-gateway.service > out/ps-gateway.service
