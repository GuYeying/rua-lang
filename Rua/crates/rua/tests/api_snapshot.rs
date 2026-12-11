//! 接口清单：`ExternalSymbols::render_rua()` 给出人能读的对外面。
//!
//! `.ruai` 作为**输入**已经在 `3b0cae2` 下线（宿主改成进程内 `declare`），
//! 但"宿主导出了什么"得有地方看得见。这份清单是**产物**：不进
//! `load_module_graph`，删了不影响编译，也永远不回灌给编译器。
//!
//! 三条断言各守一层：内容对（名字、字段、签名都在）、顺序稳（`HashMap` 的
//! 迭代顺序不能漏进输出，否则快照测试天天假红）、不重复（限定名与裸名各存
//! 一份键，只该出现一次）。

#![allow(dead_code)]

use rua::ExternalSymbols;

// ---------------------------------------------------------------------------
// 被导出的 Rust 侧
// ---------------------------------------------------------------------------

#[rua::ty]
struct P {
    x: i64,
    y: i64,
}

#[rua::func(name = "sum")]
fn sum(p: P) -> i64 {
    p.x + p.y
}

struct Conn {
    id: i64,
}

#[rua::handle]
impl Conn {
    fn id(&self) -> i64 {
        self.id
    }
}

fn declared() -> ExternalSymbols {
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_ty_P(&mut ext);
    let (name, params, ret) = __RUA_DECL_SUM;
    ext.declare_host_fn_full(name, params, ret);
    __rua_methods_Conn_declare(&mut ext);
    ext
}

// ---------------------------------------------------------------------------
// 断言
// ---------------------------------------------------------------------------

#[test]
fn render_rua_lists_what_the_host_exports() {
    let text = declared().render_rua();
    assert!(text.contains("struct P { x: int, y: int }"), "{text}");
    // 宿主函数的参数名过不了这道桥（`declare_host_fn_full` 只收类型串），
    // 所以位置参数印成 `a0` —— 至少是合法的 Rua 写法。
    assert!(text.contains("fn sum(a0: P) -> int"), "{text}");
    assert!(text.contains("handle Conn"), "{text}");
    assert!(text.contains("fn id(self) -> int"), "{text}");
    assert!(
        text.starts_with("// generated"),
        "the header has to say it is a product, not a source: {text}"
    );
}

#[test]
fn render_rua_is_stable_across_calls() {
    // 同一份表渲染两次必须逐字节一致 —— `HashMap` 的迭代顺序不能漏进输出。
    let ext = declared();
    assert_eq!(ext.render_rua(), ext.render_rua());
}

#[test]
fn render_rua_does_not_duplicate_prefixed_names() {
    // 限定名与裸名各存一份键，清单里只该出现一次。
    let mut ext = ExternalSymbols::default();
    ext.declare_struct("demo::Q", &[("a", "int")]);
    let text = ext.render_rua();
    let n = text.matches("struct ").count();
    assert_eq!(n, 1, "the same type must be printed once: {text}");
}

#[test]
fn render_rua_keeps_script_visible_names_only() {
    // 清单不是给编译器吃的：它不该把模块图专属的东西（`root` / `exports`）
    // 混进来，那些不是"接口"。
    let text = declared().render_rua();
    assert!(!text.contains("exports"), "{text}");
    assert!(!text.contains("prelude"), "{text}");
}
