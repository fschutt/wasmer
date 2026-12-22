#!/usr/bin/env bash
##SkipEngine:V8:SharedMemoryOps are not supported yet
##BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
##CurrentDirectory: /home
##MappedDirectory: .:/home
##ExpectedStdout: setsid-group ok

set -euo pipefail

"$CC" main.c -o main
