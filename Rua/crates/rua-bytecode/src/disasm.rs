//! 反汇编。
//!
//! golden test 的唯一真相来源。**输出格式要稳定**：任何代码生成的改动都会改变
//! 文本，逼人在 diff 里看见。所以这里按操作的语义分组打印操作数，
//! 而不是无脑 `a b c aux` —— 后者会把 `Jump` 的偏移打成 `r0`。

use core::fmt::Write as _;

use crate::builtin::decode_callee;
use crate::instr::Instr;
use crate::op::Op;
use crate::unit::Function;

/// 单条指令的文本形式（不含行号）。
pub fn instr_text(ip: u32, i: &Instr) -> String {
    let a = i.a;
    let b = i.b;
    let c = i.c;
    let aux = i.aux;
    let target = ip as i64 + 1 + i.rel() as i64;
    let mut s = String::new();
    let _ = write!(s, "{ip:04X}  {:<14}", i.op.mnemonic());

    match i.op {
        Op::Nop | Op::ReturnNone | Op::GcCheck => {}

        // 建闭包（ADR-082）：目标槽、常量池里的函数下标、捕获窗口。
        // `c == 0` 就只是个函数值，那时窗口起点没有意义，不打印。
        Op::Closure => {
            if c == 0 {
                let _ = write!(s, "r{a}  #{}  (no captures)", aux);
            } else {
                let _ = write!(s, "r{a}  #{}  captures r{b}..{}", aux, b + c - 1);
            }
        }

        Op::Jump => {
            let _ = write!(s, "-> {target:04X}  ({:+})", i.rel());
        }
        Op::JumpIf | Op::JumpIfNot => {
            let _ = write!(s, "r{a} -> {target:04X}");
        }

        Op::LoadConst => {
            let _ = write!(s, "r{a}  #{}", aux);
        }
        Op::LoadNone => {
            let _ = write!(s, "r{a}");
        }
        Op::TryPropagate => {
            let _ = write!(s, "r{a}  r{b}");
        }
        Op::LoadBool => {
            let _ = write!(s, "r{a}  {}", b != 0);
        }

        Op::Add
        | Op::Sub
        | Op::Mul
        | Op::Div
        | Op::Rem
        | Op::BitAnd
        | Op::BitOr
        | Op::BitXor
        | Op::Shl
        | Op::Shr
        | Op::Eq
        | Op::Ne
        | Op::Lt
        | Op::Le
        | Op::Gt
        | Op::Ge
        | Op::ArrayGet
        | Op::ArraySet
        | Op::DictGet
        | Op::DictSet
        | Op::ConcatN
        | Op::InitField => {
            let _ = write!(s, "r{a}  r{b}  r{c}");
        }

        Op::Neg
        | Op::Not
        | Op::Move
        | Op::ToInt
        | Op::ToFloat
        | Op::ToString
        | Op::TypeOf
        | Op::IsType
        | Op::Await
        | Op::MakeFuture
        | Op::Return
        | Op::CheckNotNone
        | Op::ArrayPush
        | Op::ArrayLen
        | Op::DictLen
        | Op::GetFieldDyn
        | Op::SetFieldDyn => {
            let _ = write!(s, "r{a}  r{b}");
        }

        Op::DictEntry => {
            let _ = write!(s, "r{a}  r{b}  r{c}  {}", if aux == 0 { "key" } else { "val" });
        }

        Op::CheckType => {
            let _ = write!(s, "r{a}  #{aux}");
        }

        Op::Call | Op::CallAsync => {
            let (is_builtin, idx) = decode_callee(aux);
            if is_builtin {
                let name = crate::builtin::Builtin::from_index(idx)
                    .map(|b| b.name())
                    .unwrap_or("<unknown>");
                let _ = write!(s, "r{a}  argc={b}  builtin {name}");
            } else {
                let _ = write!(s, "r{a}  argc={b}  fn#{idx}");
            }
        }
        Op::CallDyn => {
            let _ = write!(s, "r{a}  argc={b}  r{c}");
        }
        Op::CallMethodDyn => {
            let _ = write!(s, "r{a}  argc={b}  sym#{aux}");
        }
        Op::LoadField | Op::StoreField => {
            let _ = write!(s, "r{a}  r{b}  desc#{aux}+{c}");
        }

        Op::NewObject | Op::NewColumn => {
            let _ = write!(s, "r{a}  desc#{aux}");
        }
        Op::NewArray | Op::NewDict => {
            let _ = write!(s, "r{a}  cap={b}");
        }
        Op::CheckLayout => {
            let _ = write!(s, "r{a}  module#{aux}");
        }

        Op::LoadModule => {
            let _ = write!(s, "r{a}  module#{aux}");
        }
        Op::LoadGlobal => {
            let _ = write!(s, "r{a}  global#{aux}");
        }
        Op::StoreGlobal => {
            let _ = write!(s, "r{a}  global#{aux}");
        }
        Op::LoadMember => {
            let _ = write!(s, "r{a}  r{b}  sym#{aux}");
        }
        Op::Panic => {
            let _ = write!(s, "r{a}");
        }
    }

    s.trim_end().to_string()
}

/// 整个函数的反汇编。
pub fn disassemble(f: &Function) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "func {} ({}) slots={}",
        f.name, f.params, f.frame_slots
    );
    let mut last_line = u32::MAX;
    for (ip, instr) in f.code.iter().enumerate() {
        let ip = ip as u32;
        let _ = write!(out, "  {}", instr_text(ip, instr));
        if let Some((line, _col)) = f.locate(ip) {
            if line != last_line {
                let _ = write!(out, "            ; line {line}");
                last_line = line;
            }
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jump_prints_target_not_slot() {
        // rel=+2 → 从 0 跳到 3
        let i = Instr::jump(Op::Jump, 0, 2);
        let text = instr_text(0, &i);
        assert!(text.contains("-> 0003"), "{text}");
        assert!(!text.contains("r0  r0"), "{text}");
    }

    #[test]
    fn call_shows_callee() {
        let i = Instr::new(Op::Call, 2, 1, 0, 7);
        let text = instr_text(0, &i);
        assert!(text.contains("fn#7"), "{text}");
        assert!(text.contains("argc=1"), "{text}");
    }

    #[test]
    fn builtin_call_shows_name() {
        let i = crate::builtin::call_builtin(1, 1, crate::builtin::Builtin::Print);
        let text = instr_text(0, &i);
        assert!(text.contains("builtin print"), "{text}");
    }
}
