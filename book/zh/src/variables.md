# 变量

> [English](../variables.html)

```rua
{{#include ../../examples/variables.rua}}
```

```text
$> rua run variables.rua
11
2
1
现在它是字符串了
1
[1, 2]
{"k": 1}
```

## 没有 `mut`

`let` 声明的变量本来就能改：

```rua
let a = 1;
a = 10;
a += 1;
```

Rust 里"默认不可变"的价值在于帮助编译器推理别名。Rua 没有借用检查，这个默认也就失去了依托——留着 `mut` 只会变成噪音。所以 `mut` 不是被省略了，是不存在。

代价很实在：**编译器不会拦"这里本来不该改"**。这类约束只能靠函数小、名字清楚、以及测试。

## 遮蔽会建新变量

```rua
let x = 1;
let x = "现在它是字符串了";
```

第二个 `let x` 是**新绑定**，不是给旧变量换类型。旧的那个从此不可见，但它在 GC 上还活着的对象并不会立刻消失。

遮蔽最常见的用法是把一个中间值换成最终形态，比如先建空数组、再填满、再改名成真正含义的名字。

## 标注与推导

```rua
let b: int = 2;     // 标注：契约
let c = 3;          // 推导：暂定，c 目前看成 int
```

区别不在于"有没有类型"，而在于**这个类型能不能被推翻**：

```rua
let s = "x";
let n: int = s;     // 编译错误：局部变量类型不匹配
```

```rua
let x = "x";
x = 1;              // 不报错：x 放宽
x = None;           // 也不报错
```

同一段代码，标注了就是错，没标注就放过。这条规则贯穿全语言，单独一章讲：[标注是契约，推导是暂定](./typing.md)。

## 字面量自带形状

```rua
let arr = [1, 2];        // array<int>
let d = #{ "k": 1 };     // dict<string, int>
let nothing = None;      // ?
```

数组和字典字面量的元素类型会参与推导，所以 `arr` 的元素被看成 `int`，`d` 的键值分别是 `string` 和 `int`。空字面量推不出元素类型，需要标注（见 [数组](./arrays.md)）。

## 作用域

变量活在它所在的那一对 `{}` 里：函数体、`if` 分支、`for` 循环体、块表达式，都是作用域。

```rua
fn main() {
    let outer = 1;
    if true {
        let inner = 2;
        print(outer + inner);   // 3
    }
    print(inner);               // 编译失败：未知的名字 `inner`
}
```

没有 `const`、没有 `static`。要在多处共用一个常量，写成函数（`fn max_retries() -> int { 3 }`）或者直接用字面量。
