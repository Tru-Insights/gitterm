#!/bin/sh
# The macOS desktop package is built by the GPUI bundler.
set -eu
SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
exec "$SCRIPT_DIR/bundle-gpui.sh" "$@"
