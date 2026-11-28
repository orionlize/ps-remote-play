#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Regenerates crates/chiaki-sys/generated/takion.pb.{c,h} from chiaki-ng's
# takion.proto with the nanopb generator in the submodule, the same way
# chiaki-ng's lib/protobuf/CMakeLists.txt does. Run it after bumping the
# chiaki-ng submodule. Needs python3; protobuf and grpcio-tools (which bundles
# protoc) are installed into a throwaway venv.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
chiaki="$root/third_party/chiaki-ng"
out="$root/crates/chiaki-sys/generated"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

python3 -m venv "$work/venv"
"$work/venv/bin/pip" install --quiet protobuf grpcio-tools
"$work/venv/bin/python" -m grpc_tools.protoc \
	-o"$work/takion.pb" -I"$chiaki/lib/protobuf" "$chiaki/lib/protobuf/takion.proto"
PATH="$work/venv/bin:$PATH" "$work/venv/bin/python" \
	"$chiaki/third-party/nanopb/generator/nanopb_generator.py" -D "$work" "$work/takion.pb"
cp "$work/takion.pb.c" "$work/takion.pb.h" "$out/"
echo "updated $out/takion.pb.{c,h}"
