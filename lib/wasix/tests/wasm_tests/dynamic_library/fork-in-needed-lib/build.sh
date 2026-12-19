#!/usr/bin/env bash
##SkipEngine:LLVM:only Cranelift unwinds the wasm stack for fork without asyncify
##SkipEngine:Singlepass:only Cranelift unwinds the wasm stack for fork without asyncify
##SkipEngine:V8:only Cranelift unwinds the wasm stack for fork without asyncify
##ExpectedStdout: child: needed_fork = 142, forks 1
##ExpectedStdout: parent: needed_fork = 142, forks 1, child exited with 24
set -euo pipefail

# The main module needs the library, and the library takes libc from the
# main module. The linker joins such a circle with stub functions, so the
# stack unwinds through a stub.
export WASIXCC_WASM_EXCEPTIONS=1
export WASIXCC_PIC=1

$CC needed.c -o libneeded.so -Wl,-shared
$CC main.c libneeded.so -o main -Wl,-pie -Wl,-rpath,\$ORIGIN
