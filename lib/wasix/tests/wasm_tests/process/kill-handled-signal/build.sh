#!/usr/bin/env bash
##MappedDirectory:.:/home
##CurrentDirectory: /home
##ExpectedStdout: kill-handled-signal ok

set -euo pipefail

$CC -sRUN_WASM_OPT=no main.c -o main-not-asyncified.wasm
cp main-not-asyncified.wasm main
