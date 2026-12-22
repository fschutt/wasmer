#!/usr/bin/env bash
##SkipEngine:LLVM:only Cranelift unwinds the wasm stack for fork without asyncify
##SkipEngine:Singlepass:only Cranelift unwinds the wasm stack for fork without asyncify
##SkipEngine:V8:only Cranelift unwinds the wasm stack for fork without asyncify
##ExpectedStdout: child jumped with 5
##ExpectedStdout: parent jumped with 6, child exited with 21
set -euo pipefail

# With wasm exceptions, longjmp throws through the frame that called setjmp.
export WASIXCC_WASM_EXCEPTIONS=yes

"$CC" -O2 jump.c -o main
