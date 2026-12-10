# 内建函数

> [English](../builtins.html)

```rua
{{#include ../../examples/builtins.rua}}
```

输出：

```text
42
1.5
true
[1, 2]
Point
["x", "y"]
1
None
3
3
```

## 全部内建

就这几个，写在 `rua-bytecode/src/builtin.rs` 里：

| 名字 | 参数 | 作用 |
| --- | --- | --- |
| `print(v)` | 1 | 输出，走可替换的 sink |
| `to_string(v)` | 1 | 和 `print` 同一套渲染 |
| `to_int(v)` | 1 | 转整数，float 向零截断 |
| `to_float(v)` | 1 | 转浮点 |
| `reflect.type_of(v)` | 1 | 取类型对象 |
| `reflect.name(t)` | 1 | 类型名 |
| `reflect.fields(t)` | 1 | 字段名数组 |
| `reflect.get(v, name)` | 2 | 取字段，缺字段给 `None` |

`implements` 也在枚举里，但**用户写不出来**——它只由编译器为 `has` 和 `dyn` 模式生成，保证"断言说实现了"和"模式说没有"不会打架。

## 为什么要 `reflect.`

`type_of` / `name` / `fields` 挂在 `reflect` 下，不是裸名。原因是裸名会污染脚本的命名空间——脚本里写个 `let name = ...` 就冲突了。

`reflect` 和 `std::reflect` 是同一个：`reflect::name(t)` 与 `std::reflect::name(t)` 等价。

## 没有的东西

- `type_of(v)` 裸名调用：编译失败，`未知函数 `type_of``
- `typeof` / `size_of` / `format`
- `panic`：静态层给 `never` 类型，但脚本里不鼓励用它做错误处理

## 下一章

到这里，语言本身讲完了。下一章换视角：如果你会 Rust，哪些地方要改习惯。