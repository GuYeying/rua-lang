# ADR-014：类型别名 `type A = B;` 与静态检查补完

- 状态：已实现
- 日期：2026-12-04
- 影响面：`rua-syntax`（`Keyword::Type`、`Item::TypeAlias`、`parse_type_alias`）、`rua-analysis`（`Symbols.aliases`、`KnownTypes`、`TyRef::resolve`、`check_value`、`field_type`）、`rua-compile`（`FnCompiler.aliases`、`Types::build` 的字段分类）

## 背景

两件事撞在同一处。

**一、别名缺位。** `array<array<int>>` 能写了之后，函数签名开始失控：

```rua
fn step(g: array<array<int>>) -> array<array<int>> { ... }
```

Rust 用 `type Cells = Vec<Vec<i32>>;` 解决，Rua 没有对应语法。`use a::b as c` 是**项**的别名，不是类型的。

**二、`Named` 是个混合兜底。** `Ty::from_name` 认不出的名字一律落到 `Ty::Named(name)`，而 `is_dynamic()` 把 `Named` 全算动态、检查一律放行。于是：

```rua
struct Point { x: int, y: int }
struct Plane { a: int }

fn dist(p: Point) -> int { p.x }
dist(Plane { a: 1 })      // 编译通过 —— 运行到 p.x 才炸

fn d2(p: Piont) -> int { p.x }   // 拼错了，同样通过
```

两条都是"类型链一断就放行"的副作用。当初的理由是 `Ty` 这一层没有符号表，判不了 trait 实现；但 `Analysis` 手里有 `Types` / `Symbols` / `impls`，**信息是全的，只是没去查**。`Named` 这个表示本身没问题——名字就是类型的唯一标识。

## 决定一：别名是纯编译期展开

```rua
type Cells = array<array<int>>;
type Row = Cells;
```

语法只有这一种形态：`type Name = Type;`，可选前缀 `pub`。没有泛型参数、没有 `where`、没有新类型。

展开发生在**每个使用点**，不在收集期（收集时被引用的类型可能还没定义）：

- 标注位置：`TyRef::resolve(&TypeRef, &aliases)` 递归展开，深度上限 32
- 链式：`A → B → C → int`，逐层解开
- 环：`type A = B; type B = A;` 在 `check_alias_cycles` 里一次拦下，**只报环上字典序最小的那个名字**（否则 `A ↔ B` 报两条内容相同的错）
- 可空位不随别名走：`type X = int;` 之后写 `X?` 仍可空；`type X = int?;` 会让所有 `X` 可空——两个方向都符合直觉

**运行期零痕迹**：没有新 `type_id`、没有新 descriptor、没有新指令。`as Cells` 的 `type_id` 由展开后的 `array<array<int>>` 给出（`0x107`，数组）。这一条是别名的全部价值所在——它不增加 VM 的工作量。

三个落点都必须展开，漏一个就错：

| 落点 | 漏了会怎样 |
| --- | --- |
| `rua-analysis` 的 `TyRef::resolve` | 静态类型是 `Named("Cells")`，元素类型推不出来 |
| `rua-compile` 的 `FnCompiler.aliases` | `as Cells` 拿到 0 号 type_id，断言成"是第 0 号 struct" |
| `Types::build` 的字段分类 | `type I = int; struct S { x: I }` 里 `x` 被判成 `Object`，GC 白扫 |

## 决定二：`KnownTypes` 显式传进推导

新增一张表回答"这个名字是不是一个真类型"：

```rust
pub struct KnownTypes {
    pub structs: HashSet<String>,   // 末段名
    pub enums: HashSet<String>,
    pub traits: HashSet<String>,
    pub aliases: HashSet<String>,
    pub opaque: HashSet<String>,    // 可能是类型、但本层无法确认身份
}
```

`opaque` 装的是：`use` 引入的一切、外部模块导出的全部名字、prelude。判断它们的真实身份需要完整模块表，那是模块图的活——**一律放行，宁可漏报不假报**（§3.1 第 4 条）。

三个名字例外，永远算数、不需要声明：

- `any` 与空串：用户显式放弃标注（§3.7.1）
- `Result` / `Option`：ADR-007 的内建约定名，值就是普通 dict

检查点（`check_type_ref`）：

- 名字不在 `KnownTypes` → `未定义的类型 \`Piont\``
- `impl X` 里 `X` 不是 trait → `未定义的 trait`
- 容器的名字是关键字（`array` / `dict`），不是符号，只检查实参

只在**标注位置**查：参数、返回、局部变量、`struct` 字段、`as` 目标。推导出来的 `Ty` 不查——那是"我们看到了什么"，不是"用户承诺了什么"。

`Call` 的实参位置**只展开、不复查名字**：声明处已经报过，每个调用点再报一次只是噪音。

## 决定三：`Named` 之间的比较放在 `check_value`

`is_dynamic()` 没有收紧，仍是 `Dynamic | Named`。原因是收紧会连带改变 `expect_bool`、`arithmetic`、`if`/`match` 分支合并等一串判定，风险远大于收益。

正确的做法是在 `check_value` 开头单独处理具名对具名：

```text
got = Named(g), want = Named(w)
├─ 末段相同              → 继续走通用规则
├─ w 是已知 trait        → impl_bound(w, got)：查"实现了没有"
├─ g、w 都是已知 struct  → 报"期望 Point，实际 Plane"
└─ 其余                  → 放行（外部类型 / opaque / 未知）
```

三条静态可查的错因此全部到位：

| 场景 | 以前 | 现在 |
| --- | --- | --- |
| `p: Piont` 拼错 | 放行，运行期才炸 | 分析阶段报错 |
| `Plane` 传给 `Point` | 放行 | 分析阶段报错 |
| `p.xx` 字段不存在 | 静默返回 `Dynamic` | 分析阶段报错 |

`field_type` 同时补了双查（完整名 + 末段 + 末段唯一匹配）。`mod geo { struct Point }` 注册的 key 是 `geo::Point`，源码里写 `Point`——以前查不到就静默放行，现在能查到了。

## 边界与已知偏差

**一、具名比较只比末段。** `game::Player` 与 `Player` 视为同一个（与全仓库既有约定一致）。跨模块同名不同 struct 会被误判相等。真正可靠的比较要 `TypeId`，那是 emit 阶段才有的东西。v1 接受。

**二、`opaque` 里的名字查不出拼错。** `use a::Shpae;` 这种拼错在 `check_use_exists` 里报（已实现），但 `fn f(x: Shpae)` 里没 `use` 过的名字会成为 `opaque` 之外的 Unknown，能报；`use` 过但拼错在导入语句处已经报过，不重复。

**三、别名不能导出到 `.ruai`。** `ExternalSymbols` 没有别名表，`from_stub_source` 忽略 `Item::TypeAlias`。外部侧要用别名，写在 `.rua` 里。

**四、`mod` 内的别名只给名字加前缀，目标类型不加。** `mod geo { type P = Point; }` 里 `Point` 究竟是 `geo::Point` 还是外层 `Point`，展平后无法区分。要求写全限定名，比猜一个更容易解释。

**五、`type` 成为保留字。** 现有代码里叫 `type` 的变量/参数会失效。仓库全量搜索确认零占用（`examples/`、`bench/`、`doc/`、测试全是），代价为零。

## 测试

新增 11 条 e2e（68 → 93，总计 228 → 239）：

- 别名：`type_alias_expands_in_signature_and_field`、`type_alias_works_as_cast_target`、`type_alias_chain_resolves`、`type_alias_cycle_is_rejected`、`type_alias_conflicts_with_struct_name`
- 检查器：`misspelled_type_in_annotation_is_rejected`、`struct_passed_to_another_struct_is_rejected`、`unknown_field_is_rejected`、`field_typo_in_struct_literal_is_rejected`
- 没误伤：`trait_param_still_accepts_implementor`、`trait_param_still_rejects_non_implementor`

## 不做

- **类型别名带参数**（`type Pair<T> = ...`）：Rua 没有泛型，别名也不该有
- **别名产生新类型**：`type UserId = int;` 不能带来"和 int 不兼容"的保证，它就是 `int`
- **收紧 `is_dynamic()`**：具名比较已经覆盖了主要场景，全局收紧的连带影响不成比例
