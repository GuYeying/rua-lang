//! `Option<T>` / `Result<T, E>` 在绑定里的三个位置：形参、`struct` 字段、`enum` 载荷。
//!
//! 返回值那一路（`pack_ret`）本来就通。这一组守的是另外三处：
//! 宿主函数收 `Option` / `Result`、`#[rua::ty]` 的字段双向、`enum` 变体载荷双向。
//!
//! 口径：脚本侧 `Option<T>` 就是 `T?`（`None` / 裸值），`Result<T, E>` 就是
//! `std.result` 那个普通 enum（`Ok(值)` / `Err(消息)`，`E` 只借 `Display`）。

#![allow(dead_code)]

use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::Compiler;

// ---------------------------------------------------------------------------
// 被导出的 Rust 侧
// ---------------------------------------------------------------------------

/// 形参是 `Option<i64>`：脚本侧传 `int?`。
#[rua::func]
fn tag_of(tag: Option<i64>) -> String {
    match tag {
        Some(t) => format!("tag:{t}"),
        None => "tag:none".to_string(),
    }
}

/// 形参是 `Result<i64, String>`：`Err` 的消息靠 `E: From<String>` 还原。
#[rua::func]
fn verdict(r: Result<i64, String>) -> String {
    match r {
        Ok(v) => format!("ok:{v}"),
        Err(e) => format!("err:{e}"),
    }
}

/// 字段里放 `Option` / `Result`。
#[rua::ty]
struct Slot {
    maybe: Option<i64>,
    res: Result<i64, String>,
}

/// 字段读出来 → 返回值。
#[rua::func(name = "Slot::peek")]
fn slot_peek(s: Slot) -> Option<i64> {
    s.maybe
}

#[rua::func(name = "Slot::verdict")]
fn slot_verdict(s: Slot) -> Result<i64, String> {
    s.res
}

/// `enum` 载荷里放 `Option` / `Result`。
#[rua::ty]
enum Cell {
    Blank,
    Filled(Option<i64>),
    Bad(Result<i64, String>),
}

#[rua::func(name = "Cell::peek")]
fn cell_peek(c: Cell) -> Option<i64> {
    match c {
        Cell::Blank => None,
        Cell::Filled(v) => v,
        Cell::Bad(Ok(v)) => Some(v),
        Cell::Bad(Err(_)) => None,
    }
}

/// `#[rua::interface]` 的方法：参数和返回值跟普通函数一样，`Option` / `Result` /
/// 宿主类型都能过（`RuaObj` 手里有 `vm` 指针，造对象不要额外的 `&mut Vm`）。
#[rua::interface]
trait Tagger {
    fn tag(&self, hint: Option<i64>) -> String;
}

/// `Result` 双向 + 宿主类型双向。
#[rua::interface]
trait Vault {
    fn put(&self, r: Result<i64, String>) -> Result<i64, String>;
    fn round_trip(&self, s: Slot) -> Slot;
}

#[rua::func]
fn tag_some(x: impl Tagger) -> String {
    x.tag(Some(1))
}

#[rua::func]
fn tag_none(x: impl Tagger) -> String {
    x.tag(None)
}

#[rua::func]
fn vault_put(x: impl Vault, ok: bool) -> String {
    let r: Result<i64, String> = if ok {
        Ok(7)
    } else {
        Err("no".to_string())
    };
    match x.put(r) {
        Ok(v) => format!("ok:{v}"),
        Err(e) => format!("err:{e}"),
    }
}

#[rua::func]
fn vault_round_trip(x: impl Vault) -> i64 {
    let s = Slot {
        maybe: Some(5),
        res: Ok(9),
    };
    let back = x.round_trip(s);
    back.maybe.unwrap_or(0)
        + match back.res {
            Ok(v) => v,
            Err(_) => 0,
        }
}

// ---------------------------------------------------------------------------
// 跑起来
// ---------------------------------------------------------------------------

fn run(src: &str) -> String {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_ty_Slot(&mut ext);
    __rua_ty_Cell(&mut ext);
    __rua_interface_Tagger(&mut ext);
    __rua_interface_Vault(&mut ext);
    for d in [
        __RUA_DECL_TAG_OF,
        __RUA_DECL_VERDICT,
        __RUA_DECL_SLOT_PEEK,
        __RUA_DECL_SLOT_VERDICT,
        __RUA_DECL_CELL_PEEK,
        __RUA_DECL_TAG_SOME,
        __RUA_DECL_TAG_NONE,
        __RUA_DECL_VAULT_PUT,
        __RUA_DECL_VAULT_ROUND_TRIP,
    ] {
        ext.declare_host_fn_full(d.0, d.1, d.2);
    }
    ext.assume_complete = true;

    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let diags: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    assert!(diags.is_empty(), "the analysis pass should report nothing: {diags:?}");

    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    for (n, p, _) in [
        __RUA_DECL_TAG_OF,
        __RUA_DECL_VERDICT,
        __RUA_DECL_SLOT_PEEK,
        __RUA_DECL_SLOT_VERDICT,
        __RUA_DECL_CELL_PEEK,
        __RUA_DECL_TAG_SOME,
        __RUA_DECL_TAG_NONE,
        __RUA_DECL_VAULT_PUT,
        __RUA_DECL_VAULT_ROUND_TRIP,
    ] {
        cc = cc.with_host(n, p.len());
    }
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_install_tag_of(&mut vm);
    __rua_install_verdict(&mut vm);
    __rua_install_slot_peek(&mut vm);
    __rua_install_slot_verdict(&mut vm);
    __rua_install_cell_peek(&mut vm);
    __rua_install_tag_some(&mut vm);
    __rua_install_tag_none(&mut vm);
    __rua_install_vault_put(&mut vm);
    __rua_install_vault_round_trip(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    vm.display_value(&v)
}

#[test]
fn result_and_host_types_across_trait_methods() {
    // trait 方法跟普通函数同一套口径：`Result` 双向、宿主类型双向。
    // 之前这两样在 `#[rua::interface]` 上是硬拒的 —— 理由（"impl 里只有 &self，
    // 造不出对象"）站不住：`RuaObj` 手里本来就存着 `vm` 指针。
    let out = run(r#"
struct Slot { maybe: int?, res: Result<int, string> }

trait Vault {
    fn put(self, r: Result<int, string>) -> Result<int, string>
    fn round_trip(self, s: Slot) -> Slot
}

struct Gate { n: int }
impl Vault for Gate {
    fn put(self, r: Result<int, string>) -> Result<int, string> {
        return match r {
            Ok(v) => Ok(v * 2),
            Err(e) => Err("got:" + e),
        };
    }
    fn round_trip(self, s: Slot) -> Slot {
        return Slot { maybe: s.maybe, res: Ok(1) };
    }
}

fn main() -> string {
    let g = Gate { n: 0 };
    let a: string = __host_vault_put(g, true);
    let b: string = __host_vault_put(g, false);
    let c: int = __host_vault_round_trip(g);
    return a + "|" + b + "|" + to_string(c);
}
"#);
    assert_eq!(out, "ok:14|err:got:no|6");
}

#[test]
fn option_as_a_trait_method_param() {
    // `impl` 里只有 `&self`，`Option` 能就地拼（`None` 就是 `Value::None`）。
    let out = run(r#"
trait Tagger { fn tag(self, hint: int?) -> string }

struct Echo { n: int }
impl Tagger for Echo {
    fn tag(self, hint: int?) -> string {
        return match hint {
            None => "none",
            v => "some:" + to_string(v),
        };
    }
}

fn main() -> string {
    let e = Echo { n: 0 };
    let a: string = __host_tag_some(e);
    let b: string = __host_tag_none(e);
    return a + "|" + b;
}
"#);
    assert_eq!(out, "some:1|none");
}

#[test]
fn option_and_result_as_params() {
    // `None` 落到 `Option::None`；裸 `7` 落到 `Some(7)`；
    // `Ok(3)` / `Err("bad")` 是脚本侧的真 Result 值。
    let out = run(r#"
fn main() -> string {
    let a: string = __host_tag_of(None);
    let b: string = __host_tag_of(7);
    let c: string = __host_verdict(Ok(3));
    let d: string = __host_verdict(Err("bad"));
    return a + "|" + b + "|" + c + "|" + d;
}
"#);
    assert_eq!(out, "tag:none|tag:7|ok:3|err:bad");
}

#[test]
fn option_and_result_inside_struct_fields() {
    // 双向：脚本构造 `Slot` 走 `unpack_field`，读字段走 `pack_field`。
    // 脚本侧要自己写一份同形状的 struct：宿主 `#[rua::ty]` 只交形状，不交定义。
    let out = run(r#"
struct Slot { maybe: int?, res: Result<int, string> }

fn main() -> string {
    let a = Slot { maybe: 7, res: Ok(3) };
    let b = Slot { maybe: None, res: Err("bad") };
    let p: int? = Slot::peek(a);
    let q: string = match Slot::verdict(a) { Ok(v) => to_string(v), Err(e) => "err:" + e };
    let r: int? = Slot::peek(b);
    let s: string = match Slot::verdict(b) { Ok(v) => to_string(v), Err(e) => "err:" + e };
    return to_string(p) + "|" + q + "|" + to_string(r) + "|" + s;
}
"#);
    assert_eq!(out, "7|3|None|err:bad");
}

#[test]
fn option_and_result_inside_enum_payloads() {
    let out = run(r#"
enum Cell { Blank, Filled(int?), Bad(Result<int, string>) }

fn main() -> string {
    let a = Cell::Blank;
    let b = Cell::Filled(7);
    let c = Cell::Filled(None);
    let d = Cell::Bad(Ok(3));
    let p: int? = Cell::peek(a);
    let q: int? = Cell::peek(b);
    let r: int? = Cell::peek(c);
    let s: int? = Cell::peek(d);
    return to_string(p) + "|" + to_string(q) + "|" + to_string(r) + "|" + to_string(s);
}
"#);
    assert_eq!(out, "None|7|None|3");
}
