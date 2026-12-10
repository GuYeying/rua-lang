# 协程：async 与 await

> [English](../async.html)

```rua
{{#include ../../examples/async.rua}}
```

输出：

```text
2
2
12
惰性
```

## 调用只建协程，不执行

```rua
let h = step(1);
```

`step` 的函数体一行都没跑。这不是"还没来得及跑"——是设计：

```rua
async fn boom() -> int {
    let a: int = 1 / 0;
    return a;
}

let unused = boom();      // 体里第一句就是除零，但什么都没发生
```

如果哪天实现退化成"调用即执行"，这段会立刻炸在除零上。示例里那条 `惰性` 就是在验证这件事。

## await 取值

`await h` 拿到的是 `Future<int>` 里的 `int`，不是句柄本身。

```rua
print(await one() + 10);   // 11 —— 先 await，再 +
```

## 同一个句柄可以重复 await

```rua
print(await h);    // 2
print(await h);    // 2
```

不重跑、不报"任务还没结束"。所以协程句柄可以安全地存起来、传给别人。

## 嵌套是递归驱动的

```rua
async fn chain(n: int) -> int {
    let a = await step(n);
    let b = await step(a);
    return b;
}
```

`chain` 里 await `step`，`step` 自己也可能有 await —— 驱动一路递归下去。

## 只能在 `async fn` 里 await

普通函数里写 `await` 是编译错误：

```text
error: `await` is only allowed inside `async fn`: make the enclosing function `async fn`
```

这条和 Rust 的 `async fn` 一致：`await` 需要一个能被挂起、能保存现场的函数体。

## 入口：`async fn main` 的一个坑

`async fn main()` 可以当入口，但 `rua run` **不会**替你 await 入口。于是分两种情况：

| main 的 body | 结果 |
| --- | --- |
| 至少有一条 `await` | 协程被驱动到结束，返回 `int`，退出码正常 |
| 一条 `await` 都没有 | `run` 拿到 `Future`，退出码当 0，并打一句提示 |

```text
rua: `main` returned a Future; only `int` becomes the exit code (treated as 0)
```

要拿退出码，别写"纯同步的 async main"——要么 body 里真的有 await，要么就用同步的 `fn main`。

## 和 Rust 的差别

| | Rust | Rua |
| --- | --- | --- |
| `Future` | trait，要配 executor | 内建对象，VM 自己驱动 |
| 线程 | 要满足 `Send` 才能跨线程 | 单线程，没有 `Send` |
| 组合子 | `join!` / `select!` / `spawn` | 没有，按顺序手写 await |
| `async fn` 的返回值 | `impl Future` | `Future<T>`（运行期对象，`print` 出 `<Future#0>`） |

最后一条值得注意：`Future` 是可打印的普通值，所以调试时能直接看到它还没被取。

## 下一章

到这，语言层齐了。接下来是类型标注的细节：标注与推导、可空、断言、别名。
