#!/usr/bin/env bash
set -eu
exec otel-fixture-python "$(dirname "$0")/app.py"
