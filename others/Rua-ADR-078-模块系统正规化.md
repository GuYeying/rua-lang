# ADR-078：模块系统正规化 —— `mod` 与文件模块合一

- 状态：已落地
- 日期：2026-12-07
- 影响面：`rua-syntax`（`Item::Mod`、`mod a;`）、`rua-analysis`（模块树、`use` 寻址、可见性）、
  `rua-compile`（全限定名基准）、`rua-core`（加载路径规则）
- 取代：[ADR-011](Rua-ADR-011-mod.md)（`mod` 内联命名空间 / 展平实现）

## 背景

ADR-011 把 `mod a { ... }` 在 parser 层展平成名字前缀 `a::`，并留下三条禁令：
`mod a;` 不支持、`mod` 内不支持 `use`、`mod` 内不支持 `pub`。理由是"展平后没有独立作用域"。

展平省了当时的改动，但它让 `mod` 变成了**纯文本宏**而不是模块。三条代价都能实测复现：

```
mod geo {
    use std::math;                 // 报错：mod 内暂不支持 use
    pub fn dist(...) { math::sqrt(x) }   // 报错：内联 mod 不支持 pub
}
```

```
// a.rua
pub fn f() -> int { 1 }
mod a { pub fn g() -> int { 2 } }    // 与 a.rua 同名，可以共存
// other.rua
use main; main::a::g()               // 解析不到 g：g 实际叫 main::a::g
```

第三行是关键证据：文件 `a.rua` 的项叫 `a::f`，而同一份源码里写的 `mod a` 的项叫 `main::a::g`。
**"模块"这个词在两种写法下指向两个不同的东西**，一个带独立作用域，一个只是名字的一部分。
用户能看到的差别（能不能 `use`、能不能 `pub`、能不能被别的文件引用）全部由此而来。

结论：这不是"要不要打包"的问题，而是**同一层级的概念被实现成了两套**。

## 决定

### 1. 模块是一个树节点，两种写法产出的东西完全等价

```
ModuleNode {
    path:     "a.b"          // 从 crate 根起的路径，`.` 分段；根为 "main"
    parent:   Option<ModuleId>
    children: Vec<ModuleId>
    src_file: FileId          // 内容来自哪个文件（内联 mod 与父共用）
    span:     Span            // 内联 mod 的 `mod a {` 位置；文件模块为文件起点
    kind:     FromFile | Inline
}
```

- `a.rua` → 节点 `a`
- `main.rua` 里的 `mod a { ... }` → 节点 `a`（**同一个节点名**）
- `a.rua` 里的 `mod b { ... }` → 节点 `a.b`（等价于文件 `a/b.rua`）

（上图是概念草图：实际没有 `children` 与 `FileId`，见「内部表示」。）

`kind` 只影响两件事：内容从哪读（loader 还是父文件的一段 AST）、诊断的文件路径。
其余全部共用：符号收集、`use` 解析、可见性、全限定名、代码生成。

所以 `mod` 内 `use` / `pub` 自动可用 —— 它已经是一个真模块，不需要额外支持。

### 2. 路径寻址

| 写法 | 含义 |
| --- | --- |
| `use a::f;` | 裸首段 = **crate 根**（等价 `crate::a::f`）。保留现状，零迁移成本 |
| `use crate::a::f;` | 显式从 crate 根 |
| `use self::f;` | 当前模块 |
| `use super::f;` | 父模块；`super::super::f` 逐级 |
| `use super::*;` | **本版不做**（需要名字集合并入，与"按路径精确查找"是两套语义） |

`crate` / `super` 作为路径首段是**上下文关键字**（不是保留字）：只有在 `use` / 路径的首段位置才有特殊含义。
`self` 已是关键字，复用它。

为什么 `crate` 指向"根"而不是"包"：现在没有包（workspace 里一个 crate 一份源码树），
`crate` 就是 loader 根。将来有包时，`crate` 变成包根，`super` 语义不变 —— 这条决定不会推翻。

### 3. 根模块的特殊规则（唯一的特例）

`main.rua` 是入口，同时它就是 crate 根模块（`path = "main"`）。
它里面的 `mod a { }` 挂在 **crate 根**下（`a`），而不是 `main.a`。

理由：`main.rua` 坐在 loader 根目录里，它旁边的 `a.rua` 就叫 `a`。
如果入口文件的内联模块叫 `main.a`，那"内联 mod ≡ 同目录文件"这条等价关系在入口处就断了，
而这正是本 ADR 要修的东西。其余模块按正常规则嵌套（`a.rua` 的 `mod b` → `a.b`）。

### 4. 可见性

- `pub` 的项：所有模块可见。
- 无 `pub` 的项：**当前模块 + 它的后代**可见（子能看父的私有，父看不到子的私有）。
- `pub mod a` / 无 `pub` 的 `mod a`：控制"这个子模块本身能不能被外部路径穿过"。
  本版只做"模块节点始终可达，项的可见性按上一条"—— 路径可达性检查留到需要时再加，
  因为现在的模块表是扁平的，做完项的可见性链已经能挡住实质问题。

判定从"两个模块是否相等"改成"沿 `parent` 链上溯"：`def_module` 是 `use` 方自身或它的祖先 → 可见。

### 5. 同名互斥

`mod a { }` 与 `a.rua` 同时存在且都指向 `a`：

- 只 `use a;` 时，两条来源都会注册 `a` → **报错**，指出两处位置，让人删一个。
- 不再有"同名共存、各叫各的"这种状态。

这是 user-visible 变更（现在的行为允许共存），但共存本身没有意义：
两个同名模块不可能同时被 `use a;` 绑定。

## 与 ADR-011 的差异

| | ADR-011（展平） | ADR-078（模块节点） |
| --- | --- | --- |
| `mod a;` | 报错 | 支持，等价于"用 `a.rua` 填这个节点" |
| `mod` 内 `use` | 报错 | 可用，作用域是模块自身 |
| `mod` 内 `pub` | 报错 | 生效 |
| 跨文件引用 `mod` 里的项 | 不可能 | `use a::g;` 正常 |
| 全限定名 | `main::a::g`（寄生父模块） | `a::g`（模块树路径） |
| 同名文件 + 内联 mod | 共存 | 报错 |
| 私有项隔离 | 同文件全可见 | 子可见父、父不可见子 |

## 内部表示

没有引入 `FileId` / `children` 这类新结构 —— 落地比上面那张草图更省：
"一个模块的内容"本来就是一份 AST，多一层文件表只会多一次查表。

- `LoadedModule`（`rua-analysis/src/graph.rs`）在原有字段上加三个：
  `file: String`（诊断用的真实路径）、`inline: bool`（内联还是文件）、
  `parent: Option<usize>`（祖先链；根模块为 `None`）。路径本身仍是字符串
  `logical`（`a.b`），父子关系由 `parent` 表达 —— 名字前缀推不出父子
  （`a/b.rua` 与 `a.rua` 里的 `mod b` 同名不同源），所以不能只靠前缀。
- 一个文件仍只有一份 AST：`mod a { ... }` 的 `items` 在 `expand_inline` 里
  被**搬进**子模块节点，父节点只留一个空壳 `Item::Mod`。一份源码只解析一次。
- 子模块路径推导唯一处：`child_path(parent, name)`。`parent == root` 时给裸名
  （根特例 §3），否则 `{parent}.{name}`。
- `display_path()` 不再由 `logical` 反推：`ModuleLoader` 多了
  `display_path(&self, logical) -> String`，`FsLoader` 给真实磁盘路径，
  `MemoryLoader` 之类的默认实现仍是 `{logical}.rua`。
- `crate` / `self` / `super` 不是在各处解析时各折一遍：parse 之后
  `rua_syntax::paths::absolutize` 把整棵 AST（`use`、表达式、类型、模式）
  一次性折成"从 crate 根起的绝对段"，往后的环节只认绝对路径。
  指向**本模块**的绝对名再折回裸名 —— 本模块的符号按裸名登记。
- `use` 解析是 `probe()`：从 crate 根（或 `self`/`super` 给的基线）逐段走，
  某段命中已注册模块 / loader 文件 / 内建命名空间即认定为模块；整条都不是模块
  时末段当项。旧的"从最长前缀往回退着猜"已删除（猜错会把"模块里没这个项"
  报成"模块不存在"）。`mod.rs` 改名提示保留在"模块未找到"这条诊断上。
- `ModuleGraph.order` 仍是"被依赖的在前"。内联模块让 DFS 的进入顺序不再等于
  拓扑序，所以加载结束后按 `use` 依赖重算一次（`topological_order`）。
- 单模块入口（`analyze_source` / `Compiler::compile`）用
  `ast::flatten_mods` 把 `mod` 展平成名字前缀再看 —— 一个 `Module` 装不下
  多个模块节点，不展平会静默丢代码。**语言语义以模块图为准**，这条兼容视图
  只服务于"手里只有一份源码"的老接口。

## 实施顺序

每个阶段独立成立、能编译、能跑测试。

| 阶段 | 内容 | 语义变化 |
| --- | --- | --- |
| P0 | `LoadedModule.file` / `display_path` 查真实路径 | 无（诊断路径变准） |
| P1 | 模块树字段（`parent` / `children` / `kind`），文件模块填进去 | 无 |
| P2 | `use` 改树查找 + `crate` / `self` / `super` | 新增写法，旧写法不变 |
| P3 | `Item::Mod` 不再展平，产出真模块；`mod a;`；同名报错 | **变**（见上表） |
| P4 | 可见性沿祖先链；`pub` 在 mod 内生效 | **变**（收紧） |
| P5 | 全限定名基准改模块树路径 | **变**（符号名变，需重导出 `.ruab`） |

## 没做的（明确留白，不是遗漏）

- `super::*` / `self::*` 这类"导入整个模块"的花括号形态：需要名字集合并入，
  与现在"按路径精确查找"是两套语义，等有真实需求再加。
- `pub mod` 的**路径可达性**：现在只做项级可见性，模块节点本身始终可穿过。
  挡得住实质问题（私有项拿不到），漏的是"外部能写 `a::b::f` 绕过 `pub mod`"。
- 入口文件名固定为 `main`（`crate` 根）。将来有包时 `crate` 收紧为包根。

## 测试

`crates/rua/tests/modules.rs`（模块图语义，9 条）：

| 测试 | 钉住什么 |
| --- | --- |
| `inline_mod_and_file_mod_share_the_same_name` | 两种写法产出的模块同名同义 |
| `inline_mod_and_file_with_same_name_conflict` | 同名两来源报错 |
| `mod_private_item_is_hidden_from_parent` | 父看不见子的私有项 |
| `use_inside_mod_is_scoped_to_it` | `mod` 内 `use` 只作用于自己 |
| `crate_and_self_paths` | `crate::` 回根、`self::` 指本模块 |
| `super_super_walks_up` | `super::super::` 逐级 |
| `mod_decl_nests_file_paths` | `mod b;` 在 `a.rua` 里 → `a/b.rua` |
| `qualified_name_follows_the_module_tree` | 全限定名 `a::b::deep`（不再是 `a.b::deep`） |
| `mod_decl_missing_file_is_reported` | `mod b;` 缺文件时诊断指名期望文件 |

`crates/rua/tests/e2e.rs` 里 4 条按旧禁令写的测试已改写（`mod_decl_loads_the_file`、
`inline_mod_pub_fn_is_exported`、`inline_mod_pub_mod_compiles`，
删掉 `use_inside_mod_is_scoped_to_it` 的 e2e 版与
`inline_mod_pub_fn_without_pub_is_not_visible`）。

## 代价

- 全限定名变化影响：`Unit.symbols`、`by_module` 键、诊断里的名字、`.ruab` 符号表、热重载缓存键。
  所有这些都是"名字字符串"，形状不变，所以 codegen 一行不用改 —— 只换拼名字的基准。
- `mod` 里的私有项对同文件其他位置不再可见（这是修正，不是回归）。
- 测试要新增约 25 条：`mod` 内 `use` / `pub` / 嵌套 / 同名冲突 / `crate` / `self` / `super` / 诊断路径。

## 推翻条件

- 如果将来引入"跨包依赖"，`crate` 需要区分"本包根"与"依赖包名"，
  届时 `crate::` 语义收紧为包根，本 ADR 的寻址表不变。
- 如果 `super::*` 或路径可达性（`pub mod` 链）成为真实需求，在 P4 之上加一层，
  不需要回退本 ADR。
