# ADR-017：`as` 的容器元素断言

- 状态：已采纳（2026-12）
- 补充：ADR-012（`as` 是断言）、ADR-016（trait 契约与 `as` 的静态面）

## 1. 背景：`array<int>` 是个空承诺

```
fn f(x: any) -> any { let a = x as array<int>; a }
fn g(x: any) -> any { let b = x as array<string>; b }
```

`rua disasm` 两份输出**逐字节相同**：都是 `IsType 0x107`（array 的编号）。
元素类型在 `TyRef::type_id()` 里被吃掉了 —— `ArrayOf(_) => 0x107`。

静态标注 `let a: array<int>` 是验元素的（编译期，`compatible` 逐层比），运行期
`as array<int>` 却不验。同一个写法两种强度，用户按标注的心智模型写 `as`，
拿到的是弱的那一半。

## 2. 决定一：`as array<T>` 逐个验元素

用**现有指令**拼一个内联循环，不加新操作码：

```
IsType   r5, r4, 0x107        ; 外层
JumpIfNot r5 -> panic
LoadConst r6, 0               ; i
LoadConst r7, 1               ; one
ArrayLen  r8, r4              ; len（循环外算一次）
top:
Lt        r9, r6, r8
JumpIfNot r9 -> done
ArrayGet  r10, r4, r6
IsType    r11, r10, 0x103     ; 元素
JumpIfNot r11 -> panic
Add       r6, r6, r7
Jump      -> top
done:
```

不加 `Op::AllOf` 之类的指令，理由还是 M3.6 那两条实证（`TryPropagate` 内联
35→46 ms、`IsType` 内联 35→45 ms）：**主循环体积是性能项**，为一条冷路径
（`as`）加分支不值。内联循环只在写了 `as array<T>` 的地方出现，命中率低的代码
不该进主循环。

代价是代码体积：一个 `as array<T>` 约 12 条指令。`as` 本来就少见，可以接受。

## 3. 决定二：`as dict<K, V>` 直接拒绝

dict 的元素检查要遍历 entry，而 emit 这一层没有"按下标取 entry"的指令
（`DictGet` 要键）。要么调 `keys()` 拿键数组再逐个 `DictGet`（要手工拼
`CallMethodDyn` 的调用窗口，脏），要么加指令（主循环体积）。

两条都不划算，所以编译期报错：

```
`as dict<K, V>` 还没实现：运行期只能验外层容器，键值类型会被丢掉。
写 `as dict` 只断言是字典；要验键值，自己遍历（`keys()` + `as`）
```

**拒绝比静默好**：`array<int>` 的问题是"看起来验了其实没验"，`dict<K,V>`
如果照旧只验外层，就是同一个坑换到 dict 上。

## 4. 决定的边界：O(1) 与 O(n) 必须显式分开

| 写法 | 语义 | 代价 |
| --- | --- | --- |
| `as array` | 是不是数组 | O(1) |
| `as array<T>` | 每个元素都是 T | O(n) |
| `as dict` | 是不是字典 | O(1) |
| `as dict<K, V>` | —— | 编译错误 |

写元素类型就是要求全量检查，不写就只查容器。**没有中间态**，也没有"写了但不管"。
一个 `as` 表达式在 10⁶ 元素上花多久，读代码的人能直接判断出来。

## 5. 已知偏差

1. `as array<T?>`（元素可空）不特殊处理：`T?` 的 `nullable` 位在 `ArrayOf` 里
   已经丢了，元素检查会对 `None` 判失败。要支持得把 `nullable` 放进 `ArrayOf`。
   目前只能写 `as array` 再自己判。
2. dict 的键类型从不检查：运行期键只有 `int` / `string`（`DictSet` 自己保证）。
3. 嵌套容器（`array<array<int>>`）只验外层元素是不是 array —— 内层元素类型不比。
   循环里只有一个 `IsType`，没有递归。

## 6. 测试

`crates/rua/tests/e2e.rs`（+4，115 → 119）：

- `as_array_checks_every_element` —— `[1,2,3] as array<int>` 通过
- `as_array_rejects_heterogeneous_content` —— `[1,"s",3] as array<int>` panic
- `as_array_of_empty_passes` —— 空数组通过（循环零轮）
- `as_dict_with_type_args_is_rejected` —— 编译期拒绝
