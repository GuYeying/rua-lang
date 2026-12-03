# trait 约束示例

`impl Shape` 作为形参类型时，静态检查只回答一个问题：**这个具名类型实现了 `Shape` 吗**。

| 文件 | 结果 | 说明 |
| --- | --- | --- |
| `ok.rua` | 通过 | `Circle` 有 `impl Shape` |
| `bad_bound.rua` | 1 error | `Square` 没有实现，静态可证，编译期报 |

```
rua check examples\bounds\ok.rua
rua check examples\bounds\bad_bound.rua
```

设计边界（§3.6.1）：

- 只查**具名类型**。`int` / `array` / 动态值一律放行 —— 静态上无从判断，报就是假报。
- impl 表是**全程序**的（所有已加载模块）：`impl Shape for Circle` 写在第三个模块里也算数。
  按需加载的语义下，"没被 `use` 到的模块"这次编译里根本不存在，它的 impl 也不算数 ——
  所以这张表是完备的，报错不是误报。
- 有依赖模块没加载成功时（表不全）不做断言，宁可漏报。
- 不做"A 且 B"式交集约束：`impl A + B` 不是 Rua 的语法。要就用一个空复合 trait 表达，
  等有类型参数再说（§3.6.1）。
