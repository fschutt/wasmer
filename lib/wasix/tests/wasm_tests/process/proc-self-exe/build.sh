#!/usr/bin/env bash
##MappedDirectory:.:/home
##CurrentDirectory: /home
##ExpectedStdout: proc-self-exe ok

set -euo pipefail

$CC -sRUN_WASM_OPT=no main.c -o main-not-asyncified.wasm
cp main-not-asyncified.wasm main
cp main main.wasm
cp main other.wasm
printf 'not a program\n' > bad.wasm
