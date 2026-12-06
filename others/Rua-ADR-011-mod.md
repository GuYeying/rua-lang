# ADR-011：`mod` 内联命名空间

- 状态：⚠️ 已被 [ADR-078](Rua-ADR-078-模块系统正规化.md) 取代 —— `mod` 现在是真模块节点，
  `mod a;` / `mod` 内 `use` / `mod` 内 `pub` 三条禁令全部取消，文末"等文件内可见性成为
  真实痛点再做"那件事已经做了
- 日期：2026-12-04
- 影响面：`rua-syntax`（lexer、parser）、`rua-compile`（`FnIndex`、`Types`）、`rua-analysis`（`is_known_type`）

## 背景

现有模块系统是"文件即模块"：目录下有 `math.rua`，`math` 就自动可用，不需要任何声明。
同一个文件内部没有分组手段，几个只在本文件用的小工具函数只能平铺在顶层，名字容易撞。

Rust 有两层 `mod`：

1. `mod foo { ... }` —— 内联命名空间；
2. `mod foo;` —— 声明"去 foo.rs 找"。

## 决定

**只做第 1 种，明确拒绝第 2 种。**

`mod a { ... }` 在 parser 层展开成名字前缀，不进入 AST 模型：

```rua
mod math {
    pub fn add(a: int, b: int) -> int { a + b }
    fn helper(x: int) -> int { x * 2 }
    pub fn twice(x: int) -> int { helper(x) }
}
```

等价于

```rua
pub fn math::add(a: int, b: int) -> int { a + b }
fn math::helper(x: int) -> int { x * 2 }
pub fn math::twice(x: int) -> int { math::helper(x) }
```

### 为什么展平而不是新增 `Item::Mod`

`Function.name` 本来就是 `"模块::函数"` 字符串，模块信息从不进指令 ——
`Call.aux` 存的是扁平函数数组的下标。既然名字前缀已经是一等公民，
展平后 analysis / emit / VM **一行都不用改**。

代价写在下面"已知偏差"里。

### 展开规则

| 项 | 处理 |
| --- | --- |
| `fn` / `struct` / `enum` / `trait` | 名字加 `a::` 前缀 |
| `impl` 的 target | 若指向**本层定义**的类型，一起加前缀 |
| `pub` | `mod_pub && item_pub`，父级私有则子级 `pub` 出不去（与 Rust 一致） |
| 嵌套 `mod` | 递归展开，`a::b::f` |
| `use` | **报错**，见下 |

### 为什么 `mod a;` 不做

Rua 的模块由文件系统决定。加入声明式 `mod a;` 会让"文件存在但没声明"变成一种
新的失效方式，而且时序上是"先找声明，再找文件"——等于把已有的自动发现推翻。

Rust 需要 `mod foo;` 是因为它没有目录扫描，编译器必须从一个 crate root 按声明走。
**那行声明是给"无自动发现"付的税，Rua 已经交了自动发现，不必再交一次。**

### 为什么 `mod` 内禁止 `use`

展平后 `use` 没有独立作用域：`mod a { use b::c; }` 里的 `c` 会泄漏到外层，
而外层的 `c` 又会污染 `a`。两者都错，所以 v1 直接报错并给出替代写法：

```
`mod` 内暂不支持 `use`：展平后它没有独立作用域。
写在文件顶层，或直接用全限定名 `a::f()` 调用
```

### 名字解析的配套改动

展平后 `math::add` 注册进名字表，但 `mod` 内部写 `add(...)` 只有裸名。
两处 `resolve` 加了**末段唯一回退**：

- `FnIndex::resolve`（函数调用）
- `Types::by_name` 之外，`types::build` 的索引额外登记末段名

唯一匹配才命中，两个候选视为歧义返回未找到 —— 此时该写全限定名。

## 已知偏差

**`mod` 内的私有项，同文件其他位置仍能调用。**

原因：展平后"谁在哪个 `mod` 里"这个信息没了，可见性检查需要作用域，
而 Rua 的可见性只在**跨文件**层面实现（`external.private`）。

影响有限：一个文件本身就是一个模块，`mod` 只是文件内的命名分组。
如果一个文件内的私有函数被另一处调用，那本来就是同一作者、同一屏代码。

要真正隔离，得保留 `Item::Mod` 并让 analysis 带着作用域栈走 —— 那是另一个量级的改动，
等"文件内可见性"成为真实痛点再做。

## 测试

`crates/rua/tests/e2e.rs`：（⚠️ 下表中后两条的"禁令"已由 ADR-078 取消）

- `mod_groups_functions_and_allows_inner_calls`
- `mod_holds_struct_and_impl`
- `mod_nests`
- ~~`mod_decl_without_body_is_rejected`~~ → 现在是 `mod a;`，加载 `a.rua`（`mod_decl_loads_the_file`）
- ~~`use_inside_mod_is_rejected`~~ → `mod` 内 `use` 合法，作用域是模块自身（见 `modules.rs`）
