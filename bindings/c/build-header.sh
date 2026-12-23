#!/bin/sh
# Regenerates include/ljdec.h from the crate sources. Requires cbindgen
# (cargo install cbindgen). Run from anywhere.
set -e
HERE=$(dirname "$0")
cd "$HERE"
cbindgen --config cbindgen.toml --crate ljdec-c --output include/ljdec.h
echo "BUILD OK: $HERE/include/ljdec.h"