#!/usr/bin/env bash
##BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
##Config: rounds
##Args: rounds
##ExpectedStdout: cow fork rounds ok

##Config: grow
##Args: grow
##ExpectedStdout: cow fork grow ok

##Config: threads
##Args: threads
##ExpectedStdout: cow fork threads ok

set -euo pipefail

"$CC" -pthread main.c -o main
cp main main.wasm
