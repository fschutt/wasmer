#!/usr/bin/env bash
##MappedDirectory:.:/home
##CurrentDirectory: /home

set -euo pipefail

$CC main.c -o main.wasm
cp main.wasm main
