//! Module format and instruction set (docs/bytecode.md).
//!
//! The single definition of everything the compiler writes and the VM reads:
//! opcodes, operand layouts, and the module container.
#![cfg_attr(not(test), no_std)]
extern crate alloc;

pub mod module;
pub mod op;

pub use module::{
    ClassDef, ConstDef, FieldDef, Inst, Kind, MemberRef, MethodDef, MethodInst, Module, PARAM_METHOD, ReadError,
    Require, Shape, TypeList, TypeParam, TypeRef, param_flags, permissions, window,
};
