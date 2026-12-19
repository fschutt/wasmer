#!/usr/bin/env bash
##SkipEngine:LLVM:only Cranelift unwinds the wasm stack for fork without asyncify
##SkipEngine:Singlepass:only Cranelift unwinds the wasm stack for fork without asyncify
##SkipEngine:V8:only Cranelift unwinds the wasm stack for fork without asyncify
##ExpectedStdout: fork in try: child ok
##ExpectedStdout: fork in try: parent ok, child exited with 11
##ExpectedStdout: fork during unwinding: child ok
##ExpectedStdout: fork during unwinding: parent ok, child exited with 12
##ExpectedStdout: fork in handler: child ok
##ExpectedStdout: fork in handler: parent ok, child exited with 13
##ExpectedStdout: all forks done
set -euo pipefail

# Wasm exceptions rule out asyncify, so the engine unwinds the stack.
export WASIXCC_WASM_EXCEPTIONS=yes

"$CXX" -O2 main.cpp -o main
