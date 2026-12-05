# Rua：模块加载与 AOT 的一致性边界

- 日期：2026-12-05
- 适用范围：模块图（`rua-analysis/src/graph.rs`）、标准库注入（`rua/src/std_lib.rs`）、CLI（`rua-cli/src/main.rs`）
- 结论：**当前架构里不存在"运行期才发现的 `use`"**，AOT 只要消费同一张 `ModuleGraph` 与同一个 `Unit`，就与解释器逐字节一致。风险不在探测，在旁路。

## 1. 为什么"探测不到"这个担心不成立

`use` 的解析**全部发生在编译期**，一共三步，都在 `load_module_graph_with` 里：

1. `use_module` 把一条 `use` 归约成一个逻辑模块名 —— 取"最长的、真实存在的"前缀（`is_builtin_namespace(&m) || loader.exists(&m)`）。
2. `visit` 按依赖递归加载，`self.loader.load(logical)` 拿到源码文本。
3. `analyze_all` 等依赖齐了再逐模块做语义检查，每个模块的可见符号由 `export_into(依赖, ..)` 拼出来。

关键点：**`StdLoader` 是编译期 loader**。`crates/rua/src/std_lib.rs` 的 `MODULES` 用
`include_str!("../../../std/result.rua")` 把标准库源码编进二进制，`load("std.result")`
返回的是常量字符串。也就是说标准库和用户模块走**同一条**加载路径，没有任何"运行时去磁盘/网络找模块"的环节。

Rua 也没有 `require` / 动态 `import`。`use` 是 item，不是表达式。

### 实测

造两个"标准库"模块互相引用（`std/a.rua` 内部写 `use std::b::B;`）：

```rua
// std/b.rua
pub struct B { n: int }

// std/a.rua
use std::b::B;
pub struct A { b: B }
impl Display for A { fn fmt(self) -> string { "A(" + to_string(self.b.n) + ")" } }

// main.rua
use std::a::A;
use std::b::B;
fn main() { print(A { b: B { n: 7 } }); }
```

输出 `A(7)`。跨模块字段类型、构造、trait 分派全通 —— 说明 `std` 命名空间里的模块
和普通模块没有区别，互相 `use` 在编译期就能闭合。

## 2. 已固化的两条约束（这是"一致"的地基）

### 2.1 `mod` 块内禁止 `use`

诊断原文：「`mod` 内暂不支持 `use`：展平后它没有独立作用域。写在文件顶层，或直接用全限定名」。

这条不只是语法限制，它同时是**依赖收集的保证**：`adjacency` / `visit` / `analyze_all` 都只看
`module.items` 这一层，`mod` 里的东西是"展平"的。如果哪天放开 `mod` 内 `use`，这三处必须
同时递归进 `Mod` 块，否则依赖图会漏边 —— 那才会出现"编译过了但模块没加载"。

### 2.2 `check` 与 `run` 共用 `build()`

`crates/rua-cli/src/main.rs`：

```rust
fn check(..) { let graph = load_module_graph_with(..); report(&graph, ..); build(&inv); }
fn run(..)   { let unit = build(&inv)?; vm.call(&unit, "main::main") }
fn build(..) { let graph = load_module_graph_with(..); Compiler::new(..).compile_graph(&graph) }
```

`build` 是唯一出口，`check` 也走它（注释写着：否则会出现"check 通过、run 报未知函数"）。
只要 AOT 也接在 `build` 之后，两边不可能分叉。

## 3. AOT 的三条硬约束

当前仓库还没有 AOT 后端（`rua` 子命令只有 check / parse / run / disasm / bench）。给将来的后端留三条：

1. **输入只能是 `&ModuleGraph` + `&Unit`，不得自行重新解析或重新 `load`。**
   ADR-028 5b 踩过一次：`Result` 被两处注入，`Ok(1)` 与 `Result::Ok(1)` 拿到两个 `type_id`，
   `match` 的 `IsType` 全部静默落空。AOT 重跑一遍 loader 会原样复现这个事故。
2. **不得引入"单文件直编"旁路。** `Compiler::compile(&Program)`（非 `compile_graph`）没有
   模块图，也就没有 `std.result`、没有跨文件 `use` —— 它只适合测试与内嵌片段。
3. **新增 std 模块时，`MODULES`（`std_lib.rs`）与 `is_builtin_namespace`（`graph.rs`）要一起看。**
   有 `.rua` 源码的模块靠 `loader.exists` 自动识别，不必进白名单；**只有宿主注册函数、
   没有源码**的（如 `std.reflect`）必须出现在白名单里，否则 `use std::reflect` 会被当成
   普通模块去找文件，然后报"模块未找到"。

## 4. 结论

- **一致性风险不在"动态加载"，在"多一条加载路径"。** 只要 AOT 复用 `ModuleGraph` + `Unit`，
  它就是解释器的另一个执行后端，而不是第二个编译器。
- 真正需要盯的改动只有一个方向：任何"让依赖收集看不见某条 `use`"的语法扩展（放开 `mod` 内
  `use`、引入条件编译、宏展开出 `use`）。这三者在实现时必须把依赖边同步喂给 `adjacency`。
- `std` 模块互相 `use` 已经可用（§1 实测），所以把 `Result`、将来的 `Option` / `Iter`
  拆成互相依赖的小模块是安全的 —— 前提是它们的源码都进 `MODULES`。
