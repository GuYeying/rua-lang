# Rua ADR-002：地基规格（Value / 类型 / GC / 错误 / 线程）

> 状态：已拍板，可直接指导实现。
> 本文是 ADR-001 的下位规格，只覆盖 "地基" 五件事。与 ADR-001 冲突处以本文为准，对照表见第 10 节。
> 前置：ADR-001《Rua 语言设计决策记录》。



***

## 0. 本轮新增的总体决定



* **从零实现**，不 vendor Rune 代码。Rune 仅作语法与异步模型的参考（Rune 0.15.0，见 `rune-main/`）。

* 因此 lexer /parser/resolver /compiler/ VM 全部自写，语法以 Rune 为蓝本做**裁剪**（第 11 节列裁剪表）。

* 引入 ADR-001 未包含的 **trait 机制**，用于解决 "名义类型 vs 结构类型" 的参数匹配问题（第 4 节）。



***

## 1. Value 表示

### 1.1 形态：Rust enum（tagged enum）



```
pub enum Value {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Number(GcRef),   // 动态数字兜底，指向堆上 Number 对象
    Str(GcRef),      // 指向不可变字符串对象
    Array(GcRef),
    Dict(GcRef),
    Object(GcRef),   // 固定布局用户对象 / struct
    Func(FuncRef),   // 函数是一等公民
    Type(TypeId),    // 类型 / trait 的一等值，供 reflect 使用
    Future(GcRef),   // 预留，第一版不实现
}
```



* **尺寸 16 字节**（8 字节 payload + 判别字段对齐），`size_of::<Value>() == 16` 由测试钉死。

* 寄存器槽位 = 16 字节。栈帧 128 槽 = 2 KB。

* 不使用 NaN-boxing / 标记指针：第一版优先可调试性，`Value` 是唯一需要替换的类型，日后换编码不改上层。

### 1.2 判别信息分两层



| 层              | 宽度                                 | 内容                                                             |
| -------------- | ---------------------------------- | -------------------------------------------------------------- |
| `Value` 的 kind | u8（enum discriminant）              | `None/Bool/Int/Float/Number/Str/Array/Dict/Object/Func/Future` |
| 堆对象的具体类型       | `u32`，存在 `ClassDescriptor.type_id` | 用户 struct、宿主类型、内置容器子类                                          |



* 指令分派只 match 10\~12 路 kind，紧且可预测。

* `Type(TypeId)` 是反射的必需品：没有它，`reflect.implements(v, Shape)` 里的 `Shape` 只能传字符串，拼错要到运行时才发现。`TypeId` 与 `ClassDescriptor.type_id` 同一个编号空间，用 `kind: Struct | Trait | Builtin` 区分。

* `typeof` / 方法解析 / 字段访问走第二层：`Object(gc) → gc.descriptor.type_id → 描述表`。

* 用户类型数量不受 8 位限制（u32 够用）。

* ADR-001 第 8.1 节 "type\_tag 占几位" 一条就此关闭。

### 1.3 指针形态



* 值里存 `GcRef`**（arena 索引 + 代际位）**，不存裸 `*mut RuaObj`。

* 原因：GC 移动 / 回收后可检测悬垂（代际不匹配 = 已失效），且索引比指针省事、便于后续压缩。

* 第一版 arena 不做压缩，代际位保留但恒 0。



***

## 2. 数字类型与算术矩阵

### 2.1 三种数字类型



| 语言层名     | Rust 内部       | 形态                                           | 用途          |
| -------- | ------------- | -------------------------------------------- | ----------- |
| `int`    | `i64`         | 内联在 Value                                    | 编译期已知整型的快路径 |
| `float`  | `f64`         | 内联在 Value                                    | 编译期已知浮点的快路径 |
| `number` | `Number` 堆对象   | 内部持有任意 Rust 数字（i8..i128/u8..u64/f32/f64） | 仅边界兜底       |

语言层类型名一律小写短名，Rust 内部用宽名；映射集中在一张常量表里，`typeof`、诊断消息、FFI 注册宏、文档共用同一份。其余类型名同为小写：`bool / string / array / dict / object / function`；`None` 与值字面量同形，大写。



* **不做 i32 与 i64 并存**。ADR-001 2.4 的 "i32/i64/f64 与 Rust 对等" 收窄为 i64 + f64；i32/u8 等宽度只作为 FFI 边界的入参转换，脚本内部不区分。

* 理由：多宽度意味着每条算术指令带宽度标签或做统一提升，`Number` 的转换矩阵从 3 类涨到 6 类以上，收益不抵成本。

### 2.2 算术矩阵

单条 `Add/Sub/Mul/Div/Rem/Cmp` 指令按 `(lhs_kind, rhs_kind)` 跳 3×3 = 9 格：



```
        Int      Float    Number
Int     ii       if       in
Float   fi       ff       fn
Number  ni       nf       nn
```



* 热格只有 `ii / ff / if / fi` 四格。

* `in / fi / ni / nf / nn` 全部实现为：Number 拆箱 → 落到 `ii` 或 `ff` → 结果按需重新装箱。

* 只有 `ii` 和 `ff` 是纯 inline，无分配。

### 2.3 硬约束：Number 不得成为常态



* `Number` 只应在两处产生：FFI 返回值类型不明、动态位置的隐式转换。

* 禁止在循环体里自然产生 `Number`：resolver 对静态已知数字类型的表达式必须直接产出 `Int`/`Float` 指令路径。

* 验收方式：`bench/loop_add.rs` 里纯整型循环，编译后指令流中 `Number` 相关分支命中数必须为 0。

### 2.4 三条必须写死的语义



1. **整型除法是截断**：`1 / 2 == 0`（Rust 语义）。不是 Python 的 `/` 返回 float。浮点除零得 `inf`，整型除零报运行时错误。

2. **整型溢出**：release 模式 wrap（二进制补码），debug 模式报错。与 Rust 行为一致。

3. **混合运算提升 f64**，并且文档必须写明：`|i64| > 2^53` 转 f64 有精度损失，不报错、不告警。

### 2.5 `None` 与 `Number` 严格隔离



* `None` 不是 0，不参与任何算术；`None + 1` 是运行时类型错误，不是隐式 0。

* `Number` 内部不存在 "空" 状态，无法表示 None。



***

## 3. 类型系统修订

### 3.1 参数匹配：名义 + trait bound



* **参数位置只认名义类型或 trait 约束**。字段形状相同不代表可传参。

* 结构匹配（ADR-001 2.4 的鸭子类型）**只保留给字段读取**，不再用于参数检查。

* 判定优先级写死：**trait 声明 > 结构匹配**。

### 3.2 trait 机制（新增）

语法：



```
trait Shape {
    fn area() -> f64
}

struct Circle { r: f64 }

impl Shape for Circle {
    fn area() -> f64 { 3.14159 * self.r * self.r }
}
```

规则：



* `impl Trait for Type` 必须显式实现 trait 的全部方法。**第一版不做默认方法**。

* trait 方法全虚，不内联。

* 参数写 `impl Shape` 时：**入口处做一次运行时检查**（读 type\_id → 查 traits 集合 → 缺失则抛类型错误）。


  * 原因：寄存器 VM 无单态化，无法为每个实参生成专用代码。文档不得暗示这是静态分派。

* trait 不参与 GC 布局，只贡献 vtable。

### 3.3 ClassDescriptor（对应 ADR-001 8.2）



```
pub struct ClassDescriptor {
    pub type_id: u32,
    pub kind: TypeKind,                 // Struct | Trait | Builtin
    pub name: SymbolId,
    pub size: u32,                      // 字段区字节数
    pub layout_hash: u64,               // 字段名+顺序+类型的哈希，热重载时比形状
    pub module: ModuleId,               // 归属模块，卸载/重载用
    pub fields: &'static [FieldDesc],   // { name, offset, kind }
    pub methods: &'static [MethodDesc], // { name, fn_ref } 固有方法
    pub traits: &'static [TraitImpl],   // { trait_id, vtbl: &'static [FnRef] }
    pub gc_layout: GcLayout,
    pub finalizer: Option<FnRef>,
}

pub struct GcLayout {
    pub may_cycle: bool,        // 是否可能成环 → 是否进 GC 链表
    pub ref_slots: &'static [u32], // 引用类型字段的相对偏移
}
```



* 字段访问：`tag → descriptor → fields[i].offset → 槽位`，不走哈希。

* 同形状对象共享同一份 descriptor。

* 未标注类型的变量访问描述表时，指令形态为 `GetFieldDyn(dst, obj, name_id)`：运行时查 descriptor，未命中报 `FieldNotFound` 并带 span。

### 3.4 可空与 None 检查点（修订 ADR-001 2.1 与 2.3 的冲突）

原文档同时说 "类型链断裂即放行" 和 "`-> Player` 编译期拦 None"，这两条在实现上不能同时成立。修订为：



| 位置                              | 检查方式                                    |
| ------------------------------- | --------------------------------------- |
| 静态可证（两侧类型都已知且链路未断）              | **编译期**报错                               |
| 类型链断裂（FFI 动态返回、未标注函数、动态字典、null） | **运行时** tag 检查，命中 `None` 抛 `NullAccess` |
| 赋值目标标注 `T?`                     | 不检查                                     |
| 未标注                             | 不检查（默认 `RuaObject`，天然可空）                |



* 运行时检查成本 = 一次 tag 比较，可接受。

* 因此 "信任模式"（ADR-001 5.2）收窄为：**只信任静态可证的部分**，跨 FFI 的动态值一律运行时查。

* 纯编译期机制不变：`?` 不加装箱、不加 discriminant，Value 布局不受影响。



### 3.5 内建接口：魔术方法 trait 化

结论：Python 的 `__xx__` 协议一律改成**显式内建 trait**，不做双下划线命名。

理由：双下划线是 CPython 解释器内部查找约定的遗留物，Rua 里 trait 本来就是一等的语法结构，没必要再藏一层"名字里带下划线才算协议"。

| 内建 trait | 签名 | 触发点 | 第一版 |
| --- | --- | --- | --- |
| `Display` | `fn fmt() -> string` | `print(x)`、字符串插值 | 做 |
| `Drop` | `fn drop()` | 最后一个引用消失时 | 做 |
| `Add` `Sub` `Mul` `Div` `Rem` | `fn add(other) -> Self`（其余同理） | 二元运算符 | 做 |
| `Neg` | `fn neg() -> Self` | 一元 `-` | 做（成本极低） |
| `Index` | `fn index(i) -> Value` | `x[i]` | 不做（array / dict 已内建） |
| `Call` | — | `x()` | 不做（函数一等公民已覆盖） |
| `Eq` / `Ord` | — | `==` / `<` | 不做，struct 默认逐字段比较 |
| `Hash` | — | 作为 Dict 键 | 不做，键限原子类型 |

关键规则：

* **运算符分派顺序**：先看两侧 kind 是否为 `int` / `float` / `number`（快路径，永不查表）；否则查**左侧**对象的 descriptor 有没有实现 `Add`，有则走 vtable，没有则抛 `TypeMismatch`。**不做** Python 的 `__radd__` 式反射回退——会让"谁实现了运算符"变成两处查找，收益抵不过复杂度。
* `Self` 不是泛型，只是 trait 内的自身类型占位，不违反"不做泛型"。
* `Drop` 的三条约束（与 5.3 两阶段回收对齐）：
  1. `drop` 执行期间对象本身仍有效、字段可读，但被它引用的对象可能已被 drop（Python 的同一个坑，文档要写明）。
  2. **禁止在 `drop` 里复活 `self`**（不允许把 self 存到外部容器）。复活会逼出 PEP 442 那套完整两阶段复活逻辑，第一版不做。
  3. `drop` 内抛错不中断回收，降级为 warning 打到 stderr（同 Python 的"打印并忽略"）。
* `Display` 是 `print` 的唯一入口；未实现 `Display` 的对象打印为 `<Circle#7>`（类型名 + arena 槽号），不报错。

### 3.6 迭代器协议（与 generator 的关系）

* 迭代器协议是**普通 trait，不需要 generator**：`trait Iterator { fn next() -> Value? }`，返回 `None` 表示结束。无泛型，元素统一是 `Value`。
* `for x in it` 降糖为 `loop { let v = it.next(); if v == None { break } ... }`。
* generator / `yield` **不是迭代器的基础**，只是"手写状态机太烦"的语法糖。它和 `async` 一样依赖同一个底层机制：**可挂起帧**（帧能被冻结，ip 与整个寄存器窗口整体保存 / 恢复）。
* 可挂起帧与"寄存器 VM + 栈上固定帧"直接冲突——帧必须能搬到堆上。这是一旦定型就很难改的部分，所以：
  * **第一版只做 `Iterator` trait，不做 generator / async / stream。**
  * **M2 的调用约定必须满足"帧可整体 memcpy"**：帧连续、无自引用指针、spill 区独立。满足这条，第二版加冻结只是把帧拷到堆，不用重写调用约定。

***

## 4. 错误模型（对应 ADR-001 8.4）

### 4.1 编译期



```
pub struct Diagnostic {
    pub severity: Severity,  // Error | Warning | Note
    pub message: String,
    pub span: Span,          // { start: u32, end: u32, line: u32, col: u32 }
    pub notes: Vec<String>,
}
```



* 一次返回 `Vec<Diagnostic>`，**不 fail-fast**（rustc 风格）。

* 最低要求：每条错误能定位到行，能打印源码行 + 波浪线。

### 4.2 运行时



```
pub struct RuaError {
    pub kind: ErrorKind,
    pub message: String,
    pub span: Span,              // 出错指令对应的源码位置
    pub trace: Vec<Frame>,       // 由内向外
}

pub struct Frame {
    pub module: SymbolId,
    pub func: SymbolId,
    pub line: u32,
    pub col: u32,
}

pub enum ErrorKind {
    TypeMismatch, FieldNotFound, NullAccess, Arity,
    DivideByZero, IndexOutOfBounds, TraitNotImplemented,
    UserError,        // panic("msg")
    HostError,        // Rust 侧 panic 转换而来
    StepLimit, MemoryLimit,
}
```



* 未捕获的错误从 `Vm::call` 以 `Result<Value, RuaError>` 返回给宿主。

* **第一版不做脚本侧&#x20;**`try/catch`。`panic("msg")` 是唯一产生 `UserError` 的入口。

* 宿主 Rust panic：FFI 分发边界 `catch_unwind` 兜住，转 `HostError` 并保留 panic message；`panic = "abort"` 的构建下无法兜，直接 abort（需在文档声明）。

### 4.3 行号表



* 字节码携带 `Vec<(ip_offset: u32, line: u32, col: u32)>`，用二分查找定位，编译期生成。

* 这是 "能定位到行" 的唯一实现路径，指令本身不存行号。



***

## 5. GC（对应 ADR-001 第 6 节，参照 CPython 设计）

### 5.1 主机制：引用计数



* 每个对象头带 `ref_count: Cell<u32>`。

* 对象死亡是即时的：refcount 归零立刻析构。

* 绝大多数短命对象靠 refcount 回收，不进入环检测流程。

### 5.2 辅机制：分代环检测

对象头：



```
pub struct GcHeader {
    pub ref_count: Cell<u32>,
    pub next: Cell<Option<GcRef>>,   // 侵入式双向链表
    pub prev: Cell<Option<GcRef>>,
    pub generation: Cell<u8>,        // 0 / 1 / 2
    pub flags: Cell<u8>,             // TRACKED | REACHABLE | FINALIZED
}
```



* **只有&#x20;**`may_cycle == true`**&#x20;的类型进链表**（Python 的 track 语义）。int/f64/bool/None/ 不可变 String 永不进链表。

* 分代阈值默认抄 CPython：gen0 = 700，gen1 = 10，gen2 = 10（即 gen0 扫 700 次晋升、gen1 扫 10 次晋升）。

* 阈值可通过 `gc.set_threshold()` 调整。

### 5.3 算法：局部引用计数减法（不遍历全堆）



1. 取当前代链表为候选集 `S`。

2. 遍历 `S` 中每个对象，按 `gc_layout.ref_slots` 枚举其引用，对**落在 S 内**的被引用对象 `ref_count -= 1`（临时减，记日志）。

3. 扫描后 `ref_count > 0` 的对象 = 有外部引用，标 `REACHABLE`，并沿引用向外传播标记。

4. 剩下的 `ref_count == 0` 且未标 `REACHABLE` 的，构成回收环。

5. 对回收环：先跑 finalizer（阶段 1，可能复活），再真正释放（阶段 2），最后把临时减掉的 refcount 加回去（仅对存活对象）。

* 优点：不做全堆可达性分析，成本与候选集大小成正比。

* 前提：`gc_layout` 精确、refcount 可写（`Cell`，单线程无碍）。

### 5.4 "模块级开关" 的实际落地（修订 ADR-001 6）



* 模块不是对象所有者，无法 "按模块扫"。修订为**按类型**声明：类型注册时给 `may_cycle`。

* 模块注册类型时可整批声明 `may_cycle = false`，等价于该模块的类型全部 untracked（Python `gc.disable()` 的类型级版本）。

* 后果要在文档里说清：untracked 类型如果成环，**永久泄漏**。这由模块作者承担。

### 5.5 扫描源（roots）



* 当前 VM 的寄存器窗口

* 帧栈上的临时值

* 宿主句柄表（Rust 侧持有 `RuaObject` 时登记的 handle）

* 模块静态槽 / 全局表

### 5.6 宿主句柄（对应 ADR-001 8.6）



* Rust 侧从 VM 借出对象时，必须通过 `Handle`（带 owner token），Holder 析构时自动 `dec_ref`。

* 禁止把裸 `GcRef` 长期存进 Rust 结构体。

* 目的：等价于 `Py_INCREF`，防止 tracing 期间把仍被宿主引用的对象判死。

### 5.7 对外 API



```
gc.collect()          // 触发一次 full collection（gen0..2）
gc.count()            // 返回 { tracked, collected_total }
gc.disable() / gc.enable()
gc.set_threshold(a, b, c)
```



***

## 6. 线程模型（照抄 Rune 的三层）

### 6.1 三层结构



| 层    | 形态          | 说明                              |
| ---- | ----------- | ------------------------------- |
| 值    | `Rc` 引用计数   | 只在单线程内使用，`Value` 因此 `!Send`     |
| 编译产物 | `Arc<Unit>` | 可被多个线程共享，各线程各建 `Vm` 执行同一份指令     |
| 跨线程值 | `Shared<T>` | `AtomicUsize` 引用计数 + Mutex 内部可变 |



* `Vm` 是 `!Send`（默认）。

* `Vm::send()` 把在途执行体整体搬移到另一线程（对应 Rune 的 `VmSendExecution`，其 `unsafe impl Send`）。

* 编译一次、多线程多 `Vm` 复用同一 `Unit`。

### 6.2 后果（写进语言文档）



* 脚本内**没有共享可变全局变量**；要共享只能走 `Shared`，走 `Shared` 就有锁。

* FFI 绑定函数若被跨线程调用，线程安全由绑定方自己保证，编译器不管。

* 一个 `Vm` 同时只能在一个线程上跑，不存在 "多线程共享一个 Vm"。



***

## 7. 对象模型补充



* 固定布局对象：`size` 在 descriptor 里定死，字段偏移编译期算好。

* 运行时不支持增删字段；需要动态键值显式用 `Dict`。

* `Dict` 是唯一走哈希的类型。**值可以是任意 `Value`（含 object / array / dict）**，这点没有限制；限制在**键**：第一版只允许 `None / bool / int / string`。
  * 排除 `float` 的原因不是"存不下"，而是 `NaN != NaN`、`0.0 == -0.0` 但位模式不同，会让"哈希相等"与 `==` 相等不一致，查表结果不可预测。
  * 排除 `object` 的原因是需要用户自定义 `Hash`，而第一版没有 `Hash` trait。

* 继承：**第一版不做**。trait 承担接口复用，struct 之间无父子关系。

* **struct 构造用字面量 `Circle { r: 1.0 }`**（同 Rune）。理由：零新语法；固定布局要求全字段必填，编译期就能查漏字段；没有构造调用开销。需要参数校验时写工厂函数 `fn circle(r) -> Circle`，不额外造构造器语法。

* **编译器不生成任何构造函数**。对象创建的指令序列固定为：`NewObject descriptor` → 逐字段 `SetFieldConst/SetField`。因此：

  * 没有重载，多套构造 = 多个不同名的工厂函数（`circle_from_radius` / `circle_unit`）。
  * 字段**全部必填、全部可读**（第一版无可见性修饰）。
  * 代价：创建时无法强制不变量（`r >= 0`）。要强制需要"私有字段 + 构造器"，涉及可见性设计，属第二版。
  * 工厂函数返回类型标注为 `-> Circle` 时，后续字段访问仍是编译期偏移，与字面量构造无性能差异。



***

## 8. 指令与槽位（骨架，细节留给 ADR-003）



* 指令字 8 字节：`op: u8, a: u8, b: u8, c: u8, aux: u32`。


  * `a/b/c` 为寄存器槽号（单帧 ≤ 255 槽）或窄立即数。

  * `aux` 为常量表索引 / 跳转偏移 / 符号 id。

* 调用约定：`Call dst, func, arg_base, argc`，参数连续放在 `arg_base..arg_base+argc`。

* 第一版不使用 typed opcode（ADR-001 已定），算术走 kind 分派。



***

## 9. 实施顺序



1. **M0**：`Value` + arena + `Rc` 对象头 + `ClassDescriptor` 最小版；单测钉死 `size_of::<Value>() == 16`。

2. **M1**：lexer + parser（Rune 语法裁剪版）+ 诊断 + 行号映射。

3. **M2**：resolver（模块图、符号、trait 表、类型标注收集）+ 字节码生成；能跑 `1 + 2`、函数调用、struct 字段读写。

4. **M3**：GC gen0（减法算法）+ handle 表 + 错误栈。

5. **M4**：FFI 注册宏 + `Shared` + `Vm::send`。



***

## 10. 对 ADR-001 的修订对照



| ADR-001 原文                                    | 修订为                                                         | 原因               |
| --------------------------------------------- | ----------------------------------------------------------- | ---------------- |
| 2.4 "函数传参按名义类型匹配" + "有该字段就算" 并存               | 参数只认名义 + trait bound；结构匹配只用于字段读取；trait 优先                   | 两条规则会给出互相矛盾的答案   |
| 2.1 "类型链断裂即放行" vs 2.3 "`-> Player` 编译期拦 None" | 静态可证 → 编译期；链路断裂 → 运行时 tag 检查（见 3.4）                         | 原两条不能同时成立        |
| 2.4 "提供 i32/i64/f64 等与 Rust 对等类型"             | 只有 i64 + f64 + Number；窄类型仅 FFI 边界转换                         | 宽度矩阵膨胀，拖累热路径     |
| 第 6 节 "模块级可开关 tracing"                        | 按类型 `may_cycle` 声明（见 5.4）                                   | 对象可跨模块持有，模块不是所有者 |
| 2.2 "不做泛型"                                    | 保持不变；trait 不引入泛型                                            | —                |
| 8.1 "Value 三选一未定"                             | 定为 Rust enum，16 字节，kind (u8) + type\_id (u32) 两层（见 1.1/1.2） | 地基必须最早定          |
| 8.2 "ClassDescriptor 组织未定"                    | 见 3.3                                                       | —                |
| 8.4 "错误模型未定"                                  | 见 4.x：诊断列表 + RuaError，第一版无 try/catch                        | 满足 "定位到行" 即止     |
| 8.6 "RC 下循环检测如何按模块切换"                         | 见 5.4 / 5.6                                                 | —                |
| 第 9 节 "operators 未提及"（原文档虽写"运算符重载不做"，但与 trait 计划脱节） | 保留 6 个算术运算符，全部 trait 化（见 3.5）；不做 `__xx__` 魔术方法 | 用户明确要运算符重载，trait 是现成载体 |
| 第 9 节 "闭包捕获不做" | ~~不变~~ **变了一次**（ADR-082）：做了**按值快照**的捕获。帧"可整体 memcpy"这条仍成立，捕获槽和普通局部槽一样在帧里 | 为第二版 generator / async 留门 |
| 数字类型命名 `Int` / `Float` | 语言层 `int` / `float` / `number`（见 2.1） | 统一小写短名 |



***

## 11. 语法裁剪表（Rune → Rua）



| 特性                        | Rua 第一版            |
| ------------------------- | ------------------ |
| `use` 模块                  | 保留                 |
| `fn` / 匿名函数               | 保留（匿名函数**无捕获**）    |
| `struct`                  | 保留，固定布局            |
| `enum` + `match`          | 保留（`match` 是控制流主力） |
| `trait` / `impl`          | **新增**（Rune 无此特性）  |
| `if / while / loop / for` | 保留                 |
| `async` / `await`         | 第二版。第一版保留词法与语法位，编译期报 `not implemented`（见 3.6） |
| generator / `yield`       | 第二版，与 `async` 共用"可挂起帧"机制（见 3.6） |
| `stream`                  | 第二版。`stream` = 异步迭代器，依赖 `async`，跟着一起推 |
| 闭包捕获环境                    | 砍（ADR-001 已定）      |
| 泛型                        | 砍                  |
| 运算符重载                     | **保留**，trait 化：`Add/Sub/Mul/Div/Rem/Neg` 六个（见 3.5） |
| 魔术方法 `__xx__`             | 不做，全部换成显式内建 trait（见 3.5） |
| 继承                        | 砍                  |



***

## 12. 仍待拍板

1. `String` 表示：`Rc<str>` 不可变（拼接每次分配）vs COW 可变字符串。影响拼接密集场景性能。
2. `async` / `await` 第一版是"保留语法位 + 编译期报未实现"还是"词法层就不认"（倾向保留，成本只是两个关键字）。
3. **标准库最小集**：已拆到 ADR-003《标准库最小集》，本文件不再重复。
4. `Drop` 的回收时机细节：`drop` 在哪个线程上执行（若对象在 `Vm::send` 交接时死亡）。
5. `struct` **字段默认值语法**（`r: float = 0.0`，编译期填充、零运行时成本）是否需要。第一版按"全字段必填"实现，等有真实用例再加。

已定，不再待议：

* `struct` 构造 → 字面量 `Circle { r: 1.0 }`，**无构造函数**，多套构造走工厂函数（见 7 节）
* `Dict` 键集合 → `None / bool / int / string`，性能与安全优先（见 7 节）
* 数字类型命名 → `int` / `float` / `number`（见 2.1）
* 魔术方法 → 显式内建 trait（见 3.5）
* generator / stream → 第二版，跟随 `async` 的"可挂起帧"（见 3.6）



***

> 本文由设计讨论逐条落定，未实施代码验证；所有尺寸 / 阈值均为设计值，M0 需用单测钉死。