#!/usr/bin/env bash
##SkipEngine:LLVM:only Cranelift unwinds the wasm stack for fork without asyncify
##SkipEngine:Singlepass:only Cranelift unwinds the wasm stack for fork without asyncify
##SkipEngine:V8:only Cranelift unwinds the wasm stack for fork without asyncify
##ExpectedStdout: child: side_add = 42, calls 3, tls calls 9, extra_mul = 42
##ExpectedStdout: parent: side_add = 3, calls 3, tls calls 9, extra_mul = 42, child exited with 23
set -euo pipefail

# A dynamically linked tree has no asyncify code. The engine unwinds the
# stack across its modules.
export WASIXCC_WASM_EXCEPTIONS=1
export WASIXCC_PIC=1

$CC main.c -o main -Wl,-pie
$CC side.c -o libside.so -Wl,-shared
$CC extra.c -o libextra.so -Wl,-shared
