# 程序结构

> [English](../structure.html)

一个 `.rua` 文件就是一个模块。入口是 `fn main()`。

```rua
fn main() {
    print("hello");
}
```

`main` 可以带参数（给 `rua bench` 用），也可以有返回值（`rua run` 不打印它）：

```rua
fn main(n: int) -> int {
    return n * 2;
}
```

## 顶层只能放声明

`fn`、`struct`、`trait`、`impl`、`use`、`const`，就这些（另有 `mod` / `type`）。**不能写语句**——没有"顶层代码"，所有代码都在函数里。

`const NAME: T = 表达式;` 声明编译期常量，必须标类型；值在编译期求值并内联，只允许标量和纯运算（不能调函数、不能构造容器/对象）。`pub const` 可跨模块使用。**没有 `static`**（没有可变全局变量）。

```rua
fn max_retries() -> int { 3 }
```

## 一个文件、一个模块

模块名来自文件名。`game/entity.rua` 里的 `struct Entity` 在别处要用 `entity::Entity` 引用（或先 `use`）。

多模块的加载规则见[模块](./modules.md)。

## 分号

语句之间用分号。块表达式（`if`、`match`、`{}`）结尾不用加分号——它的值就是表达式的值。

```rua
let a = if true { 1 } else { 2 };   // 块的值
print(a);                            // 1
```