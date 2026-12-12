#!/usr/bin/env bash

##AbstractConfig: base
##SkipEngine:V8:SharedMemoryOps are not supported yet
##BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
##CurrentDirectory: /home
##MappedDirectory: .:/home

##Config: vfork_exec:base
##Args: vfork_exec
##ExpectedStdout: parent survived

##Config: fork:base
##Args: fork
##ExpectedStdout: parent survived

set -euo pipefail

"$CC" child.c -o child.wasm
"$CC" -pthread main.c -o main
