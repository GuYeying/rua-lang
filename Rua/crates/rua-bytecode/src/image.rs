//! `.ruab` 编译产物镜像（设计文档 §14.8）。
//!
//! 目的只有一个：**让 `Unit` 离开进程还能活**。有了它，`rua run app.ruab`
//! 不需要 parser / analysis / emit，WASM 宿主的二进制里也不用塞整套编译器。
//!
//! # 为什么不是 `serde`
//!
//! `Unit` 的 `symbols` / `types` / `hosts` 全是指向 `Box::leak` 出来的 `&'static`
//! 的引用。`serde` 能写出**内容**，写不出**身份**：加载回来必须重新 intern，
//! 而 intern 出来的 `&'static` 和写进去的那个 `&'static` 不是同一个指针。
//! 手写格式把这件事摆在明面上：编码时按内容写，解码时 `Box::leak` 重建，
//! 并且**逐字段校验下标**——镜像坏掉要报"第几个函数的第几条指令不认识"，
//! 不是跑起来才炸。
//!
//! # 格式（v1）
//!
//! 全部小端。`str` = `u32` 长度 + UTF-8 字节。
//!
//! ```text
//! magic "RUAB" | version u16 | flags u16
//! name: str
//! symbols: u32 n, n × str
//! types:   u32 n, n × descriptor
//! hosts:   u32 n, n × str
//! funcs:   u32 n, n × function
//! checksum u32                       // FNV-1a over 上面全部字节（不含这 4 字节）
//! ```
//!
//! descriptor = `type_id u32 | kind u8 | name_sym u32 | size u32 | layout_hash u64 |
//! module u32 | fields | methods | traits | variants | gc | finalizer`
//! （各段都是 `u32 n` + 定长条目；`variants` 是 v3 起加的 enum 变体表）
//!
//! function = `name str | params u8 | frame_slots u16 | code | consts | lines |
//! type_meta | profile | is_async u8 | suspend`
//!
//! suspend = `u32 n, n × (ip u32 | state u32 | u32 k | k × u16 槽号)`（v2 起）
//!
//! # 刻意不写的东西
//!
//! - `Function::profile`：`Vm` 自己按 `instr.op.profiles()` 建旁表（ADR-040），
//!   编译产物里那一格永远是空的。仍然写一个 `u32 0` 占位，格式好往前长。
//! - `ConstantPool::index`：解码时按内容重建，不落盘。
//! - 源码路径 / 时间戳：产物里只留 `lines`（报错要行号），不留绝对路径，
//!   否则同一份产物在两台机器上字节不同。

use std::fmt;
use std::sync::Arc;

use rua_core::descriptor::{
    ClassDescriptor, FieldDesc, GcLayout, MethodDesc, TraitImpl, TypeKind, VariantDesc,
};
use rua_core::span::{ModuleId, SymbolId};
use rua_core::value::{FuncRef, Kind, TypeId};

use crate::builtin::{Builtin, decode_callee, host_index, is_host};
use crate::instr::Instr;
use crate::liveness::SuspendPoint;
use crate::op::{self, Op};
use crate::pool::{Const, ConstantPool};
use crate::profile::ProfileSlot;
use crate::unit::{Function, LineEntry, SlotType, Unit};

/// 镜像魔数。
pub const MAGIC: [u8; 4] = *b"RUAB";
/// 格式版本。**改格式必须加一**，解码按版本号决定怎么读。
pub const VERSION: u16 = 3;

/// 反序列化失败。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageError {
    pub message: String,
}

impl ImageError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ImageError {}

type Result<T> = std::result::Result<T, ImageError>;

// ── 编码 ──────────────────────────────────────────────────────────────

/// 把一个 `Unit` 编成镜像字节。
pub fn encode(unit: &Unit) -> Vec<u8> {
    let mut w = Writer::default();
    w.raw(&MAGIC);
    w.u16(VERSION);
    w.u16(0); // flags, reserved for variants like "an artifact carrying a profile"

    w.str(&unit.name);

    w.u32(unit.symbols.len() as u32);
    for s in &unit.symbols {
        w.str(s);
    }

    w.u32(unit.types.len() as u32);
    for d in &unit.types {
        w.desc(d);
    }

    w.u32(unit.hosts.len() as u32);
    for h in &unit.hosts {
        w.str(h);
    }

    w.u32(unit.functions.len() as u32);
    for f in &unit.functions {
        w.function(f);
    }

    let sum = checksum(&w.buf);
    w.u32(sum);
    w.buf
}

impl Writer {
    fn desc(&mut self, d: &ClassDescriptor) {
        self.u32(d.type_id.0);
        self.u8(match d.kind {
            TypeKind::Struct => 0,
            TypeKind::Enum => 1,
            TypeKind::Trait => 2,
            TypeKind::Builtin => 3,
            TypeKind::Handle => 4,
        });
        self.u32(d.name.0);
        self.u32(d.size);
        self.u64(d.layout_hash);
        self.u32(d.module.0);

        self.u32(d.fields.len() as u32);
        for f in d.fields {
            self.u32(f.name.0);
            self.u32(f.offset);
            self.u8(f.kind as u8);
        }

        self.u32(d.methods.len() as u32);
        for m in d.methods {
            self.u32(m.name.0);
            self.u32(m.func.0);
            self.u8(m.has_self as u8);
        }

        self.u32(d.traits.len() as u32);
        for t in d.traits {
            self.u32(t.trait_sym.0);
        }

        self.u32(d.variants.len() as u32);
        for v in d.variants {
            self.u32(v.name.0);
            self.u32(v.tag);
        }

        self.u8(d.gc_layout.may_cycle as u8);
        self.u32(d.gc_layout.ref_slots.len() as u32);
        for r in d.gc_layout.ref_slots {
            self.u32(*r);
        }

        match d.finalizer {
            None => self.u8(0),
            Some(f) => {
                self.u8(1);
                self.u32(f.0);
            }
        }
    }

    fn function(&mut self, f: &Function) {
        self.str(&f.name);
        self.u8(f.params);
        self.u16(f.frame_slots);

        self.u32(f.code.len() as u32);
        for i in &f.code {
            self.u8(i.op as u8);
            self.u8(i.a);
            self.u8(i.b);
            self.u8(i.c);
            self.u32(i.aux);
        }

        self.u32(f.consts.strings.len() as u32);
        for s in &f.consts.strings {
            self.str(s);
        }
        self.u32(f.consts.consts.len() as u32);
        for c in &f.consts.consts {
            match *c {
                Const::None => self.u8(0),
                Const::Bool(b) => {
                    self.u8(1);
                    self.u8(b as u8);
                }
                Const::Int(v) => {
                    self.u8(2);
                    self.i64(v);
                }
                Const::Float(v) => {
                    self.u8(3);
                    self.u64(v.to_bits());
                }
                Const::Str(idx) => {
                    self.u8(4);
                    self.u32(idx);
                }
                Const::Func(idx) => {
                    self.u8(5);
                    self.u32(idx);
                }
                Const::Type(id) => {
                    self.u8(6);
                    self.u32(id);
                }
            }
        }

        self.u32(f.lines.len() as u32);
        for l in &f.lines {
            self.u32(l.ip);
            self.u32(l.line);
            self.u32(l.col);
        }

        self.u32(f.type_meta.len() as u32);
        for t in &f.type_meta {
            self.u16(t.slot);
            self.u32(t.type_id);
            self.u8(t.nullable as u8);
            self.u32(t.checked_at);
        }

        self.u32(f.profile.len() as u32);
        for p in &f.profile {
            for c in p.counts {
                self.u32(c);
            }
            self.u32(p.target);
        }

        // v2：`is_async` + 挂起点描述符（ADR-067 §12）。
        //
        // 描述符本来能从代码重算（v1 就是这么活的），写进去是**为了让编译期
        // 拿到它**：AOT 要按这张表把 `await` 点降成状态机的恢复入口，
        // 运行期现算意味着编译期无从下手。
        self.u8(f.is_async as u8);
        self.u32(f.suspend.len() as u32);
        for p in &f.suspend {
            self.u32(p.ip);
            self.u32(p.state);
            self.u32(p.live.len() as u32);
            for s in &p.live {
                self.u16(*s);
            }
        }
    }
}

#[derive(Default)]
struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn raw(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.raw(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.raw(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.raw(&v.to_le_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.raw(&v.to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.raw(s.as_bytes());
    }
}

/// FNV-1a（64→32 截断）。只为"文件被截断 / 改坏"能立刻报错，
/// 不是为了防篡改——那要靠签名，不是校验和。
fn checksum(bytes: &[u8]) -> u32 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (h ^ (h >> 32)) as u32
}

// ── 解码 ──────────────────────────────────────────────────────────────

/// 从镜像字节还原一个 `Unit`。
///
/// 所有下标都在这里校验：`SymbolId` / 函数下标 / 常量下标越界都当场报错，
/// 免得坏镜像把问题拖到运行期变成"字段槽对不上"这种没法查的现象。
pub fn decode(bytes: &[u8]) -> Result<Unit> {
    if bytes.len() < 8 + 4 {
        return Err(ImageError::new("image is too short to hold a header"));
    }
    if bytes[0..4] != MAGIC {
        return Err(ImageError::new("not a .ruab file: wrong magic"));
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != VERSION {
        return Err(ImageError::new(format!(
            "image version is {version}, this build only accepts {VERSION}"
        )));
    }

    let body = &bytes[..bytes.len() - 4];
    let want = checksum(body);
    let got = u32::from_le_bytes([
        bytes[bytes.len() - 4],
        bytes[bytes.len() - 3],
        bytes[bytes.len() - 2],
        bytes[bytes.len() - 1],
    ]);
    if want != got {
        return Err(ImageError::new(format!(
            "checksum mismatch (image says {got:#010x}, computed {want:#010x}); the file may be truncated"
        )));
    }

    let mut r = Reader {
        buf: &body[8..],
        pos: 0,
    };

    let name = r.str()?;

    let n = r.u32()? as usize;
    let mut symbols = Vec::with_capacity(n.min(1 << 16));
    for _ in 0..n {
        symbols.push(intern(r.str()?));
    }

    let n = r.u32()? as usize;
    let mut types = Vec::with_capacity(n.min(1 << 12));
    for _ in 0..n {
        types.push(intern_desc(r.desc()?));
    }
    let type_count = types.len();

    let n = r.u32()? as usize;
    let mut hosts = Vec::with_capacity(n.min(1 << 12));
    for _ in 0..n {
        hosts.push(intern(r.str()?));
    }

    let n = r.u32()? as usize;
    let mut functions = Vec::with_capacity(n.min(1 << 16));
    for idx in 0..n {
        let f = r.function(&symbols, type_count).map_err(|e| {
            ImageError::new(format!("function #{idx}: {}", e.message))
        })?;
        functions.push(Arc::new(f));
    }

    if r.pos != r.buf.len() {
        return Err(ImageError::new(format!(
            "image has {} extra trailing bytes (format version mismatch?)",
            r.buf.len() - r.pos
        )));
    }

    let unit = Unit {
        name,
        functions,
        symbols,
        types,
        hosts,
    };
    check_unit(&unit)?;
    Ok(unit)
}

/// 交叉校验：指令里的 `aux` 到底指哪儿，只有整张表齐了才知道。
fn check_unit(unit: &Unit) -> Result<()> {
    let sym_max = unit.symbols.len() as u32;
    let type_max = unit.types.len() as u32;
    let func_max = unit.functions.len() as u32;

    for d in &unit.types {
        if d.name.0 >= sym_max && sym_max > 0 {
            return Err(ImageError::new(format!(
                "type `{:?}` has a name index {} beyond the symbol table ({})",
                d.type_id.0, d.name.0, sym_max
            )));
        }
        for f in d.fields {
            if f.name.0 >= sym_max && sym_max > 0 {
                return Err(ImageError::new(format!(
                    "type {} has a field-name index {} beyond the symbol table ({})",
                    d.type_id.0, f.name.0, sym_max
                )));
            }
        }
        for m in d.methods {
            if m.func.0 >= func_max {
                return Err(ImageError::new(format!(
                    "type {} has a method index {} beyond the function table ({})",
                    d.type_id.0, m.func.0, func_max
                )));
            }
        }
    }

    for f in &unit.functions {
        for (ip, i) in f.code.iter().enumerate() {
            match i.op {
                Op::LoadConst => {
                    if i.aux >= f.consts.consts.len() as u32 {
                        return Err(ImageError::new(format!(
                            "{}:{} has a constant index {} beyond the constant pool ({})",
                            f.name,
                            ip,
                            i.aux,
                            f.consts.consts.len()
                        )));
                    }
                }
                Op::NewObject => {
                    if i.aux >= type_max {
                        return Err(ImageError::new(format!(
                            "{}:{} has a type index {} beyond the type table ({})",
                            f.name, ip, i.aux, type_max
                        )));
                    }
                }
                // `LoadField` / `StoreField` 的两个下标都能在这里查实：类型表里有
                // descriptor，descriptor 里有字段数。坏镜像不该等到运行期才崩。
                Op::LoadField | Op::StoreField => {
                    let what = i.op.mnemonic();
                    if i.aux >= type_max {
                        return Err(ImageError::new(format!(
                            "{}:{} has a `{what}` type index {} beyond the type table ({})",
                            f.name, ip, i.aux, type_max
                        )));
                    }
                    let n = unit.types[i.aux as usize].fields.len();
                    if i.c as usize >= n {
                        return Err(ImageError::new(format!(
                            "{}:{} has a `{what}` field index {} beyond the field count of type #{} ({})",
                            f.name, ip, i.c, i.aux, n
                        )));
                    }
                }
                // 只校验"确实会生成、且 aux 语义已定"的那几条。
                // `LoadGlobal` / `StoreGlobal` / `LoadMember` / `LoadModule` / `Closure`
                // 在 v1 的 VM 里没有 arm（不生成），校验它们只会把未来的产物误判成坏镜像。
                Op::GetFieldDyn | Op::SetFieldDyn | Op::CallMethodDyn => {
                    if i.aux >= sym_max && sym_max > 0 {
                        return Err(ImageError::new(format!(
                            "{}:{} has a symbol index {} beyond the symbol table ({})",
                            f.name, ip, i.aux, sym_max
                        )));
                    }
                }
                Op::Call => {
                    // `Call.aux` 不总是函数下标：高两位编码了"内建 / 宿主"（ADR-005 §6）。
                    let (builtin, idx) = decode_callee(i.aux);
                    if builtin && is_host(i.aux) {
                        let h = host_index(i.aux);
                        if h as usize >= unit.hosts.len() {
                            return Err(ImageError::new(format!(
                                "{}:{} calls host function {}, but the host name table has only {} entries",
                                f.name,
                                ip,
                                h,
                                unit.hosts.len()
                            )));
                        }
                    } else if builtin {
                        if Builtin::from_index(idx).is_none() {
                            return Err(ImageError::new(format!(
                                "{}:{} uses unknown builtin #{idx}",
                                f.name, ip
                            )));
                        }
                    } else if idx >= func_max {
                        return Err(ImageError::new(format!(
                            "{}:{} has a function index {} beyond the function table ({})",
                            f.name, ip, idx, func_max
                        )));
                    }
                }
                _ => {}
            }
            if i.a as u16 >= f.frame_slots && f.frame_slots > 0 {
                return Err(ImageError::new(format!(
                    "{}:{} writes to slot {}, but the frame has only {} slots",
                    f.name, ip, i.a, f.frame_slots
                )));
            }
        }
    }
    Ok(())
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or_else(|| {
            ImageError::new("length field overflow")
        })?;
        if end > self.buf.len() {
            return Err(ImageError::new(format!(
                "image ends at byte {} ({n} more bytes needed)",
                self.pos
            )));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Result<u64> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_le_bytes(a))
    }
    fn i64(&mut self) -> Result<i64> {
        Ok(self.u64()? as i64)
    }
    fn str(&mut self) -> Result<String> {
        let n = self.u32()? as usize;
        let b = self.take(n)?;
        String::from_utf8(b.to_vec())
            .map_err(|_| ImageError::new(format!("the string at byte {} is not valid UTF-8", self.pos)))
    }
    fn kind(&mut self) -> Result<Kind> {
        Ok(match self.u8()? {
            0 => Kind::None,
            1 => Kind::Bool,
            2 => Kind::Int,
            3 => Kind::Float,
            4 => Kind::Number,
            5 => Kind::Str,
            6 => Kind::Array,
            7 => Kind::Dict,
            8 => Kind::Object,
            9 => Kind::Func,
            10 => Kind::Type,
            11 => Kind::Future,
            other => {
                return Err(ImageError::new(format!(
                    "unknown kind number {other} (value kind numbers are part of the format contract)"
                )));
            }
        })
    }

    fn desc(&mut self) -> Result<ClassDescriptor> {
        let type_id = TypeId(self.u32()?);
        let kind = match self.u8()? {
            0 => TypeKind::Struct,
            1 => TypeKind::Enum,
            2 => TypeKind::Trait,
            3 => TypeKind::Builtin,
            4 => TypeKind::Handle,
            other => {
                return Err(ImageError::new(format!(
                    "type {} has unknown kind number {other}",
                    type_id.0
                )));
            }
        };
        let name = SymbolId(self.u32()?);
        let size = self.u32()?;
        let layout_hash = self.u64()?;
        let module = ModuleId(self.u32()?);

        let n = self.u32()? as usize;
        let mut fields = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            let name = SymbolId(self.u32()?);
            let offset = self.u32()?;
            let kind = self.kind()?;
            fields.push(FieldDesc {
                name,
                offset,
                kind,
            });
        }

        let n = self.u32()? as usize;
        let mut methods = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            let name = SymbolId(self.u32()?);
            let func = FuncRef(self.u32()?);
            let has_self = self.u8()? != 0;
            methods.push(MethodDesc {
                name,
                func,
                has_self,
            });
        }

        let n = self.u32()? as usize;
        let mut traits = Vec::with_capacity(n.min(1 << 12));
        for _ in 0..n {
            traits.push(TraitImpl {
                trait_sym: SymbolId(self.u32()?),
            });
        }

        let n = self.u32()? as usize;
        let mut variants = Vec::with_capacity(n.min(1 << 12));
        for _ in 0..n {
            variants.push(VariantDesc {
                name: SymbolId(self.u32()?),
                tag: self.u32()?,
            });
        }

        let may_cycle = self.u8()? != 0;
        let n = self.u32()? as usize;
        let mut ref_slots = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            ref_slots.push(self.u32()?);
        }

        let finalizer = if self.u8()? != 0 {
            Some(FuncRef(self.u32()?))
        } else {
            None
        };

        Ok(ClassDescriptor {
            type_id,
            kind,
            name,
            size,
            layout_hash,
            module,
            fields: Box::leak(fields.into_boxed_slice()),
            variants: Box::leak(variants.into_boxed_slice()),
            methods: Box::leak(methods.into_boxed_slice()),
            traits: Box::leak(traits.into_boxed_slice()),
            gc_layout: GcLayout {
                may_cycle,
                ref_slots: Box::leak(ref_slots.into_boxed_slice()),
            },
            finalizer,
        })
    }

    fn function(&mut self, symbols: &[&'static str], type_count: usize) -> Result<Function> {
        let name = self.str()?;
        let params = self.u8()?;
        let frame_slots = self.u16()?;

        let n = self.u32()? as usize;
        if n > (1 << 24) {
            return Err(ImageError::new(format!("{name} has an implausible instruction count {n}")));
        }
        let mut code = Vec::with_capacity(n);
        for ip in 0..n {
            let b = self.u8()?;
            let op = op::from_u8(b).ok_or_else(|| {
                ImageError::new(format!(
                    "{name}:{ip} uses unknown opcode {b:#04x} (an artifact from a newer compiler?)"
                ))
            })?;
            let a = self.u8()?;
            let bb = self.u8()?;
            let c = self.u8()?;
            let aux = self.u32()?;
            code.push(Instr::new(op, a, bb, c, aux));
        }

        let n = self.u32()? as usize;
        let mut strings = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            strings.push(self.str()?.into_boxed_str());
        }
        let n = self.u32()? as usize;
        let mut consts = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            let c = match self.u8()? {
                0 => Const::None,
                1 => Const::Bool(self.u8()? != 0),
                2 => Const::Int(self.i64()?),
                3 => Const::Float(f64::from_bits(self.u64()?)),
                4 => Const::Str(self.u32()?),
                5 => Const::Func(self.u32()?),
                6 => Const::Type(self.u32()?),
                other => {
                    return Err(ImageError::new(format!(
                        "{name} references unknown constant #{other}"
                    )));
                }
            };
            consts.push(c);
        }
        let pool = ConstantPool::from_parts(strings, consts);

        // 字符串常量与类型常量的下标只有常量池齐了才能校验。
        for (i, c) in pool.consts.iter().enumerate() {
            match *c {
                Const::Str(s) if s as usize >= pool.strings.len() => {
                    return Err(ImageError::new(format!(
                        "{name} constant {i} points at string {}, but the pool has only {}",
                        s,
                        pool.strings.len()
                    )));
                }
                Const::Type(t) if t as usize >= type_count => {
                    return Err(ImageError::new(format!(
                        "{name} constant {i} points at type {t}, but the table has only {type_count}",
                    )));
                }
                _ => {}
            }
        }

        let n = self.u32()? as usize;
        let mut lines = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            let ip = self.u32()?;
            let line = self.u32()?;
            let col = self.u32()?;
            lines.push(LineEntry { ip, line, col });
        }

        let n = self.u32()? as usize;
        let mut type_meta = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            let slot = self.u16()?;
            let type_id = self.u32()?;
            let nullable = self.u8()? != 0;
            let checked_at = self.u32()?;
            if slot as usize >= frame_slots.max(1) as usize {
                return Err(ImageError::new(format!(
                    "{name} type_meta points at slot {slot}, but the frame has only {frame_slots} slots"
                )));
            }
            type_meta.push(SlotType {
                slot,
                type_id,
                nullable,
                checked_at,
            });
        }

        let n = self.u32()? as usize;
        let mut profile = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            let mut counts = [0u32; 4];
            for c in counts.iter_mut() {
                *c = self.u32()?;
            }
            let target = self.u32()?;
            profile.push(ProfileSlot { counts, target });
        }

        // v2：`is_async` + 挂起点描述符。ip 必须真的指着一条 `Op::Await`，
        // 否则"醒来重跑的那条指令"跟描述符对不上，恢复出来的现场是错的。
        let is_async = self.u8()? != 0;
        let n = self.u32()? as usize;
        let mut suspend = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            let ip = self.u32()?;
            let state = self.u32()?;
            let k = self.u32()? as usize;
            let mut live = Vec::with_capacity(k.min(1 << 16));
            for _ in 0..k {
                let s = self.u16()?;
                if s as usize >= frame_slots.max(1) as usize {
                    return Err(ImageError::new(format!(
                        "{name} suspend point points at slot {s}, but the frame has only {frame_slots} slots"
                    )));
                }
                live.push(s);
            }
            match code.get(ip as usize) {
                Some(i) if i.op == Op::Await => {}
                _ => {
                    return Err(ImageError::new(format!(
                        "{name} suspend point ip={ip} is not an `Await`: corrupt image"
                    )));
                }
            }
            suspend.push(SuspendPoint { ip, state, live });
        }
        // 反向的一致性：有挂起点就一定是 `async fn`。反过来不成立 ——
        // 一个 `async fn` 可以一条 `await` 都没有（那它不会真挂起）。
        if !is_async && !suspend.is_empty() {
            return Err(ImageError::new(format!(
                "{name} has suspend points but is not an `async fn`: corrupt image"
            )));
        }

        let _ = symbols;
        Ok(Function {
            name,
            params,
            frame_slots,
            code,
            consts: pool,
            lines,
            type_meta,
            profile,
            is_async,
            suspend,
        })
    }
}

/// 名字表在产物里存的是内容，进程里要的是身份：解码时泄漏一次，
/// 让 `Unit` 继续持有 `&'static str`（与 `rua-compile` 的 `Box::leak` 同一套约定）。
fn intern(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn intern_desc(d: ClassDescriptor) -> &'static ClassDescriptor {
    Box::leak(Box::new(d))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unit 没有 Debug（也不该为测试加一个），所以自己拆。
    fn must_fail(bytes: &[u8]) -> ImageError {
        match decode(bytes) {
            Ok(_) => panic!("an image of {} bytes should have been rejected", bytes.len()),
            Err(e) => e,
        }
    }

    fn sample_unit() -> Unit {
        let pool = ConstantPool::from_parts(
            vec!["hello".into()],
            vec![Const::Int(7), Const::Str(0)],
        );
        let f = Function {
            name: "main::main".into(),
            params: 0,
            frame_slots: 4,
            code: vec![
                Instr::new(Op::LoadConst, 0, 0, 0, 0),
                Instr::new(Op::LoadConst, 1, 0, 0, 1),
                Instr::three(Op::Add, 2, 0, 1),
                Instr::unary(Op::Return, 2, 0),
            ],
            consts: pool,
            lines: vec![
                LineEntry {
                    ip: 0,
                    line: 1,
                    col: 1,
                },
                LineEntry {
                    ip: 2,
                    line: 2,
                    col: 3,
                },
            ],
            type_meta: vec![SlotType {
                slot: 2,
                type_id: 0x102,
                nullable: false,
                checked_at: 3,
            }],
            profile: Vec::new(),
            is_async: true,
            suspend: Vec::new(),
        };
        Unit {
            name: "main".into(),
            functions: vec![Arc::new(f)],
            symbols: vec!["x", "P"],
            types: Vec::new(),
            hosts: vec!["print"],
        }
    }

    #[test]
    fn roundtrips_a_unit() {
        let unit = sample_unit();
        let bytes = encode(&unit);
        let back = decode(&bytes).expect("must decode what we just wrote");

        assert_eq!(back.name, "main");
        assert_eq!(back.symbols, vec!["x", "P"]);
        assert_eq!(back.hosts, vec!["print"]);
        assert_eq!(back.functions.len(), 1);

        let f = &back.functions[0];
        assert_eq!(f.name, "main::main");
        assert_eq!(f.frame_slots, 4);
        assert_eq!(f.code.len(), 4);
        assert_eq!(f.code[2], Instr::three(Op::Add, 2, 0, 1));
        assert_eq!(f.consts.at(0), Const::Int(7));
        assert_eq!(f.consts.str_at(0), "hello");
        assert_eq!(f.lines[1].ip, 2);
        assert_eq!(f.type_meta[0].checked_at, 3);
        // 再编一遍必须逐字节相同：编码是无状态、确定的。
        assert_eq!(encode(&back), bytes);
    }

    #[test]
    fn truncated_image_is_rejected() {
        let bytes = encode(&sample_unit());
        for cut in [0, 4, 9, bytes.len() / 2, bytes.len() - 1] {
            let e = must_fail(&bytes[..cut]);
            assert!(!e.message.is_empty(), "truncating to {cut} bytes must still produce a message");
        }
    }

    #[test]
    fn wrong_magic_is_rejected() {
        let mut bytes = encode(&sample_unit());
        bytes[0] = b'X';
        assert!(must_fail(&bytes).message.contains("magic"));
    }

    #[test]
    fn corrupted_byte_breaks_the_checksum() {
        let mut bytes = encode(&sample_unit());
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        let e = must_fail(&bytes);
        assert!(e.message.contains("checksum"), "{}", e.message);
    }
}
