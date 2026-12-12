#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
mvn -q org.apache.maven.plugins:maven-dependency-plugin:3.9.0:build-classpath \
    -Dmdep.outputFile=target/classpath
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
exec java -cp "$(cat target/classpath)" App.java
