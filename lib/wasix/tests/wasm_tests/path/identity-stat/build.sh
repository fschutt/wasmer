#!/usr/bin/env bash
##MappedDirectory:.:/home
##MappedDirectory:/etc:/hostetc
##CurrentDirectory: /home
##UnixOnly: true
##ExpectedStdout: identity-stat ok

set -euo pipefail

$CC -sRUN_WASM_OPT=no main.c -o main-not-asyncified.wasm
cp main-not-asyncified.wasm main
