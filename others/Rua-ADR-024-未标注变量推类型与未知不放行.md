# ADR-024：未标注变量按初值推类型，未知不再放行

状态：已采纳（2026-12）
前置：ADR-012（`as` 是唯一的静态出口）、ADR-013（容器标注）、ADR-019（运算符重载）、ADR-020（函数形状是契约）、ADR-023（类型身份带模块）

## 1. 问题

`let` 不写标注时，`types::infer_module` 一律把变量定成 `Ty::Dynamic`：

```rua
fn take(n: int) {}

let c = "s";
take(c);            // 通过 —— 静态检查被一个 `let` 绕过去了
```

`Ty::compatible` 对 `Dynamic` 双向放行，所以"不知道"和"什么都行"是同一件事。
结果是：**多写一个 `let` 就能把整条类型链切断**。这和 ADR-012 定下的
"未知类型要走到确定接口，必须由 `as` 断言"是矛盾的 —— `as` 本该是唯一的出口。

同一个洞还有三个方向：

- 跨模块的函数签名、struct 字段、方法签名不在本模块符号表里，
  `geo::take("x")`、`p.m("x")`、`geo::mk(1) + geo::mk(2)` 都推不出类型。
- `impl X { fn m(self) }` 里 `self` 没有类型，方法体里 `self.field` 一路 `any`。
- 数组 / 字典字面量只给裸 `array` / `dict`，`[1,2][0]` 是未知。

## 2. 决定

### 2.1 `let` 按初值定类型

```rua
let n = 3;              // int
let s = "x";            // string
let a = [1, 2];         // array<int>
let d = #{ "k": 1 };    // dict<string, int>
```

推出来的类型**就是**这个变量的类型：和手写标注一样参与赋值检查。
所以 `let s = "x"; let n: int = s;` 报"局部变量类型不匹配"。

初值本身是"未知"时（`any`、无形状的函数值调用、`reflect::get`），变量保持未知。

数组 / 字典字面量的元素类型用 `common_ty` 归并：全部相同（或互相兼容）取它，
否则退回裸 `array` / `dict`（混合容器合法，不报错）。

### 2.2 未知不放行

`check_value` 的方向性收紧：

| 方向 | 处理 |
| --- | --- |
| 期望 `any` | 放行 —— 这是唯一"什么都不查"的方向 |
| 实际未知、期望确定 | **报错**，并提示写 `as` |
| 两边都确定 | 按原规则比 |

```
参数类型未知：这里推不出类型，要传进 `int` 得写 `as int` 断言
```

`arithmetic` / `comparable` / `expect_bool` 仍对未知放行：它们是在算一个表达式，
不是在往一个已声明的位置里塞值。

### 2.2.1 `Named` 不等于"未知"

收紧之后又暴露了一个更深的洞：`Ty::compatible` 第一句是
`if self.is_dynamic() || other.is_dynamic() { return true; }`，
而 `is_dynamic()` 把 `Ty::Named(_)` 也算成动态。于是**有名字的类型和内建类型之间
完全不比**：

```rua
struct P { x: int }
fn want(n: int) -> int { n }

fn main() {
    let p = P { x: 1 };
    want(p);                          // 以前：静默通过，函数里拿到一个 P 当 int
    let xs: array<int> = [p];         // 以前：静默通过
}
fn mk() -> int { P { x: 1 } }         // 以前：静默通过
```

改法：`compatible` 只对 `Ty::Dynamic` 放行；两边都是 `Named` 时交给上层用
`same_named` 判身份；一边 `Named` 一边内建一律不等。

两条保留的例外：

- `Result` / `Option` 是 ADR-007 的内建约定名，底层就是 dict / None，
  所以它们收 `dict` / `None` / 具名。
- 内建值往 trait 里放仍然放行（内建类型的内建能力不在 impl 表里，
  `impl_bound` 对非具名值本来就不下结论）。

连带：`if c { p } else { None }` 原先靠 `Named` 的放行才没报，现在给
`None` 单独一条 —— 一边是 `None`、一边是 `T`，结果合成为 `T?`。


### 2.3 把能推的推出来

严格化只有在"大部分情况推得出来"时才成立，否则等于逼用户到处写 `as`。
本轮补的推导：

| 位置 | 之前 | 现在 |
| --- | --- | --- |
| `impl X { fn m(self) }` 的 `self` | 未知 | `X` |
| `[...]` / `#{...}` | 裸容器 | 按元素 / 键值推 |
| `\|x: int\| x * 2` | 返回恒为未知 | 按函数体推 |
| `math::quad(3)`（`mod` 内联） | 当方法查、落空 | 先按全名查函数表 |
| `f(x)` 里 `f` 是局部函数值 | 未知 | 按形状查实参与返回 |
| `obj(...)` 可调用对象 | 未知 | 按 `call` 方法取返回 |
| `p has Shape` | 原样返回（类型不变） | 收窄成 `Shape` |
| `to_int` / `to_float` / `to_string` / `Ok` / `Err` | 未知 | 固定返回类型 |
| `reflect::name` / `type_of` / `fields` / `implements` | 未知 | 固定返回类型 |
| `match p { P { x, y } => .. }` | 绑 `any` | 按字段类型绑 |

`has` 收窄成 trait 是语义上更合理的选择：断言通过了却什么都不能调，没有意义。
运行期仍然是交原值 + 动态分派，只有静态面变了。`reflect::implements` 保持
"只回答 bool"，要调方法得再 `has` 一次。

### 2.4 跨模块签名、字段、方法

`ExternalSymbols` 新增两张表，`fns` 增加全名键：

```rust
pub fields: HashMap<String, Vec<FieldInfo>>,   // `类型` 与 `模块::类型` 双键
pub methods: HashMap<String, MethodSig>,       // `类型::方法` 与 `模块::类型::方法` 双键
pub fns: HashMap<String, FnSig>,               // 增加 `模块::函数` 键
```

`Infer` 直接持有 `&ExternalSymbols`（不再拆开传），`struct_fields` / `method_sig` /
`resolve_fn` 在本模块查不到时回退到它。类型名一律**按声明处的作用域**解析
（`call_sig` 里临时把 `current` 换成被调函数的全名）——
`mod a { fn mk() -> Point }` 里的 `Point` 是 `a::Point`，不能拿调用点重新解析。

字段表**不做 `pub` 过滤**：跨模块 `geo::Vec2 { .. }` 本来就在用（既有偏差），
字段类型得跟着走，否则 `p.x` 在别的模块里推不出。

## 3. 代价与仍然存在的边界

- 匿名函数参数不标注 → 参数是 `any`，函数体算出来的返回值也推不出。
  要给返回值用，得标参数（`|x: int|`）或在调用点 `as`。
- `f: function`（裸形状）调用返回未知。写全形状（`function(int,int)->int`）就能查。
- `Ok(x)` / `Err(x)` 静态是 `dict`，`r["value"]` 是未知，取出来要 `as`。
- `reflect::get` 永远是未知（值类型由运行期决定）。

这四条都是"用户显式放弃或语言确实无法得知"，不是实现缺口，所以保留。

## 4. 实测

| 场景 | 结果 |
| --- | --- |
| `take(1)` / `take("x")` | 通过 / 报"参数类型不匹配" |
| `let a: int = 2; take(a)` | 通过 |
| `let b = 3; take(b)` | 通过（`b` 是 int） |
| `let c = "s"; take(c)` | 报"参数类型不匹配"（**以前不报**） |
| `use geo::take; take("x")` | 报"参数类型不匹配"（**以前不报**） |
| `use geo2::P; p.m("x")` | 报"参数类型不匹配"（**以前不报**） |
| `take(v)`（`v: any`） | 报"参数类型未知，要写 `as int`" |
| `take(v as int)` | 通过 |
| `(vg::mk(1) + vg::mk(2)).x` | 通过（跨模块返回值有类型了） |
| `let p = P { x: 1 }; take(p)` | 报"参数类型不匹配：期望 int，实际 P"（**以前静默通过**） |
| `let xs: array<int> = [P { x: 1 }]` | 报"期望 array<int>，实际 array<P>"（**以前静默通过**） |
| `fn mk() -> int { P { x: 1 } }` | 报"返回值类型不匹配"（**以前静默通过**） |

## 5. 测试

- `rua-analysis/tests/types.rs`：`unannotated_local_takes_initial_type`、
  `unannotated_local_was_a_hole_before`（`as any` 打通）、
  `named_type_does_not_slip_into_builtin`、
  `named_type_does_not_slip_into_container_element`、
  `named_type_does_not_slip_into_return`、`none_merges_into_nullable`、
  `result_accepts_its_dict_payload`。
- `rua/tests/e2e.rs`：140 条全过。测试里原先靠"未标注即动态"通过的写法改成了
  显式标注或 `as`（`for_over_array`、`gc_collects_cycles`、`lambda_is_callable`、
  `function_value_passes_through_params`、`dynamic_call_checks_arity`、
  `dynamic_mismatch_is_a_runtime_error`、`ok_and_err_carry_payload`、
  `try_operator_unwraps_on_success`、`reflect_lists_fields_and_reads_by_name`、
  `method_on_unknown_receiver_is_dynamic`、`impl_can_widen_its_signature_to_any`）。
- 示例 `hello.rua` / `shapes.rua` / `fnvalues.rua` / `traits.rua` 同步补标注。
