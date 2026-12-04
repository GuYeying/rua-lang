# ADR-020：`function(...) -> T` 的形状是契约

- 状态：已采纳（2026-12）
- 取代：`others/Rua-完整设计文档.md` §3.7.1 第二档

## 1. 背景：标了形状却不查

`TypeRef` 里 `function(int) -> int` 原来只是"能写出来"：`parse_type` 走
`skip_fn_signature`，只数括号、不看内容，AST 里只留 `name: "function"`。
设计文档 §3.7.1 把这个叫作"第二档：类型 + 注释"，理由是

> 留了就会有人拿它当契约，而它不参与任何检查；半截的检查比没有检查更伤人。

这条理由反过来说同样成立：**能标形状就该查**。写 `function(int) -> int` 的人
预期的是"这里放一个吃 int 吐 int 的函数"，实际却什么都放得进去 —— 那不是
"没有检查"，是"假称有检查"，比不写更糟。

## 2. 决定

形状**保留下来参与检查**，三档变成：

| 写法 | 编译器知道 |
| --- | --- |
| `f: function` | 是函数值 |
| `f: function(int) -> int` | 函数值 + 形状（**参与检查**） |
| `f: "function(int) -> int"` | 什么都不知道（字符串是纯注解） |

类型层面：

```rust
// rua-syntax
pub struct TypeRef {
    pub name: String,
    pub nullable: bool,
    pub is_impl: bool,
    pub args: Vec<TypeRef>,
    pub fn_sig: Option<Box<FnTypeRef>>,   // 新增
    pub span: Span,
}
pub struct FnTypeRef { pub params: Vec<TypeRef>, pub ret: Option<TypeRef> }

// rua-analysis
pub enum Ty {
    Func(Option<Box<FnTy>>),               // 原来是 Func
    ...
}
pub struct FnTy { pub params: Vec<Ty>, pub ret: Box<Ty> }
```

`FnTy` 而不是直接塞 `FnSig`：`Ty` 要能 `PartialEq`、要能递归比较，而 `FnSig`
带着 `Span`、`has_body` 这些与类型无关的东西。

## 3. 比对规则

`Ty::compatible` 加一条：

```rust
(Ty::Func(_), Ty::Func(None)) | (Ty::Func(None), Ty::Func(_)) => true,
(Ty::Func(Some(a)), Ty::Func(Some(b))) => {
    a.params.len() == b.params.len()
        && a.params.iter().zip(&b.params).all(|(x, y)| x.compatible(y))
        && a.ret.compatible(&b.ret)
}
```

- **参数个数必须一致**：`function(int)` 接不了 `(int, int) -> int`。
- **逐位比较**，位置不是名字：`(int, string)` 与 `(string, int)` 不兼容。
- **未标注 = `Dynamic`**，`compatible` 一律放行。所以 `fn f(x)` 的参数、
  闭包的返回类型都是"不参与"。
- **不看 `has_self`**：方法取成函数值本来就禁止（设计文档 §3.7）。

函数值的来源决定它带不带形状：

- `let f = add;` —— `Symbols::functions` 里有 `FnSig`，转成 `FnTy`
  （`FnTy::from_sig`），参数与返回都没标的位是 `Dynamic`。
- `let f = |x| x + 7;` —— 参数有标注才带，返回一律 `Dynamic`（闭包没有返回标注）。

## 4. `type` 别名

形状长了就收起来，这是 `type` 别名最直接的用途：

```rua
type Adder = function(int, int) -> int;

let f: Adder = add;
```

别名展开走 `TyRef::resolve_depth`，`fn_sig` 里的参数也按别名递归展开，
所以 `type P = int; fn f(cb: function(P) -> P)` 能正常比。

## 5. 已知偏差

1. **`as function(int) -> int` 只验"是函数"**。`Ty::type_id()` 对 `Func`
   是 `0x10A`，`IsType` 只看 tag，形状不参与运行期断言。要做就得在 emit 里
   拼一串比较，没有指令支撑。
2. **跨模块的函数值没有形状**。`FnScope` 拿的是本模块 `symbols`，
   `use` 进来的函数名查不到 `FnSig`，按 `Ty::Func(None)` 处理 —— 不查。
3. **闭包的返回类型永远是 `Dynamic`**。`|x| x + 7` 没有标注位置，所以
   返回类型没法推（半强类型只做标注一致性，不做推断）。
4. **没有变型（variance）**。`function(int) -> int` 赋给
   `function(int) -> float` 会通过 —— `Int.compatible(Float)` 为真（数值互
   兼容）。这是半强类型的既有放宽，不是函数类型独有的问题。

## 6. 行为变更

两处旧行为反转，测试同步改：

- `parse.rs`：`fn map(f: function(intt, 名字, 123, ->, ::) -> 也没有, ...)`
  原来"合法"，现在报错（`123` / `->` / `::` 不是类型引用）。
  `intt`、`名字` 仍会被当作未知类型名放行 —— 那是"未知名不猜"的既有规则。
- `types.rs`（analysis）：`assert!(errors(src).is_empty())` 反成
  `assert!(有 function 相关的错误)`。
- `string_annotation_is_opaque`（`f: "..."`）不变：字符串一个 token 都不解析。

## 7. 测试

- `rua-syntax/tests/parse.rs`：`function_type_signature_is_kept`、
  `function_signature_content_is_parsed`、`function_type_variants_parse`（37 条）
- `rua-analysis/tests/types.rs`：`function_signature_is_contract`、
  `function_signature_accepts_matching_fn`、`function_signature_via_alias`、
  `bare_function_type_skips_shape`、`function_param_still_rejects_non_function`
  （26 条）
- `rua/tests/e2e.rs`：`lambda_can_be_passed_as_argument` 仍通过（闭包参数
  未标注 → `Dynamic`）