//! `Value` ⇄ `Wire`：跨线程值边界的唯一通路（ADR-065）。
//!
//! 出去：`to_wire` 把本 `Vm` 堆里的值摊平成与堆无关的纯数据；
//! 进来：`from_wire` 在目标 `Vm` 的堆里重新建一份。
//!
//! 中间**不共享任何句柄** —— 这正是它能在两个 `Vm`（两个线程、两份堆）之间
//! 传的原因，也是它为什么不能带 `object` / `function`。

use rua_core::dict::Dict;
use rua_core::wire::{MAX_DEPTH, Wire};
use rua_core::{ErrorKind, RuaError, Span, Value};

use crate::{Strings, Vm};

impl Vm {
    /// 本堆的值 → 与堆无关的纯数据。
    ///
    /// 失败只有三种：值不可跨线程（`object` / `function` / `type` / `future`）、
    /// 嵌套超过 [`MAX_DEPTH`]、句柄已失效（只可能是 GC 之后用了旧值，属于 bug）。
    pub fn to_wire(&self, v: &Value) -> Result<Wire, RuaError> {
        self.wire_of(v, 0)
    }

    fn wire_of(&self, v: &Value, depth: u32) -> Result<Wire, RuaError> {
        if depth > MAX_DEPTH {
            return Err(too_deep());
        }
        Ok(match v {
            Value::None => Wire::None,
            Value::Bool(b) => Wire::Bool(*b),
            Value::Int(i) => Wire::Int(*i),
            Value::Float(f) => Wire::Float(*f),
            Value::Str(r) => {
                let s = self
                    .strings
                    .get(*r)
                    .ok_or_else(|| dangling("string"))?;
                Wire::Str(s.clone())
            }
            Value::Array(r) => {
                let items = self.arrays.get(*r).ok_or_else(|| dangling("array"))?;
                let mut out = Vec::with_capacity(items.len());
                for it in items {
                    out.push(self.wire_of(it, depth + 1)?);
                }
                Wire::Array(out)
            }
            Value::Dict(r) => {
                let d = self.dicts.get(*r).ok_or_else(|| dangling("dict"))?;
                let mut out = Vec::with_capacity(d.len());
                for (k, val) in d.iter() {
                    out.push((self.wire_of(k, depth + 1)?, self.wire_of(val, depth + 1)?));
                }
                Wire::Dict(out)
            }
            Value::Object(_) => {
                return Err(cannot("object", "它的方法表挂在创建它的那个 Vm 上"));
            }
            // 裸地址只在当前进程有效，扔给池线程去调就是拿着别人的地址跑机器码
            // （ADR-065 / ADR-069）。
            Value::CFunc(_) => {
                return Err(cannot(
                    "c_function",
                    "外部函数地址只在这个进程里有效，别的线程拿着它没法调",
                ));
            }
            Value::Func(_) => {
                return Err(cannot(
                    "function",
                    "它的函数下标只在那份 Unit 与那个 Vm 里有效",
                ));
            }
            Value::Type(_) => {
                return Err(cannot("type", "类型身份属于进程级描述表，v1 不做跨 Vm 传播"));
            }
            Value::Future(_) => return Err(cannot("future", "它还没有跨线程的形态")),
            // 缓冲区是某个堆里的一段内存，不是值（ADR-071）。要跨线程就由调用方
            // 自己 `write` 成字符串再传 —— 那才是一次明确的拷贝。
            Value::Bytes(_) => {
                return Err(cannot(
                    "bytes",
                    "它是一块内存，别的线程拿到的是别人家的地址；要跨线程先拷成 string",
                ));
            }
            // 指针指着某块缓冲（ADR-074）：跨线程等于把别人堆里的地址递过去。
            Value::CPtr(_) => {
                return Err(cannot(
                    "c_ptr",
                    "它指着某块缓冲，别的线程拿到的是别人堆里的位置；要跨线程先拷成 string",
                ));
            }
            // 外部地址（ADR-076）：同一个道理，而且更彻底 —— 那块内存在 C 那边，
            // 我们连长度都不知道。
            Value::ExtPtr(_) => {
                return Err(cannot(
                    "c_ptr",
                    "它是 C 那边的地址，别的线程拿到也用不了；要跨线程先把内容拷成 string",
                ));
            }
            // 布局是进程级只读表的下标，跨线程技术上没问题，但这一版没有
            // "布局在另一个 Vm 里还成立"的保证（两个 Vm 可能跑不同产物）。
            Value::Layout(_) => {
                return Err(cannot("layout", "布局表是进程级的只读表，不随值传"));
            }
        })
    }

    /// 与堆无关的纯数据 → 本堆的值（必要时分配字符串 / 数组 / 字典）。
    ///
    /// 分配**不做 GC 检查**：GC 只在指令边界扫，而这里是宿主调用 / 池的入口，
    /// 中途没有指令边界，新建的对象不会被扫到半截。
    pub fn from_wire(&mut self, w: &Wire) -> Result<Value, RuaError> {
        self.from_wire_at(w, 0)
    }

    fn from_wire_at(&mut self, w: &Wire, depth: u32) -> Result<Value, RuaError> {
        if depth > MAX_DEPTH {
            return Err(too_deep());
        }
        Ok(match w {
            Wire::None => Value::NONE,
            Wire::Bool(b) => Value::Bool(*b),
            Wire::Int(i) => Value::Int(*i),
            Wire::Float(f) => Value::Float(*f),
            Wire::Str(s) => self.host_string(s),
            Wire::Array(items) => {
                let mut vs = Vec::with_capacity(items.len());
                for it in items {
                    vs.push(self.from_wire_at(it, depth + 1)?);
                }
                Value::Array(self.alloc_array(vs))
            }
            Wire::Dict(pairs) => {
                let mut d = Dict::new();
                for (k, v) in pairs {
                    let kv = self.from_wire_at(k, depth + 1)?;
                    let vv = self.from_wire_at(v, depth + 1)?;
                    let st = Strings(&self.strings);
                    d.insert(&st, kv, vv)
                        .map_err(|_| cannot("dict", "键必须是 None / bool / int / string"))?;
                }
                Value::Dict(self.dicts.insert(d))
            }
        })
    }
}

fn cannot(ty: &str, why: &str) -> RuaError {
    RuaError::new(
        ErrorKind::HostError,
        format!("这个值不能跨线程：`{ty}` —— {why}"),
        Span::default(),
    )
}

fn too_deep() -> RuaError {
    RuaError::new(
        ErrorKind::HostError,
        format!("这个值不能跨线程：嵌套超过 {MAX_DEPTH} 层"),
        Span::default(),
    )
}

fn dangling(ty: &str) -> RuaError {
    RuaError::new(
        ErrorKind::HostError,
        format!("跨线程拷贝读到失效的 `{ty}` 句柄（GC 之后用了旧值）"),
        Span::default(),
    )
}
