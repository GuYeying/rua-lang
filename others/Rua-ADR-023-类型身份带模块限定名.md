# ADR-023：类型身份带模块限定名

- 状态：已采纳（2026-12）
- 相关：ADR-011（mod 内联）、ADR-014（类型别名）、ADR-019（运算符重载）、
  ADR-021（类型名空间互斥）、ADR-022（重名的判定与命名空间）

## 1. 问题

ADR-022 §6 留了三个口子，根子是同一个：**`Ty::Named` 里只存短名**。

```rua
// geo1.rua
pub struct Vec2 { x: int }
impl Vec2 { fn norm(self) -> int { 1 } }

// geo2.rua
pub struct Vec2 { a: int }
impl Vec2 { fn norm(self) -> int { 2 } }
```

`geo1::Vec2` 与 `geo2::Vec2` 在编译器眼里都是 `Named("Vec2")`。由此：

1. **`mod` 内引用被外层抢走**。`mod a { struct Point { x } }` 里写 `Point`，
   展平只给**定义**加了 `a::` 前缀，引用是裸名，于是落到外层的 `Point` 上，
   报"没有字段 `x`"；外层没有同名类型时"通过"，靠的是末段名兜底 —— 运气。
2. **跨模块同名类型的方法、trait、重载串在一起**。`methods` / `traits_of`
   两张表按末段归并，`Vec2::norm` 归到哪个 `Vec2` 取决于遍历顺序。
3. **跨模块重复 `impl` 判不出来**。`impl Vec2 {}` 写在两个模块里，
   target 都是裸名 `Vec2`，按字符串比就是同一个，但五法知道它俩指同一个类型。

## 2. 决定

**类型身份 = 模块限定名**。`Ty::Named` 存 `geo1::Vec2` 这样的全名，只有在
"这个名字本来就是外部的、补不出前缀"时才保留短名。

限定名在**不改 parser** 的前提下由 analysis 现场算：不遍历 AST 加前缀，而是
按"当前函数名"逐级回退找前缀作用域。`mod` 展平后函数名是 `geo::a::mk`，
前缀就是 `geo::a`、`geo`。

## 3. 限定名的解析顺序

`qualify(name)`（analysis）与 `qualify_type_name(name)`（emit）用同一套规则：

1. 空名字（`f: "..."`）、内建类型名、`any`、已含 `::` 的名字 —— 原样返回。
2. 作用域由内向外试：`[模块名]` + 当前函数的各级 `mod` 前缀（由外向内 push，
   反向遍历），命中 `is_type_defined` 就返回。`mod a` 里的 `Point` 先试
   `a::Point`，再试 `a`，最后试模块顶层 —— **最内层优先**。
3. `use` 绑定：`use geo1::Vec2 as V1;` 之后写 `V1` → `geo1::Vec2`。
   别名与原名的映射就在 `symbols.imports` 里，两侧共用。
4. 都没有 → 原名（外部名字、拼错的名字，交给后面的检查报）。

第 2 步的顺序踩过一次坑：一开始把 `self.module` push 在最后，`rev()` 先试裸名，
外层的 `Point` 抢先。改成 `vec![module]` 打头才等价于"由内向外"。

`is_type_defined(full)` 剥掉模块前缀后查 `structs` / `enums` / `traits` /
`aliases`，再看 `KnownTypes`（外部已知的类型）。

## 4. 消费方

| 位置 | 改动 |
| --- | --- |
| `resolve_ref` | 先 `qualify_ref`（递归改 `name`、`args`、`fn_sig`）再 `check_type_ref`、`TyRef::resolve` |
| `StructLit` | `qualify(path.segments.join("::"))` 之后才建 `Ty::Named` |
| `same_named` | 全等优先；任一方不含 `::` 时退回末段比（字段类型、外部类型兜底） |
| `Ty::display` | `Named` 折末段，诊断里仍显示程序员写的短名 |
| emit `struct_lit` | `types.by_name(&full)`，`expr_tys` 落全名 |
| `Types.index` | 一个类型登记三个键：全名 `geo::a::Point`、带 mod 前缀 `a::Point`、末段 `Point` |

## 5. descriptor 表按全名归并

`types::build` 的两张表从"末段 → 内容"改成"全名 → 内容"：

- `methods`：键 `logical::target`，`impl` 写在别的模块、target 只写末段时，
  用 `lookup()` 按末段回退 —— **只有末段唯一对应一个类型才认**，歧义就不猜。
- `traits_of`：键同上，`has` / `reflect::implements` 查的就是这张表。

emit 的 `op_impl_index` 同理：`by_module` 的键是 `(模块, "目标::方法")`，
把目标补上模块前缀就是全名，精确匹配；匹配不上才退回"末段 + 模块名最小"
的旧规则（那是给裸名 target 保底）。

## 6. 跨模块重复 `impl`

单模块内的重复在 `collect_impl` 就拦下了（ADR-022 §5），跨模块那一半放到
图这一层做，因为只有它同时看得见所有模块的 `use` 表 —— 单模块分析时
`Vec2` 到底指哪个 `Vec2` 还没有答案。

做法是两遍：

1. 先把"`impl` 就写在类型自己模块里"的那些登记进 `seen`。它们是正主，
   不管加载顺序都该占位 —— 否则报错会挂在定义方头上（实测第一版就是这样：
   `geo1.rua:5` 反过来指责 `main`）。
2. 再走一遍，不是正主、又撞上已登记的就报，文案点明是谁先实现的：

```
main.rua:4:1: error: `impl geo1::Vec2` 重复定义：`geo1` 里已经实现过一次
```

## 7. 右操作数与字段名

类型身份只回答"这个名字指谁"，不回答"这个值是什么类型"。两个洞在同一件事上
露出来：`p + q` 与 `p.a`。

**右操作数**。`p + q` 里 `p` 是 `geo1::Vec2`、`q` 是 `geo2::Vec2`，左操作数
决定了走 `geo1::Vec2::add`，但右操作数从来没被校验过 —— 调用是静态的
（`Op::Call`），运行期不检查实参类型。两个类型恰好都有 `x` 时，`p + q` 静默
算出 `p.x + q.x`：**值完全错，不报错**。字段名不撞时才在函数体里抛
"`geo2::Vec2` 没有字段 `x`"，位置还落在 impl 内部而非调用处。

修法：`types::build` 顺手记一张 `(类型全名, 方法名) → 首参类型全名` 表
（`op_param`，descriptor 里没有参数类型，只能在这里留一份），emit 特化时比对：

```
main.rua:8:13: 编译失败：`add` 的第二个参数是 `geo1::Vec2`，这里是 `geo2::Vec2`
```

比对的是 `params[0]` 而不是"两边类型必须相同"，所以 `impl Add for A { fn add(self, o: B) }`
这种**故意的跨类型重载**照样通过。任一侧类型未知（`any`、跨模块调用的返回值）
时放行，交给运行期。

**字段名**。`p.a`（`Point` 只有 `x`）以前报的是"名字 `a` 不在符号表里（编译器
内部错误）"—— emit 用 `names.get(name)` 取字段名符号，取不到就漏成内部错误。
现在报"`geo1::Vec2` 没有字段 `a`"，`=` / `+=` 的字段赋值同样处理。

## 8. 显示层收窄

类型身份是全名，但**给人看的地方打短名**：

- `print(obj)` → `<Point#0>`（不是 `<mod2::a::Point#0>`）
- `reflect::name(t)` → `Point`

理由是限定名是编译器内部的身份标识，出现在输出里只是噪音；两个同名类型
打出来一样不影响正确性，要区分的场景本来就该看字段或行为。

## 9. 偏差

1. **`has` / `reflect::implements` 的 trait 仍按末段名**。`ClassDescriptor.traits`
   存的是 trait 的符号名（`names.intern(tshort)`），`a::Shape` 与 `b::Shape`
   仍是一个。类型这一侧已经分开了，trait 这一侧没动 —— 要改得给 trait 也发
   全名，代价是 descriptor 的 `&'static [TraitImpl]` 与内建 trait 的比较规则
   一起动。
2. **跨模块函数返回值没有静态类型**。`geo1::mk(1) + geo1::mk(2)` 的左操作数
   是 `Call`，`static_ty_of` 不认，`expr_tys` 也没有已落槽的标注，于是不特化，
   运行时落到 `Op::Add` 上报"不支持 Object 与 Object"。`a + b + b` 这种
   链式能成是因为内层已经落了槽。这是 emit 的老口子，与本次重构无关。
3. **限定名只在 analysis / emit 内部**。`Unit` 里的 descriptor 名、符号表仍
   是"模块::名字"的字符串拼接，没有引入独立的 `TypeId`。

## 10. 测试

- `rua/tests/e2e.rs`：`same_type_name_in_two_modules_stays_apart`（两个 `Vec2`
  各走各的字段、方法、`impl Add`、`has`）、`mod_inner_type_shadows_outer`、
  `duplicate_impl_in_another_module_is_reported`（且报在后写的一侧）、
  `display_and_reflect_name_use_short_name`、`op_overload_checks_operand_type`、
  `op_overload_allows_declared_cross_type_operand`、
  `reading_missing_field_is_a_compile_error`。
- `cargo test -q --workspace`：e2e 139、analyze 29、types 26、parse 37、
  graph 25、core 12、bytecode 4、compile 16，全绿。

