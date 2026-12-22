#!/usr/bin/env bash
##MappedDirectory:.:/home
##MappedDirectory:/etc:/hostetc
##CurrentDirectory: /home
##Identity: 0:0
##UnixOnly: true
##ExpectedStdout: identity-create ok

set -euo pipefail

$CC -sRUN_WASM_OPT=no main.c -o main-not-asyncified.wasm
cp main-not-asyncified.wasm main
