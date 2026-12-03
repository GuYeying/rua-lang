# 环策略示例

每个子目录都是独立的一组模块，入口统一是 `a.rua`。用外面的 `Rua/` 目录运行：

```powershell
cargo run -q -p rua-cli -- check examples\cycles\<目录名>\a.rua
```

| 目录 | 环形态 | 结果 |
| --- | --- | --- |
| `decl_ok` | a ⇄ b，trait 在一侧、impl 在另一侧（`use a::Shape;`） | 通过，1 个声明环 |
| `three` | a → b → c → a | 通过，1 个声明环 |
| `self` | a use a（自环） | 通过，1 个声明环 |
| `mutual` | a ⇄ b，互递归调用（`use b::{ odd };`） | `check` 通过；`run` 报"未知函数"（M2 跨模块编译未做） |
| `bad_impl` | 同 `decl_ok`，但 impl 多写一个方法 | **error**：环放行，检查不放水 |
| `init_cycle` | 环 + 顶层 `let` | 目前被 parser 拦下（顶层初始化项尚未引入） |

`use` 可见性的三个案例在 `examples/use_rules/`：`bad_bare.rua`（`use shape;` 后裸用 `Shape` → 报错）、
`ok_items.rua`（`use shape::{ Shape, Circle };`）、`ok_qualified.rua`（`use shape;` + `shape::Shape`）。
