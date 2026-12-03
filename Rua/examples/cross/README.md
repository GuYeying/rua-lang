# 跨模块编译

三模块链，`rua run` 直接跑通（不是只 `check` 通过）：

```
main.rua   use math::{ twice };
math.rua   use util::{ bump };
util.rua   pub fn bump
```

```
rua run   examples\cross\main.rua      → 43
rua check examples\cross\main.rua      → 3 个模块
rua disasm examples\cross\main.rua     → fn 名带模块前缀，Call 指向全局下标
```

## 编出来长什么样

```
fn main::main
fn math::add
fn math::twice
fn util::bump
```

`Call` 的 `aux` 存的是**整个 Unit 函数数组的下标**，VM 完全不知道模块的存在。所以跨模块调用与同模块调用是同一条指令、同一套窗口约定，没有任何额外开销。

名字带前缀是给人看的（反汇编、运行时错误），不参与寻址。

## 可见性

`bump` 没写 `pub` 就 `use` 不到：

```
error: `util::bump` 是私有的（定义处没有 `pub`）
```

这不是编译期才发现的——`use` 那一行就报，且 `build` 与 `check` 走同一张外部表，不会出现"check 过了 run 才炸"。
