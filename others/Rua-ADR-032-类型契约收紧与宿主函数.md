# ADR-032：类型契约收紧、动态 Display、宿主函数、descriptor interner

- 状态：已采纳
- 日期：2026-12-05
- 影响范围：`rua-analysis` / `rua-compile` / `rua-bytecode` / `rua-vm` / `rua-syntax`

## 背景

一份外部评审列出了 7 条问题。逐条实测后，6 条成立；第 7 条（"溢出行为随构建模式变"）
**事实判断是错的**——VM 里写死的是 `wrapping_add`，debug 与 release 都是回绕。但顺着
这条追下去，"回绕"本身也确实该改，于是它单独成篇（ADR-033）。

以下是那 6 条的修法，外加执行过程中撞见的一条相邻缺陷（类型名比较，见文末补记）。

共同点：它们都是"某个契约在文档里写着、在代码里没落地"。这类洞不会报错，只会让
用户在一个离现场很远的地方撞上一个无法归因的失败。

## 1. `array<T>` 是契约，`array` 不是

### 问题

`compatible()` 里 `(Array, ArrayOf) | (ArrayOf, Array)` 是双向 `true`。`array → array<int>`
于是能隐式通过：

```rua
fn take(a: array<int>) -> int { a[0] + 1 }
let b: array = ["s"];   // 元素类型未知，装的其实是字符串
take(b);                // 通过，运行期在 `+` 上炸
```

`as array<array<int>>` 只发一条 `IsType BUILTIN+7`，内外层编出完全一样的字节码，
元素类型被静默丢掉。

### 决定

- **静态**：`check_value` 里对 `(Array, ArrayOf)` / `(Dict, DictOf)` 直接报错，
  错误文案给出修法（"要传进这里得写 `as {want}` 断言"）。反向 `array<int> → array` 仍然允许
  —— 只丢标注，不丢元素类型。
- **运行期**：`as` 换成递归 `elem_checks`，每层一条 `ArrayLen` + 循环 + `IsType`，
  嵌套容器递归进内层。**没有换 type_id**：`Ty::ArrayOf(_).type_id()` 是扁平的
  `BUILTIN+7`，靠编号区分不了嵌套深度，只能靠结构递归。

### 为什么改 `check_value` 而不是 `compatible`

`compatible` 还被 `join`、dict key 检查、`push`、`comparable` 等 8 处用。
在它里面禁掉单向放行会连带影响类型合并与容器方法检查 —— 那些地方"未知元素类型"
是合法的中间态。收紧只发生在**赋值/传参的边界**，`check_value` 正是那道边界。

### 补齐：`as dict<K, V>`（同批执行）

第一版这里写的是"dict 的键是 `Str`/`GcRef`，跨表示相等语义未定，不顺手做"。这个
理由其实站不住：**深验不需要比键是否相等**，只需要按插入顺序把每个键、每个值各验一次
`IsType`。相等语义是 `dict.get` 的事，不是断言的事。所以补上了：

- 新指令 `DictEntry`（`0x7B`）：`a`=目标、`b`=dict、`c`=下标槽、`aux`=0 取键 / 1 取值。
  和 `ArrayGet` 一样从**寄存器**读下标，不是把槽号当下标。
- `Dict::nth(i)`：按插入顺序取第 `i` 个**存活**项，跳过删除空洞。不暴露 `entries[i]`，
  免得把内部布局（空洞、`live` 位）变成调用方的约定。代价 O(n) 一次 → 整段 O(n²)；
  这是显式断言、字典通常几十项，接受。
- `elem_checks` 按 `ArrayOf` / `DictOf` 分派，键与值各递归一遍。外层身份用扁平编号
  （`DictOf` 也是 `BUILTIN+8`），嵌套深度只靠递归表达。

断言失败时两条路径共用一个 panic 块，文案是"这个值不是 `dict<string, int>`（或者它里面的
元素不是）"——不精确到"第几项"，因为把两个 panic 块拆开要多一份指令与一份消息，
而用户看的是自己写下的那个断言，前半句已经指明在验什么。

## 2. struct 的 `==` 默认逐字段

### 问题

`Op::Eq` 走 `gc_ref` 比较，两个字段全等的 `P { x: 1 }` 不相等。语法上看不出为什么。

### 决定

`compare()` 的 `Eq | Ne` 改为 `values_equal`：

- 标量按值（`Int` / `Float` 允许混合比较）；
- `Str` 比内容；
- `Array` / `Object` 先引用短路，再逐元素 / 逐字段递归；
- 其余（函数、类型、字典、`Future`）仍比 `gc_ref`。

`depth >= 32` 退回引用比较，`a.next = b; b.next = a` 这种环不会无限递归。

**字典不在此列**：键可以是 `Str` 也可以是 `GcRef`，跨表示比相等要借 `strings` 表，
而且"相等"要先定按键集合还是按插入顺序。语义没定之前按引用比，比猜一个更诚实。

`Eq` 仍然存在，作用是**改判据**（按 id 比、忽略缓存字段），不是"有它才相等"。

## 3. `Display` 在动态类型下也生效

### 问题

`print` / `to_string` / 插值在 emit 里对**静态已知**的类型特化成 `fmt` 调用。
`let o: any = p; print(o)` 静态不知道类型，退回 `render`，打出 `<P#0>` ——
一次指针对不上，就把"实现了 `Display`"说成了没有。

### 决定

三条运行期路径（`Builtin::Print`、`Builtin::ToStr`、`Op::ToString`，插值也走它）
统一走 `display_fmt`：值是对象且 descriptor 的方法表里有 `has_self` 的 `fmt`
就**在当前执行流之上**跑一遍那个函数。

为此需要三件东西：

1. `run_nested`：不清栈、不清帧，在当前 `stack.len()` 之上压帧。`run()` 会
   `stack.clear()`，那会把调用者的局部变量从 GC 根集合里摘掉 —— 重入必须避开它。
2. `nest_floor`：`unwind` 原来用 `frames.is_empty()` 判"顶层返回"，嵌套时
   永远不成立。加一个"返回到这个深度就停"的地板。（连带修了 `execute` 从
   `frames[0]` 取入口函数的假设 —— 嵌套时必须从**最后一帧**起跑。）
3. 两道深度护栏：`fmt` 里 `print(self)` 会在 16 层后停；容器渲染 32 层后写 `[…]`。
   打印最多不好看，不能把进程打崩。

容器逐元素也走同一条路：`print([p])` 打 `[P(1)]`，不是 `[<P#0>]`。

## 4. 内联 `mod` 的 `pub` 报错

### 问题

`mod` 在编译期被展平成 `a::名字`，**没有独立的可见性边界**。于是：

- 同文件里 `pub fn f` 与私有 `fn g` 都能直接调（`pub` 不起作用）；
- 跨文件 `use a::m::f` **也**进不来 —— `use_module` 取"最长存在的模块前缀"得到 `a`，
  项名只取最后一段 `f`，而 `a` 里实际叫 `m::f`。

`pub` 在这里是纯装饰：写了没作用，还会让人以为有可见性。

### 决定

`parse_mod` 在展平前检查：`mod` 自身或 `item.is_pub` 为真就报错，文案说明
"去掉 `pub`；要跨文件复用就拆成单独的文件"。

**没有选"修 `use` 路径让 `pub` 有意义"**：那要把 `use_module` 的返回值从"模块名"
扩成"模块名 + 剩余项路径"，改动会扩散到 `adjacency` / `visit` / `analyze_all`
每一处调用。收益（内联 mod 能跨文件 `use`）小于风险。留作遗留项。

代价：5 个既有 e2e 测试在内联 `mod` 里用了 `pub`，按新规则去掉（同文件内语义不变）。

## 5. `Vm::register` 宿主函数

### 问题

README 自己写着"宿主函数注册未实现"。`ruai/` 能让 `check` 看见宿主 trait，
`run` 时调宿主函数是"未知函数"。

### 决定

两边注册，各管一段：

| 阶段 | 入口 | 作用 |
| --- | --- | --- |
| 静态检查 | `ExternalSymbols::declare_host_fn_typed(name, arity, ret)` | 别报"未知函数"，给返回值类型 |
| 发指令 | `Compiler::with_host(name, arity)` | 调用点解析成 `call_host` |
| 运行期 | `Vm::register(name, impl)` | 真正执行 |

**编号空间**：`aux = BUILTIN_BIT | HOST_BIT | idx`。内建是语言的一部分，编号写死在
`Builtin::from_index`；宿主函数由嵌入方注入，数量与顺序都不由语言决定。分两个 bit，
两边各自演进不会撞。

**`Unit.hosts` 存名字，不存闭包**：`Unit` 是可序列化、可共享的编译产物，
同一份 `Unit` 换个 `Vm`、换一套宿主实现都能跑。某个名字在 `Vm` 上缺席 = 运行期
一句"宿主函数没有注册"，不是编译期失败 —— 编译产物和宿主实现可以分开演进。

**按名字对齐，不按下标**：两个 `Vm` 注册顺序不同也不会串位。

**返回值类型写在声明里**：不写就是 `any`，脚本里拿它当 `int` 用要 `as int`。
宿主的返回值通常确定，把契约写在声明点比让每个调用点补 `as` 合理。参数类型仍是
"未标注"——C 侧怎么校验是嵌入方的事。

**为什么不支持变参 / 不检查参数类型**：`Call` 的 `argc` 是 8 位定长，变参要在
栈上传长度；类型校验要能表达 Rust 侧的类型，那需要一套跨语言类型描述符，
超出"能调到"这个目标。

## 6. descriptor interner

### 问题

`type_id` 每次编译从 0 重发。热重载时新版 `Unit` 重新编译，`Player` 拿到 4（原来是 3），
老对象还说自己是 3 —— `match`、`has`、`as` 全部落空。症状是"重载后血条消失了"，
但报错位置离原因很远。

### 决定

进程级登记簿：`(全限定名, layout_hash, 方法表指纹) → type_id`，锁内"查 + 发号 + 登记"。

**登记的是编号，不是 descriptor 本身**。第一版实现把整个 `&'static ClassDescriptor`
复用过来，立刻炸了：descriptor 里的 `name` / `FieldDesc.name` / `MethodDesc.name`
都是 `SymbolId` —— **本次编译符号表的下标**。旧 descriptor 在新 `Unit` 上用
`unit.symbol(..)` 会读出别的名字，字段查找全乱（实测症状：`Sq` 说"它有 v"，
而源码里字段叫 `n`）。所以命中时也重新建一份（用自己的符号表），只继承 `type_id`：
地址变了没人依赖地址，编号稳定就够。

**键里带方法表指纹**：`MethodDesc.func` 是 `Unit` 内函数下标。两个程序里同名同布局
的类型如果方法顺序不同，把它们当成同一个类型会让 `p.method()` 静默调到别的函数上 ——
那比重新发号更糟。

**编号起点 `0x1000`**：内建类型住在 `0x100..=0x10A`（`Ty::type_id`），
进程级计数从 0 起会随长跑累积撞上去。

**`type_id` 不再等于 `descs` 下标**：`NewObject` 的 `aux` 仍是本次编译的下标，
`IsType` / `reflect.*` 用编号。`Unit::type_at`（按下标）与 `Unit::type_by_id`
（按编号线性查找，类型数是个位数到几十）分工明确。

单次编译行为与外发号完全等价：每个类型首次出现即分配，命中复用。所以是零回归改造。

## 补记：同一类型的两种写法（执行中发现的缺陷）

`impl Add for Vec2 { fn add(self, o: Vec2) }` 里的 `p + q` 编译失败，报
"`add` 的第二个参数是 `add_trait::Vec2`，这里是 `Vec2`" —— 同一个类型，印成两个样子。

原因是两处名字的来源不同：

- 签名侧走 `qualify_name`，把 `o: Vec2` 拼成全名 `模块::Vec2`；
- 调用侧 `static_ty_of(rhs)` 拿到的是字面量表达式写下的**裸名** `Vec2`。

`emit` 里直接 `rname != p` 比字符串，于是合法的 `p + q` 被判成类型不匹配。修法是
`Types::same_type`：先用 `index` 把两边解析成类型下标比（表里全名与末段都登记了），
解析不出来才退回末段比较。`op_param_of` 也加了末段回退，否则 `lname` 是裸名时
形参检查会**静默跳过**——那正是它存在的理由。

教训：编译器内部凡是"类型名相等"的判断，都不该拿字符串比。名字只是路径，
同一性靠下标。

## 测试

新增 28 条（412 全绿）：

- `array` 契约 2 条（`bare_array_cannot_slip_into_array_of_t`、`array_of_t_still_widens_to_bare_array`）
- 嵌套 `as` 2 条（`as_nested_array_checks_inner_level`、`as_nested_array_passes_on_clean_data`）
- `dict` 深验 6 条（逐项验值、坏值、坏键、嵌套内层、外层不是字典、空字典）
- 相等 3 条（`struct_equality_is_field_wise`、`array_equality_compares_elements`、`self_referential_values_do_not_hang`）
- Display 2 条（`display_works_through_any`、`display_recursion_is_capped`）
- 内联 mod 2 条（`inline_mod_pub_fn_is_rejected`、`inline_mod_pub_mod_is_rejected`）
- 宿主函数 3 条（跑通、未注册报错、参数个数编译期检查）+ 1 条 bytecode 位掩码测试
- interner 4 条（编号跨编译稳定、布局变则换号、方法表变则换号、编号不进内建段）
- 形参比较 1 条（`op_overload_accepts_bare_name_for_qualified_param`）
- 整数溢出 3 条（见 ADR-033）

## 遗留

| 项 | 状态 |
| --- | --- |
| 内联 `mod` 跨文件 `use` | 报错禁 `pub` 了，但"让 `use` 能进来"仍未做（改动会扩散到模块图三处遍历） |
| `for` / `call` 按名字、`dyn` / 运算符按 trait | 双轨协议未统一，用户未拍板 |
| 可空 scrutinee 漏写 `None` 的穷尽检查 | 不自洽，用户未回应 |
| 宿主函数参数类型标注 | 现在只声明返回类型，参数一律不检查。要不要支持是产品决定 |
