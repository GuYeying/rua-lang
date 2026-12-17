//! 模块系统：`mod` 与文件模块是同一种东西（ADR-078）。
//!
//! 这一组**必须走模块图**：单模块 API（`analyze_source` / `Compiler::compile`）
//! 装不下多个模块节点，`mod` 在那里被展平成名字前缀，测不到 `pub` 边界、
//! `mod` 内 `use` 作用域、`mod a;` 与同名冲突。

use rua::core::MemoryLoader;
use rua::{Compiler, Severity, Value, Vm};

fn graph_of(entry: &str, files: &[(&str, &str)]) -> rua::ModuleGraph {
    let loader = MemoryLoader::new(
        files
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<Vec<_>>(),
    );
    rua::load_module_graph(entry, &loader)
}

fn errors(g: &rua::ModuleGraph) -> Vec<String> {
    g.modules
        .iter()
        .flat_map(|m| &m.diagnostics)
        .filter(|d| d.severity == Severity::Error)
        .map(|d| d.message.clone())
        .collect()
}

fn run(files: &[(&str, &str)]) -> Value {
    let g = graph_of("main", files);
    let errs = errors(&g);
    assert!(errs.is_empty(), "the analysis pass should report nothing: {errs:?}");
    let unit = Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile_graph(&g)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message));
    let mut vm = Vm::new();
    vm.call(&unit, "main::main").expect("the run should not fail")
}

fn run_int(files: &[(&str, &str)]) -> i64 {
    match run(files) {
        Value::Int(i) => i,
        other => panic!("expected int, got {other:?}"),
    }
}

fn main_only(src: &str) -> [(&str, &str); 1] {
    [("main", src)]
}

/// `mod a { ... }` 与 `a.rua` 产出同一个节点：名字都是 `a`，项都是 `a::f`。
#[test]
fn inline_mod_and_file_mod_share_the_same_name() {
    let inline = run_int(&main_only(
        "mod a { pub fn f() -> int { 1 } }\nfn main() -> int { a::f() }\n",
    ));
    let file = run_int(&[
        ("main", "mod a;\nfn main() -> int { a::f() }\n"),
        ("a", "pub fn f() -> int { 1 }\n"),
    ]);
    assert_eq!(inline, 1);
    assert_eq!(file, 1, "the two spellings should be equivalent");
}

#[test]
fn const_is_visible_across_modules_with_use_and_qualified_path() {
    let files = [
        (
            "main",
            "use cfg::LIMIT;\nuse cfg::BONUS as B;\nfn main() -> int { LIMIT + B + cfg::EXTRA }\n",
        ),
        (
            "cfg",
            "pub const LIMIT: int = 30;\npub const BONUS: int = 10;\npub const EXTRA: int = 2;\n",
        ),
    ];
    assert_eq!(run_int(&files), 42);
}

#[test]
fn const_can_depend_on_other_modules_consts() {
    let files = [
        (
            "main",
            "use mid;\nconst TOTAL: int = mid::HALF + 1;\nfn main() -> int { TOTAL + mid::HALF }\n",
        ),
        (
            "mid",
            "use base::N;\npub const HALF: int = N * 2;\n",
        ),
        ("base", "pub const N: int = 10;\n"),
    ];
    assert_eq!(run_int(&files), 41);
}

#[test]
fn inline_mod_const_is_visible_as_module_item() {
    let src = "mod m { pub const K: int = 7; }\nfn main() -> int { m::K }\n";
    assert_eq!(run_int(&main_only(src)), 7);
}

#[test]
fn const_can_cross_inline_mod_boundary_both_ways() {
    let src = "\
const BASE: int = 40;
mod m {
    pub const FROM_PARENT: int = BASE + 2;
    pub const OWN: int = 5;
}
const FROM_CHILD: int = m::OWN + 1;
fn main() -> int { m::FROM_PARENT + FROM_CHILD }
";
    assert_eq!(run_int(&main_only(src)), 48);
}

#[test]
fn private_const_is_not_visible_across_modules() {
    let g = graph_of(
        "main",
        &[
            ("main", "use cfg::SECRET;\nfn main() -> int { SECRET }\n"),
            ("cfg", "const SECRET: int = 1;\n"),
        ],
    );
    let errs = errors(&g);
    assert!(
        errs.iter().any(|e| e.contains("private")),
        "a private const must not cross module boundary: {errs:?}"
    );
}

/// 同名两处定义必须报错，不再"各叫各的"。
#[test]
fn inline_mod_and_file_with_same_name_conflict() {
    let g = graph_of(
        "main",
        &[
            ("main", "mod a { pub fn g() -> int { 2 } }\nfn main() -> int { a::g() }\n"),
            ("a", "pub fn f() -> int { 1 }\n"),
        ],
    );
    let errs = errors(&g);
    assert!(
        errs.iter().any(|e| e.contains("of the same name") || e.contains("two sources")),
        "{errs:?}"
    );
}

/// `mod` 内没有 `pub` 的项，父模块看不见（子可见父、父不可见子）。
#[test]
fn mod_private_item_is_hidden_from_parent() {
    let g = graph_of(
        "main",
        &[(
            "main",
            "mod m { fn f() -> int { 3 } }\nfn main() -> int { m::f() }\n",
        )],
    );
    assert!(!errors(&g).is_empty(), "a private item must not be callable from the parent module");
}

/// `mod` 内 `use` 有独立作用域，`super::` 指父模块。
#[test]
fn use_inside_mod_is_scoped_to_it() {
    let src = "\
mod b { pub fn c() -> int { 5 } }
mod a {
    use super::b::c;
    pub fn f() -> int { c() + 1 }
}
fn main() -> int { a::f() }
";
    assert_eq!(run_int(&main_only(src)), 6);
}

/// `crate::` 从 crate 根算，`self::` 是当前模块。
#[test]
fn crate_and_self_paths() {
    let src = "\
mod a {
    pub fn outer() -> int { 1 }
    pub mod b {
        pub fn f() -> int { crate::a::outer() + self::g() }
        fn g() -> int { 1 }
    }
}
fn main() -> int { a::b::f() }
";
    assert_eq!(run_int(&main_only(src)), 2);
}

/// `super::super::` 逐级上溯。
#[test]
fn super_super_walks_up() {
    let src = "\
mod a {
    pub fn root() -> int { 9 }
    pub mod b {
        pub mod c {
            pub fn f() -> int { super::super::root() }
        }
    }
}
fn main() -> int { a::b::c::f() }
";
    assert_eq!(run_int(&main_only(src)), 9);
}

/// `mod a;` 的内容来自同路径的文件，路径按声明处推算（`a.rua` 里的 `mod b` → `a/b.rua`）。
#[test]
fn mod_decl_nests_file_paths() {
    let files: &[(&str, &str)] = &[
        ("main", "mod a;\nfn main() -> int { a::f() }\n"),
        ("a", "mod b;\npub fn f() -> int { b::g() }\n"),
        ("a.b", "pub fn g() -> int { 4 }\n"),
    ];
    assert_eq!(run_int(files), 4);
}

/// 全限定名 = 模块树路径（`a::b::f`），不是"入口名 + 点路径"。
#[test]
fn qualified_name_follows_the_module_tree() {
    let g = graph_of(
        "main",
        &[(
            "main",
            "mod a { pub mod b { pub fn deep() -> int { 1 } } }\nfn main() -> int { 1 }\n",
        )],
    );
    assert!(errors(&g).is_empty(), "{:?}", errors(&g));
    let unit = Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile_graph(&g)
        .unwrap();
    assert!(
        unit.functions.iter().any(|f| f.name == "a::b::deep"),
        "actually got: {:?}",
        unit.functions.iter().map(|f| &f.name).collect::<Vec<_>>()
    );
}

/// `mod a;` 指向不存在的文件时，诊断落在声明处并给出期望路径。
#[test]
fn mod_decl_missing_file_is_reported() {
    let g = graph_of("main", &[("main", "mod a;\nfn main() -> int { 0 }\n")]);
    let errs = errors(&g);
    assert!(errs.iter().any(|e| e.contains("a.rua")), "{errs:?}");
}

// ------------------------------------------------------------ 通配与 `pub mod`（补遗）

/// `use super::*;`：父模块以下的子模块名进作用域，`c::f()` 落到 `a.c::f`。
#[test]
fn super_glob_brings_sibling_module() {
    let files: &[(&str, &str)] = &[
        ("main", "mod a;\nfn main() -> int { a::f() }\n"),
        (
            "a",
            "mod b;\nmod c { pub fn four() -> int { 4 } }\npub fn f() -> int { b::g() }\n",
        ),
        ("a.b", "use super::*;\npub fn g() -> int { c::four() }\n"),
    ];
    assert_eq!(run_int(files), 4);
}

/// `use self::*;` 合法：它只填空，不和自己已有的名字打架。
#[test]
fn self_glob_is_accepted_and_does_not_shadow() {
    let src = "\
mod a {
    use self::*;
    pub fn f() -> int { 6 }
}
fn main() -> int { a::f() }
";
    assert_eq!(run_int(&main_only(src)), 6);
}

/// 通配只向祖先看；`use a::*;` 仍然被拒。
#[test]
fn glob_on_plain_module_is_rejected() {
    let g = graph_of(
        "main",
        &[("main", "mod a;\nuse a::*;\nfn main() -> int { 0 }\n"), ("a", "pub fn f() -> int { 1 }\n")],
    );
    assert!(
        errors(&g).iter().any(|e| e.contains("only `use self::*")),
        "{:?}",
        errors(&g)
    );
}

/// 子模块裸名就能调父模块的私有函数（`pub` 只管跨出去，不管往里）。
#[test]
fn child_calls_parent_private_fn_by_bare_name() {
    let files: &[(&str, &str)] = &[
        ("main", "mod a;\nfn main() -> int { a::f() }\n"),
        ("a", "mod b;\nfn helper() -> int { 7 }\npub fn f() -> int { b::g() }\n"),
        ("a.b", "pub fn g() -> int { helper() }\n"),
    ];
    assert_eq!(run_int(files), 7);
}

/// 子模块能走 `super::` 到父模块的**兄弟**子模块（`a.b` → `a.c`）。
#[test]
fn child_sees_parent_sibling_module() {
    let files: &[(&str, &str)] = &[
        ("main", "mod a;\nfn main() -> int { a::f() }\n"),
        (
            "a",
            "mod b;\nmod c { pub fn four() -> int { 4 } }\npub fn f() -> int { b::g() }\n",
        ),
        ("a.b", "pub fn g() -> int { super::c::four() }\n"),
    ];
    assert_eq!(run_int(files), 4);
}

/// `mod b`（没有 `pub`）对外不可见：`use a::b;` 报"是私有的"，不是"没有"。
#[test]
fn private_mod_is_not_reachable_from_outside() {
    let files: &[(&str, &str)] = &[
        ("main", "mod a;\nuse a::b;\nfn main() -> int { 0 }\n"),
        ("a", "mod b;\npub fn f() -> int { 1 }\n"),
        ("a.b", "pub fn g() -> int { 2 }\n"),
    ];
    let g = graph_of("main", files);
    let errs = errors(&g);
    assert!(
        errs.iter().any(|e| e.contains("is private")),
        "{errs:?}"
    );
}

/// 改成 `pub mod b;` 之后同一段代码通过。
#[test]
fn pub_mod_is_reachable_from_outside() {
    let files: &[(&str, &str)] = &[
        ("main", "mod a;\nuse a::b;\nfn main() -> int { b::g() }\n"),
        ("a", "pub mod b;\npub fn f() -> int { 1 }\n"),
        ("a.b", "pub fn g() -> int { 2 }\n"),
    ];
    assert_eq!(run_int(files), 2);
}

/// `pub mod` 是逐段生效的：中间那段私有，后面再 `pub` 也过不去。
#[test]
fn pub_mod_needs_every_segment_public() {
    let files: &[(&str, &str)] = &[
        ("main", "mod a;\nuse a::b::c;\nfn main() -> int { 0 }\n"),
        ("a", "mod b;\npub fn f() -> int { 1 }\n"),
        ("a.b", "pub mod c;\n"),
        ("a.b.c", "pub fn g() -> int { 3 }\n"),
    ];
    let errs = errors(&graph_of("main", files));
    assert!(
        errs.iter().any(|e| e.contains("is private")),
        "{errs:?}"
    );
}
