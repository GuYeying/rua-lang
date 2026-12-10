# 模块

> [English](../modules.html)

```rua
{{#include ../../examples/modules.rua}}
```

输出：

```text
6
1
```

## 两种模块

| 形态 | 写法 | 用途 |
| --- | --- | --- |
| 内联 | `mod util { ... }` | 一个文件里分块 |
| 文件 | `util.rua` + `use util;` | 拆到多个文件 |

## 内联 mod

```rua
mod util {
    pub fn twice(x: int) -> int {
        return x * 2;
    }
}

util::twice(3)
```

访问要写全路径 `util::twice`。`pub` 是标记"这是给外面用的"——目前 `fn` 不加 `pub` 也能从外面调到，`pub` 更多是给人看的意图声明，收紧是后续的事。

## 文件模块

模块名来自**文件名**：

```text
game/
├── main.rua
└── entity.rua        # 模块名 entity
```

`main.rua` 里：

```rua
use entity;

fn main() {
    let e = entity::Entity { hp: 10 };
}
```

`use entity;` 会去找同目录的 `entity.rua`。找不到就是编译错误：

```text
error: module `entity` was not found (expected the file entity.rua)
  = check the `use` path, or make sure the file is under the loader root
```

## 标准库要显式 use

```rua
use std::math;
```

`std` 是保留命名空间。不存在 `use std::math as m` 这种别名导入——要短就用方法形式（`n.clamp(0, 5)`）。

## 顶层只有声明

`use`、`fn`、`struct`、`enum`、`trait`、`impl`、`mod`、`type`。没有顶层语句，所有代码都在函数里。

## 下一章

语法讲完了，但还有一种"不马上跑"的函数没讲：`async fn`。