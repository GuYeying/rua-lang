//! 编译产物。
//!
//! `Unit` 一经产出即不可变，用 `Arc` 共享：多线程各建 `Vm` 跑同一份指令；
//! 热重载 = 把模块表里那一格换成新 `Arc`，旧对象仍持旧 descriptor。

use std::sync::Arc;

use rua_core::descriptor::ClassDescriptor;
use rua_core::span::SymbolId;

use crate::instr::Instr;
use crate::liveness::SuspendPoint;
use crate::pool::ConstantPool;

/// 行号表条目：指令偏移 → 源码位置。二分查找。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineEntry {
    pub ip: u32,
    pub line: u32,
    pub col: u32,
}

/// 类型标注元数据。解释器不读它，JIT 读它做特化（设计文档 §11.2）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotType {
    pub slot: u16,
    pub type_id: u32,
    pub nullable: bool,
    /// 哪条 ip 检查过该槽；0 表示静态可证、未插检查。
    pub checked_at: u32,
}

/// 类型反馈槽（`feature = "jit-hooks"`）。v1 只写不读。
pub use crate::profile::ProfileSlot;

/// 一个函数体的全部编译产物。
pub struct Function {
    pub name: String,
    /// 参数个数（编译期固定，无变参）。
    pub params: u8,
    /// 帧大小：该函数用到的最大槽号 + 1。**按需分配，不许固定上限。**
    pub frame_slots: u16,
    pub code: Vec<Instr>,
    pub consts: ConstantPool,
    pub lines: Vec<LineEntry>,
    pub type_meta: Vec<SlotType>,
    pub profile: Vec<ProfileSlot>,
    /// 这个函数是 `async fn` 吗（ADR-067 §12）。
    ///
    /// 它是**形状**的一部分：`Op::Await` 只出现在 `async fn` 里，恢复表要按它
    /// 建、AOT 要按它决定这函数要不要降成状态机。运行期其实能靠"码里有没有
    /// `Await`"推出来，但那是猜；`.ruab` 里写一位才是确定的。
    pub is_async: bool,
    /// 挂起点描述符（ADR-067 §11）：每个 `Op::Await` 一个，含"醒来要写回哪几格"。
    ///
    /// **编译期就算好**：`await` 位置静态、槽号静态，活跃集合是反向数据流的定值。
    /// 放在这里等于"形状"是编译产物的一部分，运行期只填"内容"。
    /// 镜像 v2 起序列化这段（`image::VERSION = 2`）；v1 产物已经在解码时被拒，
    pub suspend: Vec<SuspendPoint>,
}

impl Function {
    /// 由 ip 反查源码位置。
    pub fn locate(&self, ip: u32) -> Option<(u32, u32)> {
        let idx = match self.lines.binary_search_by_key(&ip, |e| e.ip) {
            Ok(i) => i,
            Err(0) => return None,
            Err(i) => i - 1,
        };
        self.lines.get(idx).map(|e| (e.line, e.col))
    }
}

/// 一个模块的编译结果。
pub struct CompiledFunction {
    pub module: String,
    pub functions: Vec<Arc<Function>>,
}

/// 整个编译单元。
///
/// 跨模块联合编译后的产物：函数数组是**全程序**的，`Call.aux` 直接是全下标。
pub struct Unit {
    pub name: String,
    pub functions: Vec<Arc<Function>>,
    /// 名字表。指令里的 `SymbolId` 指的是这张表的下标（字段名、类型名）。
    ///
    /// 为什么不用字符串：`Instr` 是 8 字节定长，塞不下名字，也不该塞。
    pub symbols: Vec<&'static str>,
    /// 类型描述表。对象整数字段下标进这里，运行时拿到的是 `&'static`。
    ///
    /// descriptor 进程级、不随模块卸载释放（设计文档 §6.5 热重载的前提）。
    pub types: Vec<&'static ClassDescriptor>,
    /// 宿主函数名表。`call_host` 的 `aux` 低 28 位是这张表的下标。
    ///
    /// 存**名字**而不是闭包：`Unit` 是一份可序列化、可共享的编译产物，
    /// 嵌入方自己那份实现挂在 `Vm` 上。同一份 `Unit` 换个 `Vm`、换一套宿主实现
    /// 都能跑；某个名字在 `Vm` 上缺席，就是运行期一句"宿主函数没注册"，
    /// 而不是编译期失败 —— 编译产物和宿主实现可以分开演进。
    pub hosts: Vec<&'static str>,
}

impl Unit {
    pub fn symbol(&self, id: SymbolId) -> &'static str {
        self.symbols
            .get(id.0 as usize)
            .copied()
            .unwrap_or("<unknown symbol>")
    }

    /// 按**本次编译的下标**取 descriptor。`NewObject` 的 `aux` 就是这个下标。
    pub fn type_at(&self, index: u32) -> Option<&'static ClassDescriptor> {
        self.types.get(index as usize).copied()
    }

    /// 按 `type_id` 取 descriptor（`reflect.*` 与 `Value::Type` 用）。
    ///
    /// 和 [`Unit::type_at`] 不是同一件事：`type_id` 是**进程级编号**，
    /// 跨编译稳定；下标只保证这一次编译内自洽。类型数量是个位数到几十，
    /// 线性查找比维护一张反向索引表便宜，也不会因为表不同步出错。
    pub fn type_by_id(&self, type_id: u32) -> Option<&'static ClassDescriptor> {
        self.types.iter().copied().find(|d| d.type_id.0 == type_id)
    }
}

/// 让 `rua-vm` 不依赖 `rua-compile` 的接缝：`std.module` 通过它编译源码。
pub trait ModuleCompiler {
    fn compile(&self, path: &str) -> Result<Arc<Unit>, CompileError>;
    fn invalidate(&self, path: &str);
}

#[derive(Clone, Debug)]
pub struct CompileError {
    pub message: String,
}

impl CompileError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op::Op;

    fn sample() -> Function {
        Function {
            name: "main".into(),
            params: 0,
            frame_slots: 3,
            code: vec![
                Instr::new(Op::LoadConst, 0, 0, 0, 0),
                Instr::new(Op::LoadConst, 1, 0, 0, 1),
                Instr::three(Op::Add, 2, 0, 1),
                Instr::unary(Op::Return, 2, 0),
            ],
            consts: ConstantPool::new(),
            lines: vec![
                LineEntry {
                    ip: 0,
                    line: 2,
                    col: 5,
                },
                LineEntry {
                    ip: 3,
                    line: 3,
                    col: 5,
                },
            ],
            type_meta: Vec::new(),
            profile: Vec::new(),
            is_async: false,
            suspend: Vec::new(),
        }
    }

    #[test]
    fn locate_finds_bracketing_line() {
        let f = sample();
        assert_eq!(f.locate(0), Some((2, 5)));
        assert_eq!(f.locate(2), Some((2, 5)));
        assert_eq!(f.locate(3), Some((3, 5)));
        assert_eq!(f.locate(99), Some((3, 5)));
    }
}
