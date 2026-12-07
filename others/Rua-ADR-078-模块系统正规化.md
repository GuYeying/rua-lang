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
| `use super::*;` | 父模块的名字（**后补的**，见「补遗」；第一版留白） |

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
  第一版只做项级可见性，**路径可达性在同日的补遗里补齐**（见「补遗 · `pub mod`」），
  判定是逐段生效的：`pub mod c` 挂在私有 `mod b` 下面不可达。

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

## 补遗（同日）：`super::*` 与 `pub mod`

第一版把这两件事留成空白，当天补上（留白不是遗漏，见文末）。

### `use self::*;` / `use super::*;` / `use crate::*;`

通配只向**上**看：`self` / `super`（可叠加，`super::super::*`）/ `crate`。
横向的 `use a::*;` 仍然拒绝 —— 它才是"名字从哪来不可追"；祖先的项本来就在作用域里
（子可见父私有），写出来是把依赖写明。

三件事，一件都不能少：

1. **项**：目标模块的项登记进 `Symbols.imports`（`glob: true`）。分析侧祖先已裸名可见，
   这条主要为 emit 的短名表和"声明依赖"；
2. **子模块名**：目标模块的**直接**子模块绑成别名 —— `use super::*;` 之后 `c::f()`
   要能落到 `a.c::f`（分析走 `expand_module_alias`，emit 走 `aliases`）；
3. **子树**：分析时把目标模块的整棵子树（pub 的）并进本模块的外部表，否则
   `c::four()` 里的 `four` 查不到。

通配是**填空**语义（`Import.glob`）：只补本模块没有的名字，撞上已有声明不报错也不覆盖。
`use self::*;` 因此是"合法的空操作" —— 不加这条，它会把自己每个项都报一遍冲突。

顺带修掉的两处（都是这条规则暴露出来的真 bug）：

- **emit 看不见祖先的裸名**：子模块裸调父模块的**私有**函数，分析通过、编译报
  "未知函数"。`visible` 表补上祖先链。
- **祖先的子树不可见**：`a/b.rua` 写 `super::c::f`（c 是 a 的另一个子模块，没 `pub`）
  解析不到。祖先链现在除了导出祖先自己的项，也导出祖先的兄弟子树（只 pub）。
  这是"子可见父私有"的一半，之前漏了。

### `pub mod`：路径可达性

```
a.rua      mod b;        // 私有
main.rua   use a::b;     // → error: 模块 `a.b` 是私有的（`mod b` 没有 `pub`）
```

判定函数 `module_visible(x, from)`：

- 自己与祖先永远可见（你就住在里面）；
- 否则看声明它的那层 `P`：`P == from` 或 `P` 是 `from` 的祖先 → 可见
  （`mod b` 的私有只在 `a` 的子树内）；
- 否则必须自己带 `pub`，再递归问 `P` 可不可见。

所以 `pub mod c` 挂在私有 `mod b` 下面**不**可达 —— 逐段生效，和 Rust 一致。

落地点两处：

- `ExternalSymbols.modules` 只放**可见**的模块，否则单独记进 `private_modules`。
  `use` 解析因此能说"是私有的"而不是"没有这个名字"（两种错因，改法不同）；
- `export_subtree` 合并依赖的导出面时按 `module_visible` 过滤 —— 私有模块的项根本
  不进外部表，表达式里偷写 `a::b::f` 也调不到。

用 `use` 顺带发现、没人声明过的文件模块算 `pub`：没有声明就没有"私有"的出处。
先被 `use` 加载、父文件里后来才写 `mod a;` 时**认下声明**（补 `parent` / `is_pub`），
不报"定义了两遍"—— 只有两处声明才算真的重复。

## 仍然没做的

- 入口文件名固定为 `main`（`crate` 根）。将来有包时 `crate` 收紧为包根。

## 测试

`crates/rua/tests/modules.rs`（模块图语义，17 条）：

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
| `super_glob_brings_sibling_module` | `use super::*;` 后 `c::four()` 落到 `a.c::four` |
| `self_glob_is_accepted_and_does_not_shadow` | `use self::*;` 不和自己打架 |
| `glob_on_plain_module_is_rejected` | `use a::*;` 仍被拒 |
| `child_calls_parent_private_fn_by_bare_name` | 子模块裸调父私有（emit 的回归） |
| `child_sees_parent_sibling_module` | `super::c::f`（祖先子树可见） |
| `private_mod_is_not_reachable_from_outside` | 私有模块报"是私有的" |
| `pub_mod_is_reachable_from_outside` | `pub mod b;` 放行 |
| `pub_mod_needs_every_segment_public` | `pub mod` 逐段生效 |

`crates/rua/tests/e2e.rs` 里 4 条按旧禁令写的测试已改写（`mod_decl_loads_the_file`、
`inline_mod_pub_fn_is_exported`、`inline_mod_pub_mod_compiles`，
删掉 `use_inside_mod_is_scoped_to_it` 的 e2e 版与
`inline_mod_pub_fn_without_pub_is_not_visible`）。

## 代价

- 全限定名变化影响：`Unit.symbols`、`by_module` 键、诊断里的名字、`.ruab` 符号表、热重载缓存键。
  所有这些都是"名字字符串"，形状不变，所以 codegen 一行不用改 —— 只换拼名字的基准。
- `mod` 里的私有项对同文件其他位置不再可见（这是修正，不是回归）。
- 可见性判定是 O(深度)：每次跨模块引用都要沿 `parent` 链走，模块深度个位数，不值得缓存。
- 测试：`modules.rs` 17 条（含补遗的 8 条）+ e2e 改写 4 条。

## 推翻条件

- 如果将来引入"跨包依赖"，`crate` 需要区分"本包根"与"依赖包名"，
  届时 `crate::` 语义收紧为包根，本 ADR 的寻址表不变。
- 如果要开放 `use a::*;`（横向通配），得先有一套"名字集合"的表示 —— 现在的
  `Import` 是逐名字登记的，横向通配会让"这个名字从哪来"彻底不可追，那才是本 ADR
  拒绝它的理由。
