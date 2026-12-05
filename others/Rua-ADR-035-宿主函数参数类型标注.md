# ADR-035：宿主函数可以标注参数类型

- 状态：已采纳
- 日期：2026-12-05
- 影响范围：`rua-analysis`（`ExternalSymbols`）、`rua`（对外 API）

## 背景

宿主函数（脚本里声明、宿主用 `Vm::register` 提供实现）的声明原本只有两样东西：
名字和参数个数，返回类型可选。**参数一律"未标注"。**

```rust
ext.declare_host_fn("时钟", 1);
```

于是这一行在编译期一句话不说：

```rua
fn main() -> int {
    时钟("不是数字")   // 编译通过
}
```

错误在宿主里才暴露——`vm.host_text(&args[0])` 拿不到字符串，宿主那边的
`Err(...)` 报出来，位置是"宿主函数内部"，而真正写错的地方在脚本第 2 行。
静态检查存在的理由就是把这个距离缩短到零。

当初"参数不标注"是有理由的，写在 `declare_host_fn_typed` 的注释里：宿主函数的
签名由嵌入方保证，语言侧不该替它**编**一份类型出来。这个理由对"猜"成立，
但对"嵌入方自己坐下来写下来"不成立——写下来的是契约，不是猜测。

## 决定

新增一个完整声明：

```rust
pub fn declare_host_fn_full(&mut self, name: &str, params: &[&str], ret: Option<&str>)
```

类型串按**源码里的样子**写：`"int"`、`"string?"`、`"array<int>"`、
`"dict<string, int>"`、`"any"`。分析器把它解析成 `TypeRef` 塞进 `FnSig.params`，
之后调用点的检查走的是和普通函数完全同一条路（参数个数、每个实参能不能赋给
形参类型、`array` → `array<int>` 的收紧规则全都在）。

三个 API 的关系：

| API | 参数 | 返回 | 用途 |
| --- | --- | --- | --- |
| `declare_host_fn(name, arity)` | 全未标注 | `any` | 老代码，等价于下一行的简写 |
| `declare_host_fn_typed(name, arity, ret)` | 全未标注 | 可标注 | 只关心返回类型 |
| `declare_host_fn_full(name, params, ret)` | 逐个可标注 | 可标注 | 要检查参数时 |

`declare_host_fn` 的语义不变，仍然等价于 `full(name, &["any"; arity], None)`——
"未标注"与 `"any"` 在检查上完全等价，两者都不产生诊断。

## 类型串的解析

`type_ref_from_str` 是私有函数，规则：

- 结尾的 `?` → `nullable = true`（`"string?"`）
- `名字<...>` → 递归解析 `args`，尖括号内按**顶层逗号**切分（`split_top_level`，
  `dict<string, array<int>>` 里第一个逗号才分隔）
- 名字本身不校验：拼错的名字会在调用点被当成"未知类型"，报错位置正确
- 解析不出结构（尖括号不配对）→ 返回 `None`，这一项退化成"未标注"

最后一条是**故意的**：类型串不是脚本代码，它没有 span；为它造一个"嵌入方的
类型串写错了"的诊断，位置要么指向整个文件、要么指向空。静默退化成不检查，
比让程序起不来更合适。

## 不支持

- **函数类型参数**（`"fn(int) -> int"`）：没有真实需求，解析器也不认这种串，
  会静默退化成"未标注"。
- **`dyn` 参数**：`dyn` 本身还没实现（ADR-034 遗留）。
- **宿主函数的泛型**：宿主函数不是泛型函数，`array<T>` 里的 `T` 不可能是
  调用点的类型变量，只能写具体类型。

## 测试

- `host_function_param_types_are_checked`：`clock("x")` 编译期报"参数类型不匹配"，
  `clock(1)` 通过
- `host_function_param_types_support_containers`：`array<string>` 进 `array<int>`
  被拦，`array<int>` 通过
- `host_function_param_any_accepts_everything`：`"any"` 四种实参都过

## 遗留

- 宿主函数的**注册**仍是两处：`Compiler::with_host`（名字要给 emit 解析）与
  `Vm::register`（运行期要有实现）。声明与注册的名字/个数不一致时，目前只在
  运行期报"未注册的宿主函数"，没有编译期对账。
- `declare_host_fn_typed` 的 `arity` 与 `params` 的长度在 `full` 里是同一个东西，
  但 `typed` 仍然要求调用方手写 `arity`——老 API 保持不动，两处要一致靠调用方。
- `.ruai` 接口文件里的宿主函数声明尚未跟着标注参数类型，仍是"未标注"。
