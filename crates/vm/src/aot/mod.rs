//! Compiling a method's bytecode to ARM (docs/aot.md). The compiler is plain Rust and builds
//! everywhere (it writes bytes, tested on the host); only running its code needs ARM.

pub mod asm;
