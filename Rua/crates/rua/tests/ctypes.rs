//! `std.ctypes` 的运行期（ADR-070）：load 一张库、拿符号、按签名调。
//!
//! 守四件事：
//!
//! 1. **真的跳进机器码**：`abs(-7)` 是 7，`strlen("hello")` 是 5 —— 这两条
//!    能同时过，说明整数与 `cstring` 两种封送都对。
//! 2. **越界在调之前就报**：`c_int` 位置递 `3e9` 不能静默截断。
//! 3. **错的地方报得出来**：符号不在库里、签名写歪、句柄是编的。
//! 4. **`c_function` 值不能跨线程**：`Wire` 明确拒绝（ADR-065）。
//!
//! 库名按平台选：Windows 用 `msvcrt.dll`，其他平台用 `libc.so.6` / 各自的
//! libc。测试只依赖 `abs` / `strlen` 这种哪都有、签名稳定的函数。

#![cfg(feature = "ctypes")]

use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::{Compiler, Vm};

fn unit_of(src: &str) -> Arc<rua::Unit> {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let errors: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    assert!(errors.is_empty(), "分析阶段就错了：{errors:?}");
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    cc.compile_graph(&graph).expect("编译失败")
}

fn run(src: &str) -> Result<Vec<String>, String> {
    let unit = unit_of(src);
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let buf = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&buf);
    vm.set_output(move |s| sink.lock().unwrap().push(s.to_string()));
    let idx = Vm::find(&unit, "main::main").expect("找不到入口");
    match vm.run(&unit, idx, Vec::new()) {
        Ok(_) => Ok(buf.lock().unwrap().clone()),
        Err(e) => Err(e.message),
    }
}

/// 这个平台上 `abs` / `strlen` 在哪张库里。
fn libc_name() -> &'static str {
    if cfg!(windows) {
        "msvcrt.dll"
    } else if cfg!(target_os = "macos") {
        "libSystem.B.dylib"
    } else {
        "libc.so.6"
    }
}

#[test]
fn calls_into_the_c_runtime() {
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let abs: c_function(c_int) -> c_int = ctypes::symbol(h, "abs", "i32(i32)");
    print(abs(-7));
    print(abs(7));
    let strlen: c_function(c_string) -> c_size_t = ctypes::symbol(h, "strlen", "size_t(cstring)");
    print(strlen("hello"));
    print(strlen(""));
    return;
}}
"#,
        lib = libc_name()
    );
    let out = run(&src).expect("调用失败");
    assert_eq!(out, vec!["7", "7", "5", "0"], "封送不对：{out:?}");
}

#[test]
fn a_missing_library_gives_none() {
    let src = r#"
use std::ctypes;

fn main() {
    print(ctypes::load("no_such_library_rua_xyz.dll") == None);
    return;
}
"#;
    let out = run(src).expect("`load` 不该抛");
    assert_eq!(out, vec!["true"]);
}

#[test]
fn a_missing_symbol_says_so() {
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let f = ctypes::symbol(h, "no_such_symbol_rua_xyz", "void()");
    return;
}}
"#,
        lib = libc_name()
    );
    let e = run(&src).expect_err("符号不在库里要报");
    assert!(e.contains("no_such_symbol_rua_xyz"), "{e}");
}

#[test]
fn a_bad_signature_is_rejected_before_any_call() {
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let f = ctypes::symbol(h, "abs", "i32(i32");
    return;
}}
"#,
        lib = libc_name()
    );
    let e = run(&src).expect_err("签名写歪要报");
    assert!(e.contains("括号不配对") || e.contains("签名"), "{e}");
}

#[test]
fn an_out_of_range_c_int_is_caught_before_the_call() {
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let abs: c_function(c_int) -> c_int = ctypes::symbol(h, "abs", "i32(i32)");
    print(abs(-7));
    print(abs(3000000000));
    return;
}}
"#,
        lib = libc_name()
    );
    let e = run(&src).expect_err("3e9 装不进 c_int，不能静默截断");
    assert!(e.contains("越界"), "{e}");
}

#[test]
fn a_c_function_cannot_cross_threads() {
    // 直接对 `Value::CFunc` 走 `to_wire`：这是"扔给池线程"的唯一通路（ADR-065）。
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let abs: c_function(c_int) -> c_int = ctypes::symbol(h, "abs", "i32(i32)");
    return;
}}
"#,
        lib = libc_name()
    );
    let unit = unit_of(&src);
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let idx = Vm::find(&unit, "main::main").expect("找不到入口");
    vm.run(&unit, idx, Vec::new()).expect("跑 main 失败");
    // 随便造一个句柄，让 `main` 里的 `abs` 留在堆上不好拿；改用一个直接的值：
    let f = rua::Value::CFunc(rua::core::CFuncRef(0));
    let e = vm.to_wire(&f).expect_err("C 指针不该过 `Wire`");
    assert!(e.message.contains("c_function"), "{}", e.message);
}

// ── 静态侧：注释管的那一半 ────────────────────────────────────────

fn diagnostics(src: &str) -> Vec<String> {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    rua::load_module_graph_with("main", &loader, &ext)
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect()
}

#[test]
fn the_annotation_checks_the_call_site() {
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let abs: c_function(c_int) -> c_int = ctypes::symbol(h, "abs", "i32(i32)");
    abs(1, 2);
    abs("x");
    let g: function = abs;
    return;
}}
"#,
        lib = libc_name()
    );
    let d = diagnostics(&src);
    assert!(d.iter().any(|m| m.contains("需要 1 个参数")), "{d:?}");
    assert!(d.iter().any(|m| m.contains("参数类型不匹配")), "{d:?}");
    assert!(d.iter().any(|m| m.contains("c_function(int) -> int")), "{d:?}");
}

// ── 字节缓冲（ADR-071）──────────────────────────────────────────

#[test]
fn c_writes_into_a_buffer() {
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;

    let buf: bytes = ctypes::buffer(64);
    print(buf.len());                       // 64
    print(buf.write(0, "hello"));           // 5，缓冲初始全 0，所以后面自带 NUL
    print(buf.read(0, 64));                 // hello（读到第一个 0 为止）
    print(buf.get(5));                      // 0

    let memset: c_function(c_ptr, c_int, c_size_t) -> c_ptr
        = ctypes::symbol(h, "memset", "ptr(ptr,i32,size_t)");
    // `c_ptr` 不是"随便一块缓冲"（ADR-074）：指针要从 `at` 拿，它有边界、
    // 也能让 GC 认出来这块内存还有人用。
    memset(buf.at(0), 65, 8);
    print(buf.read(0, 8));                  // AAAAAAAA

    let strlen: c_function(c_string) -> c_size_t
        = ctypes::symbol(h, "strlen", "size_t(cstring)");
    print(strlen(buf));                     // 8：C 看见的是同一块内存

    buf.set(0, 66);
    print(buf.get(0));                      // 66
    print(buf.read(0, 2));                  // BA
    print(buf);                             // <bytes 64>
    return;
}}
"#,
        lib = libc_name()
    );
    let out = run(&src).expect("缓冲调用失败");
    assert_eq!(
        out,
        vec![
            "64", "5", "hello", "0", "AAAAAAAA", "8", "66", "BA", "<bytes 64>"
        ],
        "{out:?}"
    );
}

#[test]
fn an_out_of_range_write_is_caught() {
    let src = r#"
use std::ctypes;

fn main() {
    let b = ctypes::buffer(4);
    b.write(2, "abc");
    return;
}
"#;
    let e = run(src).expect_err("写到缓冲外面要报");
    assert!(e.contains("越界") && e.contains("长度 4"), "{e}");
}

#[test]
fn a_one_byte_set_takes_a_byte() {
    let src = r#"
use std::ctypes;

fn main() {
    let b = ctypes::buffer(4);
    b.set(0, 300);
    return;
}
"#;
    let e = run(src).expect_err("300 不是一个字节");
    assert!(e.contains("0..=255"), "{e}");
}

#[test]
fn a_buffer_is_not_a_string() {
    // 隐式转换一律不做：要当文本看得自己 `read`。
    let d = diagnostics(
        r#"
use std::ctypes;

fn main() {
    let b = ctypes::buffer(8);
    let s: string = b;
    return;
}
"#,
    );
    assert!(
        d.iter()
            .any(|m| m.contains("期望 string，实际 bytes")),
        "{d:?}"
    );
}

#[test]
fn a_buffer_cannot_cross_threads() {
    let mut vm = Vm::new();
    let v = vm.host_bytes(vec![0u8; 8]);
    let e = vm.to_wire(&v).expect_err("缓冲是一块内存，不该过 `Wire`");
    assert!(e.message.contains("bytes"), "{}", e.message);
}

#[test]
fn a_dropped_buffer_is_collected() {
    // GC 的根只有 VM 自己的寄存器栈（Rust 侧一个 `Value` 局部量**不是**根），
    // 所以这条只能从脚本侧造：函数里分配的缓冲随帧一起消失，下一轮扫描就该收掉。
    let src = r#"
use std::ctypes;

fn churn(n: int) {
    let b = ctypes::buffer(n);
    b.write(0, "x");
    return;
}

fn main() {
    let i = 0;
    while i < 50 {
        churn(32);
        i = i + 1;
    }
    return;
}
"#;
    let unit = unit_of(src);
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let idx = Vm::find(&unit, "main::main").expect("找不到入口");
    vm.run(&unit, idx, Vec::new()).expect("跑 main 失败");
    vm.collect();
    // 留一个是可以解释的：栈上"已死帧留下的槽"保守地算作根（ADR-067 的 GC
    // 说明）。留着 50 个就说明 `bytes` 根本没被扫。
    let live = vm.bytes_live();
    assert!(live <= 1, "50 轮之后只剩死槽，实际还活着 {live} 个");
}

// ── 结构体布局（ADR-072）──────────────────────────────────────
//
// 布局算得对不对，最硬的证据是"跟 C 自己的对齐规则对得上"：这里让 C 直接写进
// 缓冲（`memset` / `strcpy`），再按布局读回来。骨架尺寸与 Rust 的 `#[repr(C)]`
// 逐条对过的版本在 `rua-vm/src/layout.rs` 的单测里。

#[test]
fn a_layout_describes_the_c_struct() {
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;

    ctypes::layout("Inner", ["u:u8", "w:i32"]);
    let Inner = ctypes::layout("Inner", ["u:u8", "w:i32"]);   // 同名同形状：复用
    let Outer = ctypes::layout("Outer", ["i:Inner", "tag:c[8]", "pts:i32[3]", "z:f64"]);

    print(Outer);                       // <layout Outer 40>
    print(Outer.size());                // 40
    print(Outer.align());               // 8
    print(Outer.offset("tag"));         // 8
    print(Outer.offset("pts[2]"));      // 24
    print(Outer.fields());

    let o = Outer.new();
    Outer.set(o, "i.u", 7);
    Outer.set(o, "i.w", -2);
    Outer.set(o, "pts[2]", 5);
    Outer.set(o, "z", 1.5);
    print(Outer.get(o, "i.u"));
    print(Outer.get(o, "i.w"));
    print(Outer.get(o, "pts[2]"));
    print(Outer.get(o, "z"));
    print(Outer.get(o, "tag") == "");

    let strcpy: c_function(c_ptr, c_string) -> c_ptr
        = ctypes::symbol(h, "strcpy", "ptr(ptr,cstring)");
    strcpy(o.at(Outer.offset("tag")), "hi");
    print(Outer.get(o, "tag"));

    let memset: c_function(c_ptr, c_int, c_size_t) -> c_ptr
        = ctypes::symbol(h, "memset", "ptr(ptr,i32,size_t)");
    memset(o.at(0), 65, 4);
    print(Outer.get(o, "i.u"));         // 65：C 写进来，布局读出来
    print(Outer.get(o, "i.w"));         // -2：只动了前 4 个字节
    return;
}}
"#,
        lib = libc_name()
    );
    let out = run(&src).expect("布局跑失败");
    assert_eq!(
        out,
        vec![
            "<layout Outer 40>",
            "40",
            "8",
            "8",
            "24",
            r#"["i", "tag", "pts", "z"]"#,
            "7",
            "-2",
            "5",
            "1.5",
            "true",
            "hi",
            "65",
            "-2",
        ],
        "{out:?}"
    );
}

#[test]
fn a_layout_write_is_range_checked() {
    let src = r#"
use std::ctypes;

fn main() {
    let L = ctypes::layout("Small", ["a:u8", "b:i16"]);
    let p = L.new();
    L.set(p, "a", 300);
    return;
}
"#;
    let e = run(src).expect_err("300 装不进 u8");
    assert!(e.contains("u8") && e.contains("装不下"), "{e}");
}

#[test]
fn a_layout_path_says_what_is_wrong() {
    let src = r#"
use std::ctypes;

fn main() {
    let L = ctypes::layout("Three", ["pts:i32[3]", "n:u32"]);
    let p = L.new();
    print(L.get(p, "pts[3]"));
    return;
}
"#;
    let e = run(src).expect_err("下标 3 越界");
    assert!(e.contains("只有 3 个元素"), "{e}");

    let e = run(r#"
use std::ctypes;

fn main() {
    let L = ctypes::layout("Three2", ["n:u32"]);
    let p = L.new();
    print(L.get(p, "nope"));
    return;
}
"#)
    .expect_err("字段名写错要报");
    assert!(e.contains("没有字段") && e.contains("n"), "{e}");

    let e = run(r#"
use std::ctypes;

fn main() {
    let L = ctypes::layout("Three3", ["z:f64"]);
    let small = ctypes::buffer(4);
    print(L.get(small, "z"));
    return;
}
"#)
    .expect_err("缓冲比字段小要报");
    assert!(e.contains("缓冲越界"), "{e}");
}

#[test]
fn a_layout_is_not_a_buffer() {
    let d = diagnostics(
        r#"
use std::ctypes;

fn main() {
    let L = ctypes::layout("P1", ["x:i32"]);
    let s: string = L;
    let p = L.new();
    L.get(p, 1);
    L.size(1);
    return;
}
"#,
    );
    assert!(d.iter().any(|m| m.contains("期望 string，实际 layout")), "{d:?}");
    assert!(d.iter().any(|m| m.contains("参数类型不匹配")), "{d:?}");
    assert!(d.iter().any(|m| m.contains("需要 0 个参数")), "{d:?}");
}

#[test]
fn a_layout_name_must_keep_its_shape() {
    let src = r#"
use std::ctypes;

fn main() {
    ctypes::layout("Dup", ["x:i32"]);
    ctypes::layout("Dup", ["x:i64"]);
    return;
}
"#;
    let e = run(src).expect_err("同名不同形状要报");
    assert!(e.contains("已经定义过"), "{e}");
}
// ── 指针：一个类型、两个拼写（ADR-074）──────────────────────────────

#[test]
fn c_string_is_a_position_not_a_type() {
    // `c_string` 没有值：不能 `as`。
    let e = diagnostics("use std::ctypes;\nfn main() {\n    let s = \"x\" as c_string;\n}\n");
    assert!(e.iter().any(|m| m.contains("没有意义")), "{e:?}");

    // 也不能做字段：一个字段只有一种 kind，它却收三种值。
    let e = diagnostics("use std::ctypes;\nstruct S {\n    s: c_string,\n}\nfn main() {}\n");
    assert!(e.iter().any(|m| m.contains("GC 会扫错堆")), "{e:?}");

    // `c_ptr` 相反：它是值，能 `as`，能进字段。
    let e = diagnostics("use std::ctypes;\nstruct S {\n    p: c_ptr,\n}\nfn main() {}\n");
    assert!(e.is_empty(), "{e:?}");
}

#[test]
fn a_pointer_is_not_a_number() {
    // `bytes` 不是指针：要显式 `at`，指针永远连着"哪块内存、偏移多少"。
    let e = diagnostics(
        "use std::ctypes;\nfn main() {\n    let b = ctypes::buffer(8);\n    let p = b as c_ptr;\n}\n",
    );
    assert!(e.iter().any(|m| m.contains("`as` 一定失败")), "{e:?}");

    // 反过来也不行：地址不外泄成整数，否则算术和截断都会回来。
    let e = diagnostics(
        "use std::ctypes;\nfn main() {\n    let b = ctypes::buffer(8);\n    let n = b.at(0) as int;\n}\n",
    );
    assert!(e.iter().any(|m| m.contains("`as` 一定失败")), "{e:?}");
}

#[test]
fn a_known_data_pointer_is_not_code() {
    // 静态就知道是数据指针：`as c_function(...)` 是恒假断言，编译期就拒。
    let e = diagnostics(
        "use std::ctypes;\nfn main() {\n    let b = ctypes::buffer(8);\n    let p = b.at(2) as c_function(c_int) -> c_int;\n}\n",
    );
    assert!(e.iter().any(|m| m.contains("`as` 一定失败")), "{e:?}");
}

#[test]
fn any_narrows_to_pointer_but_not_to_code() {
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    // 代码指针也是指针：`as c_ptr` 通过。
    let f = ctypes::symbol(h, "abs", "i32(i32)");
    print(f as c_ptr);
    // 数据指针也是指针（经 `any` 走运行期判定，因为静态上它就是 c_ptr）。
    let b = ctypes::buffer(8);
    let q: any = b.at(2);
    print(q as c_ptr);
    // 但它没有可跳的代码：`as c_function(...)` 运行期必假。
    print(q as c_function(c_int) -> c_int);
    return;
}}
"#,
        lib = libc_name()
    );
    let e = run(&src).expect_err("数据指针不可能按 ABI 调");
    assert!(e.contains("不是 c_function"), "{e}");
}

#[test]
fn c_function_is_its_own_type_not_function() {
    // 静态已知时 `as` 必失败：`compatible` 说这两者互不相容。
    let e = diagnostics(
        "use std::ctypes;\nfn main() {\n    let g: c_function(c_int) -> c_int = ctypes::symbol(0, \"abs\", \"i32(i32)\");\n    let x = g as function;\n}\n",
    );
    assert!(e.iter().any(|m| m.contains("`as` 一定失败")), "{e:?}");

    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let f = ctypes::symbol(h, "abs", "i32(i32)");
    // `any` 断言成 `c_function(...)`：唯一的合法路径
    let g = f as c_function(c_int) -> c_int;
    print(g(-7));
    // `any` 断言成 `function`：运行期必假（CFunc 的 kind 是 12，不是 9）
    let x = f as function;
    return;
}}
"#,
        lib = libc_name()
    );
    let e = run(&src).expect_err("C 函数不是 function");
    assert!(e.contains("不是 function"), "{e}");
}
#[test]
fn a_pointer_keeps_its_buffer_alive() {
    // 缓冲只被"结构体里那个指针"持有。它能活过 GC，说明 `Kind::CPtr` 真的
    // 被扫 —— 否则 `let p = b.at(0)` 之后 `b` 一消失，指针立刻悬垂。
    let src = r#"
use std::ctypes;

struct Holder {
    p: c_ptr,
}

fn make() -> Holder {
    let b = ctypes::buffer(8);
    b.write(0, "hi");
    return Holder { p: b.at(0) };
}

fn main() {
    let h: Holder = make();
    return;
}
"#;
    let unit = unit_of(src);
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let idx = Vm::find(&unit, "main::main").expect("找不到入口");
    vm.run(&unit, idx, Vec::new()).expect("跑 main 失败");
    vm.collect();
    assert!(vm.bytes_live() >= 1, "指针没把缓冲标住");
}
#[test]
fn a_code_pointer_can_be_passed_as_a_pointer() {
    // A 库要回调、B 库给实现：Rua 只把地址从一张表搬到参数位，执行流全程在 C。
    // 这里 `qsort` 会真的跳进 `strcmp` —— 两个指针数组元素换了位，说明 C 侧
    // 拿到的是可调用的地址，而不是一个"看起来像指针"的数字。
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let qsort: c_function(c_ptr, c_size_t, c_size_t, c_ptr) -> c_void
        = ctypes::symbol(h, "qsort", "void(ptr,size_t,size_t,ptr)");
    let strcmp: c_function(c_string, c_string) -> c_int
        = ctypes::symbol(h, "strcmp", "i32(cstring,cstring)");

    let s = ctypes::buffer(4);
    s.write(0, "ba");
    // 元素就是单个字节：`cmp` 收到的正是 `char*`，`strcmp` 用在 qsort 上只有
    // 这个形状是对的（拿指针数组去配 `strcmp` 比的是指针自己的字节 —— 经典坑）。
    qsort(s.at(0), 2, 1, strcmp);
    print(s.read(0, 2));
    return;
}}
"#,
        lib = libc_name()
    );
    let out = run(&src).expect("函数指针封送失败");
    assert!(out.iter().any(|l| l.contains("ab")), "{out:?}");
}

#[test]
fn a_function_shape_must_match_at_a_typed_position() {
    // 参数个数不同就是真错：`c_function(...)` 位置按位置比形状（ADR-075）。
    let e = diagnostics(&format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let two: c_function(c_ptr, c_size_t, c_size_t, c_function(c_ptr, c_ptr) -> c_int) -> c_void
        = ctypes::symbol(h, "qsort", "void(ptr,size_t,size_t,ptr)");
    let one: c_function(c_string) -> c_int = ctypes::symbol(h, "strlen", "size_t(cstring)");
    let b = ctypes::buffer(8);
    two(b.at(0), 0, 8, one);
}}
"#,
        lib = libc_name()
    ));
    assert!(e.iter().any(|m| m.contains("参数类型不匹配")), "{e:?}");
}
#[test]
fn a_layout_field_can_hold_a_pointer() {
    // 链表节点、回调表都靠这一条：`ptr` 字段收 `c_ptr`，宿主层把（缓冲, 偏移）
    // 算成地址再写（ADR-075）。
    let src = r#"
use std::ctypes;

fn main() {
    let Node = ctypes::layout("PtrNode", ["next:ptr", "v:i32"]);
    let n = Node.new();
    let b = ctypes::buffer(4);
    Node.set(n, "next", b.at(0));
    Node.set(n, "v", 7);
    print(Node.get(n, "next") != 0);
    print(Node.get(n, "v"));
    return;
}
"#;
    let out = run(src).expect("指针字段写入失败");
    assert!(out.iter().any(|l| l.contains("true")), "{out:?}");
    assert!(out.iter().any(|l| l.contains("7")), "{out:?}");
}
#[test]
fn a_pointer_from_c_can_be_passed_back() {
    // fopen → fputs → fclose：句柄从 C 来、回到 C 去，执行流全程在 C 里。
    // 这是 ADR-076 的全部意义 —— 之前 `fopen` 的返回值只能退成 `int`，
    // 而 `int` 进不了指针位置。
    let path = std::env::temp_dir().join("rua_fopen_test.txt");
    let _ = std::fs::remove_file(&path);
    let p = path.to_string_lossy().replace('\\', "/");
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let fopen: c_function(c_string, c_string) -> c_ptr
        = ctypes::symbol(h, "fopen", "ptr(cstring,cstring)");
    let fputs: c_function(c_string, c_ptr) -> c_int
        = ctypes::symbol(h, "fputs", "i32(cstring,ptr)");
    let fclose: c_function(c_ptr) -> c_int
        = ctypes::symbol(h, "fclose", "i32(ptr)");
    let f = fopen("{p}", "w");
    print(f);
    print(f as c_ptr);
    fputs("hello", f);
    print(fclose(f));
    return;
}}
"#,
        lib = libc_name(),
        p = p
    );
    let out = run(&src).expect("fopen 链路失败");
    assert!(out.iter().any(|l| l.contains("<c_ptr 0x")), "{out:?}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap_or_default().trim(),
        "hello"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn an_external_pointer_is_not_a_number() {
    // 外部地址也不能反悔成整数：那正是 ADR-074 关掉的口子。
    let e = diagnostics(&format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let getenv: c_function(c_string) -> c_ptr = ctypes::symbol(h, "getenv", "ptr(cstring)");
    let p = getenv("PATH");
    let n = p as int;
}}
"#,
        lib = libc_name()
    ));
    assert!(e.iter().any(|m| m.contains("`as` 一定失败")), "{e:?}");
}

#[test]
fn an_external_pointer_survives_a_gc() {
    // 外部地址不是我们的堆：GC 扫到它既不能标（没有 `GcRef`）、也不该崩。
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let getenv: c_function(c_string) -> c_ptr = ctypes::symbol(h, "getenv", "ptr(cstring)");
    let p = getenv("PATH");
    let i = 0;
    while i < 200 {{
        let junk = ctypes::buffer(32);
        i = i + 1;
    }}
    print(p as c_ptr);
    return;
}}
"#,
        lib = libc_name()
    );
    let out = run(&src).expect("外部指针过 GC 失败");
    assert!(out.iter().any(|l| l.contains("<c_ptr 0x")), "{out:?}");
}