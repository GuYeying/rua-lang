//! Rua 运行时地基：值表示、对象头、类型描述表、GC、错误、模块加载器。
//!
//! 本 crate 不依赖任何内部 crate，也不认识源码与语法。
//! 设计依据见 `Rua-完整设计文档.md` 第 4、5、7、9 节。

pub mod arena;
pub mod descriptor;
pub mod dict;
pub mod error;
pub mod gc;
pub mod loader;
pub mod object;
pub mod span;
pub mod value;
pub mod wire;

pub use descriptor::{ClassDescriptor, FieldDesc, GcLayout, MethodDesc, TraitImpl, TypeKind};
pub use error::{ErrorKind, Frame, RuaError};
pub use loader::{FsLoader, LoaderError, MemoryLoader, ModuleLoader, ModuleSource, Revision};
pub use span::{ModuleId, Span, SymbolId};
pub use value::{CPtrRef, CFuncRef, FuncRef, GcRef, Kind, LayoutRef, TypeId, Value};
pub use wire::Wire;
