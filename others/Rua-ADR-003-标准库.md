# Rua ADR-003：标准库最小集

> 状态：**已冻结**（2026-12-03），可直接指导实现。
> 前置：ADR-001（总体设计）、ADR-002（地基规格）。

---

## 0. 定位与三条原则

1. **标准库没有特权**。它和宿主写的绑定模块走完全相同的注册通道（ADR-001 5.1）：注册时把签名与类型标签写进符号表，编译期和检查脚本内函数用同一套逻辑。唯一例外是 `std.module`——它要调编译器和注册表，只能内建。
2. **内建类型的方法挂在 descriptor 上，不占模块**。`"abc".len()`、`arr.push(x)`，不是 `string.len("abc")`。模块只放自由函数。
3. **模块名用 `::` 分段**：`use std::gc`。语言层不存在特权模块名，`std` 只是默认搜索根。

---

## 1. 分层

| 层 | 模块 | 归属 | 第一版 |
| --- | --- | --- | --- |
| L0 | `std.module` | VM 内建（需访问编译器/注册表） | 做 |
| L0 | `std.gc` | VM 内建 | 做 |
| L0 | `std.reflect` | VM 内建（读 descriptor） | 做 |
| L1 | `std.math` | Rust 绑定 | 做 |
| L1 | `std.time` | Rust 绑定 | 做（最小） |
| L2 | `std.io` / `std.log` / `std.net` | 宿主注入 | 不做 |
| 可选 | `std.ffi`（ctypes） | ~~Rust 绑定，默认关闭~~ 已废弃，见 ADR-077 | 不做 |

---

## 2. `std.module`：模块的加载 / 卸载 / 编译

### 2.1 接口

```
module.current() -> string
module.load(path) -> module?
module.unload(path) -> bool
module.reload(path) -> module?
module.list() -> { name: "loaded" | "stale" | "unloaded" }
```

### 2.2 语义（四条，全部要写进语言文档）

1. **动态 `load` 拿不到静态类型**。返回的是模块句柄，只能 `m.get("sym")` 这样动态取。原因：`use` 是编译期解析的，动态加载绕不开这条线，不要假装它能享受类型检查。
2. **编译产物引用计数**。注册表持 1 份，每次 `load` +1。`unload` = 从注册表摘除 + 标记 `stale`。
3. **`unload` 不立刻释放内存**。已存活对象持有 `ClassDescriptor`，而 descriptor 的生命周期是进程级。`unload` 只保证新代码 `use` 不到它；真正释放要等引用归零。
4. **热重载靠 `layout_hash` 比对**：
   * 形状没变（字段名、顺序、类型哈希一致）→ 原地换函数体，旧对象继续可用。
   * 形状变了 → 旧对象访问报 `StaleObject`，**不踩内存**。

### 2.3 加载器钩子：跨平台 IO 的唯一入口

`use` 要读源码，这是全语言唯一的外部 IO。因此把它抽象成一个 trait，宿主可整体替换：

```rust
pub trait ModuleLoader {
    fn load(&self, path: &str) -> Result<ModuleSource, LoaderError>;
    fn exists(&self, path: &str) -> bool;
}

pub struct ModuleSource {
    pub path: String,        // loader 给的规范化逻辑路径，用于去重与诊断
    pub text: String,
    pub revision: Revision,  // 不透明版本号，参与编译缓存 key
}

pub enum LoaderError {
    NotFound,        // 可恢复：模块不存在
    Io(String),      // 中断：设备/权限/网络
    Refused(String), // 策略拒绝：沙箱白名单未命中
}
```

四条约束：

1. **钩子必须是 Rust 侧注入的 trait object，不能是脚本注册的回调。** `use` 发生在编译期，那时脚本还没跑起来——脚本钩子根本来不及存在。这是唯一无法"脚本化"的扩展点。
2. **必须同步**。编译期没有 await。宿主若跑在 tokio 上，自己在进入编译前把文本预取进 `MemoryLoader`，编译器不认异步。
3. **三类错误不许合并**。`NotFound` 可以继续编译（让用户一次看到所有缺失模块），`Io` / `Refused` 必须中断——合并会让热重载失败变成静默。
4. **编译期与运行时共用同一个 loader 实例**。`std.module.load` 取到的源码必须和 `use` 编译时那份一致，否则热重载会加载出"另一个版本"的模块。

默认实现 `FsLoader`：走 `std::fs`，路径分隔符内部统一成 `/`（Windows 下转换），revision = 文件内容的 blake3。

### 2.4 三个 ADR-001 遗留问题的答案

| ADR-001 8.5 待定 | 决定 |
| --- | --- |
| 缓存 key | `(规范化路径, loader 提供的 revision)`。**不用 mtime**——git checkout / 同步盘会让 mtime 撒谎；也**不用路径+哈希**——自定义 loader 的源码可能来自网络或数据库，没有路径语义 |
| 循环依赖 | 编译期直接报错，附带环路径 `a -> b -> a`。不做 Rune 式延迟解析，我们是静态解析，延迟会把类型检查搞成两遍 |
| 热重载衔接 | 见 2.2 第 4 条，以 `layout_hash` 为界 |

---

## 3. `std.gc`

```
gc.collect() -> int                       // 返回本次回收的对象数
gc.count() -> { tracked: int, collected: int }
gc.disable() / gc.enable()
gc.set_threshold(g0: int, g1: int, g2: int)
gc.freeze()                               // 当前存活对象整体移出扫描
gc.is_tracked(v) -> bool
```

* `freeze` 是给"启动时加载完资源"的场景用的：调一次之后这批对象不再进 gen0 链表，常态开销归零。抄 CPython 的 `gc.freeze()`。
* `gc.collect()` 走全代回收；日常只有 gen0 自动触发。

---

## 4. `std.reflect`：运行时类型与 trait 查询

```
reflect.type_of(v) -> type
reflect.name(t) -> string
reflect.kind(t) -> "struct" | "trait" | "builtin"
reflect.traits(t) -> [type]                 // t 实现了哪些 trait
reflect.implements(t, Trait) -> bool
reflect.resolve(t, Trait) -> { type: type, methods: { name: fn } }
reflect.fields(t) -> [{ name, type }]
reflect.get(v, name) -> Value                // 按名字读字段，慢路径
reflect.set(v, name, val) -> bool            // 按名字写字段，慢路径
reflect.methods(t) -> [string]
reflect.size_of(t) -> int                   // 字节，调试用
```

`resolve` 就是"这个 trait 的实现到底是哪个 struct 来的"：`(type, trait)` 唯一确定一个 impl，返回提供实现的类型 + 方法表。副产品：可以 `let add = reflect.resolve(t, Add).methods["add"]` 之后直接持有函数引用调用，等于在用户层手写单态缓存。

reflection 需要 `TypeId` 是一等值，因此 ADR-002 的 `Value` 加了 `Type(TypeId)` 变体（见第 7 节）。

---

## 5. 可选模块：`std.ffi`（ctypes）

> ⚠️ **已废弃**（[ADR-077](Rua-ADR-077-删除运行期C-ABI.md)）：运行期 C ABI 整体删除，本节不实现。
> 脚本侧没有 `ffi.open` / `lib.get`；能力入口只剩宿主注册（`declare_host_fn_full` + `install`）。
> 下面保留的是当初的设计，作为历史。

### 5.1 `std.ffi`（= Python 的 ctypes）：脚本直接调动态链接库

```
ffi.open(path: string) -> lib?
lib.get(name: string, sig: string) -> fn
```

* 定位：**绑定宏是首选**（静态、零开销、编译期可检查），`ctypes` 是"想调一个系统库又不想写 Rust 绑定"的逃生舱。所以"完全可选"成立。
* 签名写成字符串（`"int(int, float)"`），这是**唯一绕开类型系统的入口**：
  * 字面量签名解析失败 → 编译期报错；
  * 运行时取符号失败 → `HostError`，不崩 VM。
* 禁止把 Rua 对象指针传给 C：没有 C ABI 布局保证。只允许 `int / float / string / array<int|float>` 这类可降级的类型。
* 默认关闭。创建 VM 时必须显式 `allow_ffi(true)`，与 ADR-001 8.7 的沙箱讨论一致。

### 5.2 `std.crypto`：已砍（第一版不做，也不预留）

crypto = cryptography，指的是哈希（sha256 / blake3）、对称加密（AES）、随机数这三类。砍掉的理由不是"不重要"，而是**它们天生属于宿主**：

* 存档防篡改、资源校验的密钥在宿主手里，不该下发给脚本；
* 游戏的随机数必须可复现（存档回放、战斗录像、联机同步），种子和序列要跟存档绑定，这也只有宿主能做对；
* 模块缓存的 key 用 blake3 是**编译器内部**的事（Rust 侧），不需要暴露成脚本 API。

所以：需要随机就让宿主注入一个 `rng` 函数进来，需要哈希就让宿主注入 `hash`。标准库不提供。

---

## 6. 你没列但 M2 会卡住的

| 能力 | 落点 | 说明 |
| --- | --- | --- |
| `sqrt / pow / floor / ceil / round / abs / min / max / pi` | `std.math` | 没有这些基本算不了东西 |
| `int.parse(s)` / `float.parse(s)` / `to_string(v)` | 内建方法 | 字符串 ↔ 数字的唯一通道 |
| `push / pop / len / get / insert / remove / keys / values` | array / dict 的 descriptor 方法 | 不占模块 |
| `time.now_ms()` / `time.monotonic_ms() -> int` | `std.time` | **返回 int，不返回 struct**，避免 stdlib 依赖自身 struct 定义导致自举顺序问题 |
| 文件 / 日志 / 网络 | `std.io` / `std.log` | 宿主注入。脚本核心不该假设有文件系统（ADR-001 8.7 的沙箱问题也在这里） |

---

## 7. 异步运行时：不做 asyncio，做宿主驱动的 executor

结论：**第一版不做；第二版也不做 Python 式 asyncio**，只做 `Future` + executor 接口，事件循环由宿主 `tick` 驱动。

理由（这条比接口本身重要）：

* Rua 是嵌入式的，宿主几乎一定已经有自己的主循环——游戏引擎的 frame loop、tokio runtime、GUI 事件循环。语言再自带一个事件循环，必然和宿主打架：谁决定何时 poll、谁管定时器精度、跨线程唤醒怎么通知。
* Python 的 asyncio 之所以自带 loop，是因为它经常是进程的绝对主人；Rua 不是这个角色。
* 具体形态：
  * `Future` 是一等值，`Vm::poll(fut) -> Poll`，宿主每帧调一次；
  * 脚本侧 `spawn(f)` 只是把 task 挂进当前 VM 的待处理队列，**不启动任何线程**；
  * `sleep(ms)` 由宿主提供时钟，VM 只记 deadline，宿主 poll 时判断到期。**不要在 VM 内部起线程做 sleep。**
* 所以第二版的模块叫 `std.task`（`spawn / await / join / yield_now`），不叫 `asyncio`——名字上就避免"这里有事件循环"的误会。

ADR-002 §3.6 的"帧可整体 memcpy"就是给这一节留的地基。

---

## 8. 对 ADR-002 的回改（已落）

| 位置 | 改动 | 原因 |
| --- | --- | --- |
| §1.1 `Value` | 新增 `Type(TypeId)` | 反射需要 trait/type 作为一等值 |
| §1.2 分派路数 | 8~11 路 → 10~12 路 | 同上，仍是紧凑 match |
| §3.3 `ClassDescriptor` | 新增 `kind` / `layout_hash` / `module` | 反射要区分 struct/trait；热重载要比形状；卸载要按模块找 |

---

## 9. 已定（原待定项，全部按建议落）

1. 反射模块名：**`reflect`**。`typing` 在多数语言里指静态类型标注，会误导。
2. `std.ffi` 第一版**只留接口位置，不实现**。默认关闭，`allow_ffi(true)` 才开。
3. `std` 模块**全部要 `use`**，没有隐式可用的模块。`gc / reflect / math` 也一样。
4. 模块路径用 **`::`** 分段（`use std::gc`）；文件路径用 `/`，即 `use std::gc` 对应 `std/gc.rua`。语言层不存在特权模块名，`std` 只是默认搜索根。

---

## 10. 明确不做（避免以后反复讨论）

| 能力 | 结论 | 一句话理由 |
| --- | --- | --- |
| `asyncio` 式自带事件循环 | 不做 | 宿主已有主循环，两套 loop 必冲突（见 §7） |
| `std.crypto` | 不做，不预留 | 密钥与随机种子属于宿主（见 §5.2） |
| 脚本侧线程 API（`thread.spawn`） | 不做 | 线程归宿主，脚本只跑在给定 `Vm` 上 |
| 文件/网络/日志 | 不做，宿主注入 | 脚本核心不假设有文件系统与网络 |

---

> 本文只定接口与语义，不含实现细节；C 层签名与 FFI 注册宏的写法留给 ADR-004。
