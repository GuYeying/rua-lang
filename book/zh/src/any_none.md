# 可空与 any

> [English](../any_none.html)

```rua
{{#include ../../examples/any_none.rua}}
```

输出：

```text
None
true
3
2
None
None
3
```

## `T?` 就是"可能是 None"

```rua
let a: int? = None;
print(a);              // None
print(a == None);      // true

let b: int? = 3;       // 有值的时候就是个 int
print(b);              // 3
```

`int?` 不是"另一种 int"，是"int 或者 None"。有值时行为完全和 `int` 一致。

## `any` 不能是 None

`any` 的意思是"任何非空值"。所以 `let v: any = None;` 编译不过。

要"任何值，包括没有"，写 `any?`。

## 函数返回可空

```rua
fn find(xs: array<int>, k: int) -> int? {
    for x in xs {
        if x == k {
            return x;
        }
    }
    return None;
}
```

找不到返回 `None`。调用方要知道"可能是 None"，这是标注给的承诺。

## 取出来之前必须确认

`int?` 不能直接当 `int` 用：

```rua
let v: int? = find([1], 2);
v + 1                    // 编译失败：这里推不出类型
```

两条路：

```rua
if v != None {
    print((v as int) + 1);
}

// 或者整条函数一起可空，用 ? 往外传
fn f(v: int?) -> int? {
    return v? + 1;
}
```

## 字典天然给可空

```rua
let d = #{"k": 1};
print(d["zz"]);        // None
```

而数组越界是运行时错误。这个不对称是刻意的：见[字典](./dicts.md)。

## 下一章

`as` 和 `has` 都是在"从宽类型往窄类型"走时用的。下一章说清它们的分工。