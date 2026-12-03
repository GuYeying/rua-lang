# 对象模型

```
rua run examples\objects\player.rua
```

```
Kai
70
-10
false
false
```

## `self` 是显式参数

```rua
impl Player {
    fn new(name: string, hp: int) -> Player { ... }   // 关联函数：没有 self
    fn take(self, dmg: int) { ... }                    // 方法：self 在第一个位置
}
```

`self` 不写类型（类型由 `impl` 的目标决定），占槽 0。所以：

```rua
p.take(30)          // 接收者 = arg0
Player::take(p, 30) // 同一件事的另一种写法，编出同一条 Call
```

**零代价**：`self` 本来就占 `r0`，显式化只是把这个事实写进签名。代价是每个方法多写 5 个字符，换来的是"这方法要不要接收者"一眼可见。

## 那 `xxx::xxx()` 呢

`Player::new(...)` 与 `math::add(...)` 是同一形态：多段路径。编译器按这个顺序解析：

1. 从最长的模块前缀开始试（`a::Player::take` → 模块 `a` 的 `Player::take`）
2. 逐段缩短（`math::add` → 模块 `math` 的 `add`）
3. 落到本模块的 `类型::方法`

所以三类调用在字节码里长一个样：

```
p.take(30)          → Call r3 argc=2 fn#1
Player::take(p, 30) → Call r3 argc=2 fn#1
math::add(1, 2)     → Call r3 argc=2 fn#2
```

## 静态分派与动态分派

接收者的推导类型是具体 struct → 编译期就定死，一条 `Call`：

```
0005  Call  r3  argc=2  fn#1
```

推不出来（`array` 的元素、参数标注成 `array`、`Dynamic`）→ 一条 `CallMethodDyn`，运行期按 descriptor 里同名的方法找：

```
000C  CallMethodDyn r15  argc=1  sym#1
```

`examples\shapes.rua` 里两个都能看到：`total_area([c])` 传的是数组，里面 `s.area()` 走动态；直接 `c.area()` 走静态。结果一样。

不需要 vtbl：descriptor 的 `methods` 装的是这个类型**所有** impl 的方法（`impl T` 与 `impl Trait for T` 混在一起），按名字查一条即可。v1 不允许同名方法共存，所以名字就是唯一键。

## 打印

没实现 `Display` 的对象打印 `<类型#槽号>`，与设计文档 §3.6 一致。`impl Display for T` 还没接进 `print`。
