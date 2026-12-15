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
            // 连续缓冲不进 `Wire`：跨线程之后宿主那份就断了，改在这里等于"丢"。
            Value::Bytes(_) => {
                return Err(cannot("bytes", "a contiguous buffer belongs to the host and cannot be shared across threads"));
            }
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
                return Err(cannot("object", "its method table hangs off the VM that created it"));
            }
            Value::Func(_) => {
                return Err(cannot(
                    "function",
                    "its function indices are only valid inside that Unit and that VM",
                ));
            }
            Value::Type(_) => {
                return Err(cannot("type", "type identity lives in a process-wide descriptor table; v1 does not propagate it across VMs"));
            }
            Value::Future(_) => return Err(cannot("future", "it has no cross-thread representation yet")),
            Value::Closure(_) => {
                return Err(cannot(
                    "function",
                    "the environment it captures lives on this VM heap (ADR-082)",
                ));
            }
            // 宿主对象**故意**不跨线程：`Rc<dyn Any>` 不是 `Send`，而且它代表
            // "同一个东西"，复制一份过去就变成两个了 —— 那等于把引用语义
            // 降级成值语义，是错的。要跨线程请自己在宿主侧包 `Arc` + 通道。
            Value::Host(_) => {
                return Err(cannot(
                    "host object",
                    "it stands for one entity and cannot be copied to another thread (pass it yourself on the host side)",
                ));
            }
            // 列组本身没有跨线程表示（`Wire` 没有列这一档），但它的**行**是
            // 普通值 —— 要跨线程就在脚本里 `to_array()` 再发。
            Value::Column(_) => {
                return Err(cannot(
                    "column",
                    "a column has no cross-thread representation yet; call `to_array()` first",
                ));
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
                        .map_err(|_| cannot("dict", "keys must be None / bool / int / string"))?;
                }
                Value::Dict(self.dicts.insert(d))
            }
        })
    }
}

fn cannot(ty: &str, why: &str) -> RuaError {
    RuaError::new(
        ErrorKind::HostError,
        format!("this value cannot cross threads: `{ty}` — {why}"),
        Span::default(),
    )
}

fn too_deep() -> RuaError {
    RuaError::new(
        ErrorKind::HostError,
        format!("this value cannot cross threads: nesting exceeds {MAX_DEPTH} levels"),
        Span::default(),
    )
}

fn dangling(ty: &str) -> RuaError {
    RuaError::new(
        ErrorKind::HostError,
        format!("the cross-thread copy read a stale `{ty}` handle (an old value was used after a GC)"),
        Span::default(),
    )
}
