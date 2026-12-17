# 更新记录

## 未发布

三批：补标准库（写一个真工具会先碰到的东西，不是凑数）、wasm 落地、字段读的第一层。

### VS Code 插件 `rua-vscode` v0.1 与 JSON 诊断协议

- 新增独立扩展目录 `rua-vscode/`：注册 `.rua` 语言、TextMate 语法高亮、注释 /
  括号 / 自动缩进配置；纯 JavaScript、无运行时依赖、无构建步骤。
- 诊断后端可配置：默认运行 `rua check <file> --message-format=json`；宿主项目
  可在 `.vscode/settings.json` 中把 `rua.tooling.command` 指向自己的检查器 exe，
  由宿主注册自定义 `ExternalSymbols` 后复用 Rua 的分析 / 编译能力。
- 新增协议 v1（`rua-vscode/PROTOCOL.md`）：stdout 只输出单个 JSON 诊断对象
  （含绝对路径、1 起行列与结束位置、severity、message、notes、phase），stderr
  放日志；退出码 0 / 1 / 2 分别表示通过 / 有 error / 调用失败。
- `rua check --message-format=json` 实现该协议：统一收集模块图与 emit 阶段诊断
  （JSON 分支不重复加载模块图），支持跨文件诊断与 UTF-8 字符列宽。
- 插件侧：工作区信任保护（未信任不执行检查器）、超时终止、stdout 4 MB 限制、
  AbortSignal 取消、跨文件 Problems 诊断、状态栏摘要、输出面板与手动重查命令。
- 验证：`cargo test -p rua-cli`（含 JSON 转义与多行 / 中文位置测试）与
  `npm test`（11 条 Node 测试：模板展开、协议校验、进程超时 / 取消 / 限额）通过。

### 编译期常量 `const`（ADR-096）

- 语法：`const NAME: T = 表达式;`，支持 `pub const`；必须写显式类型。
- 语义：只做编译期只读常量。初始化表达式在分析阶段求值并按使用点内联成
  字面量，不占 VM 槽位、不进根表、不产生运行期初始化代码；支持标量
  （`int` / `float` / `bool` / `string` / `None`）、对其他常量的前向引用、
  纯运算（算术、比较、逻辑、位运算、字符串拼接）及 `match` 常量模式。
- 检查：溢出、除零、循环依赖、类型不匹配、非常量表达式（函数调用、闭包、
  容器 / 对象构造、控制流、字符串插值）都在分析阶段报错；`int → float`
  作为唯一隐式常量转换。局部函数内 `const` 暂不支持。
- 模块：复用现有可见性规则，支持 `mod::CONST`、`use` 别名和跨模块依赖；
  模块图先用不动点预求值跨模块常量，再进入正式分析，覆盖依赖 / 内联子模块 /
  祖先链三个方向。
- 编译器通过分析层记录在 `TypeTable` 的 span → 常量值表内联，不重复做
  名字解析；闭包与字符串插值内的常量同样生效。
- 兼容性：`const` 成为保留关键字（不再能当标识符）；没有可变全局 `static`，
  `Drop` / GC finalizer 仍按计划暂缓。

### 闭包支持 `return` 与 `void` 返回标注

- 闭包体里的 `return` 现在按闭包自己的返回类型检查，不再误用外层函数的返回
  类型；未标注闭包会合并尾表达式和所有 `return` 的值类型推导返回类型。
- 以 `return` / `panic` 等 diverging 表达式结尾的块在静态推导里保留 `Never`，
  修复 `|x| -> int { return 0; }` 被误报为 “body inferred as `None`”。
- `void` 作为 `None` 的别名加入内建类型：`-> void`、`-> None` 与省略返回
  标注等价；`return;` 可以合法退出无返回值闭包 / 函数。
- 编译器为闭包注入自己的 `ret_ty` / `?` 契约，`return` 分支的数值提升与
  具名函数一致。

### 跨 Rust 对象协议：`ScriptObject<T>` + `ScriptView<'a, T>`（ADR-095）

宿主以前只能拿单次调用内有效的临时适配器 `RuaObj`；脚本对象要挂到实体 /
组件上跨调用保存，只能手写 `ScriptRef` + `release_object`。现在正式协议是：

- **`ScriptObject<dyn Trait>`**：长期根化句柄。`Clone` 共享同一个根，最后
  一个副本 `Drop` 时把释放请求投递给 VM，下一次 `collect` / pin 安全点回收；
  句柄不存 `*mut Vm`，可放进组件 / 场景表。宿主函数参数写成
  `ScriptObject<dyn Trait>` 时宏自动 pin 并校验接口，`any` 绕过静态检查的
  非对象 / 缺接口对象分别在挂载时报 `TypeMismatch` / `TraitNotImplemented`。
- **`ScriptView<'a, T>`**：一次 `&mut Vm` 借用内的临时类型化视图，
  `ScriptObject::bind(&mut vm)` 取得；通过 `Deref` 复用 `RuaObj` 的 trait
  实现，超 trait 也能闭合，方法调用仍走既有 `call_nested`。
- 根表槽位带 generation、VM `owner` 与 unit epoch：热重载 `attach_unit` 后
  旧句柄统一报 `StaleObject`；旧 epoch 的释放请求不会误释放新产物复用的槽；
  跨 VM 使用同样报 `StaleObject`。`ScriptRef` 降为 `pub(crate)` 内部凭证，
  不再要求宿主手动释放。
- 兼容性：`impl Trait` / `Box<dyn Trait>` / `&dyn Trait` 宿主参数仍走临时
  `RuaObj`，脚本侧类型串与静态检查不变；新增 `#[rua::interface]` 的
  `RuaInterface::SCRIPT_NAME` 与 `ScriptObject<dyn Trait>` 参数映射。
- 边界：宿主函数返回值暂不自动映射成 `ScriptObject`（需脚本传参或宿主
  `pin_object_as`）；`ScriptObject` 不是 `Send`/`Sync`；释放是延迟到安全点的。
- 验证：`rua/tests/bind_persist.rs` 6 条协议测试；全量 workspace 测试通过。
- 给 StarfishEngine 的第 3 层接入说明见
  `others/Rua-跨Rust对象协议-Starfish接入测试.md`。

### 闭包体融合：`map` 不再按元素付调用开销

`hs.map(|h: Counter| -> int { h.get() })` 以前每个元素开一次帧、进一次解释器。
现在 `Vm` 看闭包的字节码形状，认出"一串方法调用"就整批驱动（ADR-088）。

20 万元素、release、同进程同批量，只差一个 `+ 0`（有它就回退）：

| | 逐元素 | 融合 |
| :-- | --: | --: |
| `hs.map(\|h\| h.get())` | 262–288 ns/元素 | **33–37 ns/元素**（~8×） |
| `ss.map(\|s\| s.len())` | 253–266 ns/元素 | **62 ns/元素**（~4×） |
| `xs.map(\|x\| x.abs())` | 217–229 ns/元素 | **27 ns/元素**（~8×） |
| `ps.map(\|p\| p.hp)`（字段读） | 234 ns/元素 | **43 ns/元素**（~5.5×） |
| `ps.filter(\|p\| p.alive)` | 265 ns/元素 | **51 ns/元素**（~5.2×） |
| `xs.reduce(0, \|a, b\| a + b)` | 178 ns/元素 | **23 ns/元素**（~7.6×） |
| `ps.sort_by(\|p\| p.hp)`（含排序） | 397 ns/元素 | **194 ns/元素**（~2.0×） |

**能用在哪由一条函数决定**：`Vm::receiver_type_name` 给出"这个值的方法在哪张表里"，
解释器路径与融合路径共用它。所以句柄、值投影（`#[rua::ty]` + `#[rua::impls]`）、
`string` / `int` / `float` 都能融合，而 `array` / `dict` 的方法在 VM 里、不在那张表里，
不参与。宿主新增一个类型不需要为融合写任何东西。

**字段读是同一套机制的另一半**：`ps.map(|p: P| -> int { p.hp })` 走 `GetFieldDyn`，
判据是"元素是对象 + 整批同 `desc` + 字段存在"，**不需要宿主方法表** —— 脚本自己的
struct 就能用，字段下标从每元素一次线性扫描变成每批一次。

`map` / `filter` / `for_each` / `sort_by` / `flat_map` 五个内建共用同一个批量内核，
差别只在收集方式：`map` 收结果、`filter` 按结果真假收元素、`for_each` 全丢、
`sort_by` 收键再排、`flat_map` 拼平。`for_each` 是这一批新加的（只要副作用的 `map`
以前得写 `let _ = xs.map(...)`）。

`reduce` 走**折叠内核**：闭包有两个参数，计划里多一条折叠算子，`|a, b| a + b` 这种
求和从 178 ns/元素降到 23 ns/元素。算术语义不在内核里 —— 它调的是解释器执行 `Op::Add`
用的那条 `Vm::arith`，所以整数溢出、除零、字符串拼接的报错与位置全都一致；
`acc.hp + p.hp` 这种"累积值自己也参与运算"的两条数据流不认，回退。

闭包里可以有多条调用，一趟干几件事：`hs.map(|h| -> int { h.damage(10); h.get() })`
扣血、读血、返回读到的值，63 ns/元素。**实参可以带捕获**（`h.damage(dmg)`）——
捕获在整批里不变，批量内核读一次、每元素复用。带算术 / 分支 / 局部变量、或者链式访问
（`e.pos.x`）的照样回退到逐元素路径，**结果逐位相同，只是慢**；值投影被脚本自己的同名
`impl` 覆盖时也不融合。

融没融用 `rua disasm` 看 —— 每个 `__lambda_*` 旁边一行结论，末尾给"N 命中 / M 回退"。
`rua-aot build` 的 `skip` 行下面也补了一行：这个闭包没编成机器码，但会被批量路径接管
（否则读报告的人只看到一堆 `skip`，会以为那里是性能黑洞）。判定与 VM 共用
`rua_bytecode::fuse::analyze` 一份代码；宿主侧 `vm.fused_runs` 是计数器。

**回退路径也顺手快了一截**：内建方法每元素调一次 `run_nested`，实参从 `Vec<Value>`
改成 `&[Value]` —— 一批 20 万元素原来是 20 万次堆分配。同 session 交替跑改前/改后
两个二进制的 A/B：句柄回退 299 → 252 ns/元素、`int` 246 → 197、字段读 256 → 204
（−14~20%），融合路径两边数字一致（说明不是测量漂移）。不融合的那条路只会更快，不会更慢。

顺带说两个**试过但没做**的：内建方法改成整数 id 分派（实测那几个 microsecond 落在
噪声里，且按 `SymbolId` 缓存跨 unit 不成立）、`call_host` 缓存已解析的宿主函数
（按名字哈希只占个位数十纳秒，而缓存失效要处理 `register` 与换 unit）。理由都写进
ADR-088 §5 了。

### 对象字段内联：整批读字段快一倍多

融合（ADR-088）把调用开销从 275 ns 压到 33–43 ns 之后，剩下最贵的不是指令，是内存：
每个 `Object` 的字段原本是一块**独立的堆缓冲**，`ps.map(|p| p.hp)` 访问 20 万个对象
就追 20 万次指针，几乎每个元素一次 cache miss。

`crates/rua-vm/examples/bench_layout.rs` 先量了这件事（不含 VM，只读 `fields[0]`）：
堆上 12.8 ns/元素，内联 5.5 ns/元素。换掉之后（ADR-089）：

| 场景 | 改前 | 改后 | 差 |
| :-- | --: | --: | --: |
| `ps.map(\|p\| p.hp)` 融合 | 94.8 ns/元素 | **42.1 ns/元素** | 2.25× |
| `ps.map(\|p\| { p.hp; p.hp })` 回退 | 247.6 ns/元素 | **165.5 ns/元素** | 1.50× |
| `ps.sort_by(\|p\| p.hp)`（含排序） | 224.8 ns/元素 | **144.7 ns/元素** | 1.55× |
| `hs.map(\|h\| h.get())` 句柄 | 66.7 ns/元素 | 65.5 ns/元素 | 不动（对照组） |

句柄那条一个数字都不动是对的 —— 句柄不是 `Object`。**回退路径也快了 1.5×**，因为
内联字段对所有读字段的代码生效，不只融合内核。

4 个字段以内内联、更多的照旧走堆；对外仍是 `&[Value]`（`Deref`/`DerefMut`），
34 处访问点一行没改。

### `column<P>`：按列存的容器，整批读字段 3.7 ns/元素

融合（ADR-088）把"怎么跑"的成本拿掉、字段内联（ADR-089）把"对象自己"的成本拿掉之后，
剩下的是**数据怎么摆**：`ps.map(|p| p.hp)` 在行式数组上要按每个对象约 96 字节的步长
走 20 万次（19 MB 流量），而它要的只有 `hp` 那一列（1.6 MB）。

`column<P>` 按列存，读一列就是顺着连续内存走：

```rua
struct P { hp: int, mp: int }
let c: column<P> = ps.to_column();
let hps = c.map(|p: P| -> int { p.hp });
```

| 场景 | 每元素 |
| :-- | --: |
| `c.map(\|p\| p.hp)`（列式） | **3.7 ns** |
| `ps.map(\|p\| p.hp)`（行式 + 融合） | 36.8 ns |
| `let p = c[i]; p.hp`（逐行读） | 288 ns |

**3.7 ns 比最初的逐元素路径（275 ns）快 74 倍**，也已经贴到"3.2 MB 顺序拷贝"的量级。

代价必须一起说：**`c[i]` 读出来是拷贝，改它不回写**（`c[0] = p` 才写回去）；
随机取一行改一个字段时列式比行式贵约 7 倍。按访问模式选，不是"列式更先进"。

方法：`len` / `push` / `to_array` / `to_column` / `map`（只有"只读一个字段"走列式快路径）
/ 其余（`filter` / `reduce` / `sort_by` / `flat_map` / `for_each`）先 `to_array()` 再走原路 ——
**结果逐位相同**，这是"能写什么不该取决于容器"的同一条规矩。

实现上**编译器一条指令都没改**：`ArrayGet` / `ArraySet` / `ArrayLen` 本来就在 VM 里按值的
种类分派，加一个 `Value::Column` 分支就够了，JIT / AOT 调的是同一个 `op_array_get`。

**空列**：`let c: column<P> = [];`。空列没有行，形状取自标注而不是值 —— 编译期编成一条
`NewColumn(desc)`，之后 `push` 照常按列组自己的类型校验。`[].to_column()` 仍然报错：
"按现有行翻"和"按类型新建"是两件事。

### `column.update`：列的就地字段更新与批量条件分支（ADR-094）

`column<P>` 之前只有"整批读字段"的快路径（`c.map(|p| p.hp)`）；整批**写**
一个字段没有对应写法：`c.for_each(|p| { p.hp = ... })` 改的是行拷贝、写回
静默无效，`c.map(|p| p.hp - 10)` 要自己写回 `c[i]`。现在补上显式的写回原语：

```rua
c.update(|p: P| { p.hp = 100 });        // 重置
c.update(|p: P| { p.hp = p.hp - d });    // 减血（d 是捕获）
c.update(|p: P| { p.hp -= d });          // 复合赋值脱糖后同形
c.update(|p: P| { p.hp = p.hp * 2 });    // 乘系数
// 批量条件分支：同一趟逐行判、只改命中的行
c.update(|p: P| { if p.hp > 100 { p.hp = 100 } else if p.hp < 0 { p.hp = 0 } });
c.update(|p: P| {
    match p.kind {
        1 => { p.hp = p.hp - d },
        2 => { p.hp = 100 },
        _ => { p.hp = 0 },
    }
});
c.update(|p: P| { if p.hp <= 0 { p.hp = 0; p.alive = false; } });
// 短路条件与条件里的简单算术
c.update(|p: P| { if p.hp > 0 && p.mp > 0 { p.hp = p.hp - d; } });
c.update(|p: P| { if p.hp - d > 0 || !p.alive { p.hp = 0; } });
```

判定是纯函数 `fuse::analyze_update`：对闭包字节码做一次很小的抽象解释，产出
顺序步骤表 `UpdatePlan { steps }`：`Action`（无条件单字段更新，可多步依次写
多个字段）与 `Branch { arms, otherwise }`（`if / if-else / else-if / 连续 if`
与 `match` 字面量臂 lowering 后都摊平成"顺序试探臂 + 兜底"）。条件支持字段
`Eq/Ne/Lt/Le/Gt/Ge` 常量/捕获/字段、bool 字段、`!` 取反；`&&` / `||` 按字节码
的短路跳转（`JumpIfNot` / `JumpIf` 指向合并点）用 pending 栈做符号合并，还原
成 `And` / `Or` 树（支持任意嵌套、括号分组与 `!(a || b)`），求值时保持短路（左边
定胜负不求值右边，右边除零不触发）；条件一侧还可以是简单算术
（`CondValue::Arith`，如 `p.hp - d > 0`、`p.hp - d > p.mp + 1`、`p.hp - d * 2 > 0`、
`0 < p.hp - d`，嵌套上限 16 层），也允许 `d != 0` 这类标量守卫比较。`Arg` 新增
`Bool(bool)` 接住 `LoadBool`（`p.alive = false`）。识别出来直接改 `Vec<Value>`，
**不造对象、不开帧**；单步无条件仍是整列紧循环，分支先预解析（字段→列号、
`Arg`→`Value` 每趟一次、算术成节点树）再逐行判，直接取值的比较借值不克隆，
整数算术走 checked 快路，溢出 / 除零 / 浮点 / 字符串 / 其它类型交回 `Vm::arith` /
`Vm::compare`（报错文案与逐行解释一致）。认不出的形状（分支里嵌分支、条件里的
函数调用 / 链式访问、闭包里有 `return`、跨字段赋值 `p.hp = p.mp`、字段在右的
算术等）回退逐行拼对象 → 跑闭包 → 写回整行，**语义等价**。

**条件执行快路径**：分支进行循环前把条件再编成扁平的"原子测试 + 跳转"程序
（`CondProgram::Single / And2 / Or2 / Multi`），动作预分派成
`FastAction::Assign / ArithInt / Slow`；逐行 `eval_cond_prog` 只返回三态小枚举
`CondFast::{True, False, Slow}`，热路径不再每行递归调用 `eval_cond`、不返回
含 `String`/`Vec<Frame>` 的大 `Result<bool, RuaError>`、不构造临时 `Value`；
`&&` / `||` 在 `And2`/`Or2` 里内联短路、`Multi` 里用跳转线程，仍保持右边除零
不触发。整数常量子式（如 `d * 2`）编译期折叠（溢出/除零不折，留给慢路径报错）；
非整数比较 / 深层算术 / 条件算术溢出除零按行回退到原 `eval_cond` 递归树，
报错与语义一字不差。`Single`/`And2`/`Or2` 形态让分支预测器每行都走同一路径。

基准（release，20 万行，`bench_fusion column_update`，同轮跑三次）：

| 路径 | 每行 |
| :-- | --: |
| `c.update(\|p\| { p.hp = p.hp - d })`（列内核，无条件） | **~7.5 ns** |
| `c.update(\|p\| { if p.hp > 0 { p.hp = p.hp - d } })`（列内核，单条件分支） | **~10–12 ns** |
| `c.update(\|p\| { if p.hp > 0 && p.hp - d > 0 { p.hp = p.hp - d } })`（列内核，短路+算术） | **~15–17 ns** |
| 行式数组 `ps.for_each(\|p\| { p.hp = p.hp - d })`（共享对象、逐元素解释） | 100–125 ns |
| 行式数组 `ps.for_each(\|p\| { if p.hp > 0 { p.hp = p.hp - d } })` | 145–195 ns |
| `c.update` 嵌套 `if`（回退：逐行拼对象 + 解释 + 写回） | 357–440 ns |

同轮条件拆分基准（切换版本对照，ns/行）：单比较恒假 10.9→6.5，短路 `&&`
左假 16.0→6.6，字段-字段 12.9→9.0，单侧算术条件 27.9→10.7，两侧算术条件
39.5→14.3，`&&`+算术动作 15.8→7.5；条件分支整体降到与无条件更新同量级附近。

命中信号：`vm.fused_runs` 加一；`rua disasm` 在 `analyze` 判否后会再试
`analyze_update`，命中就报
`可融合（仅 column.update 就地更新）：if hp <= 常量 { hp = 常量; alive = false }`，
末尾多一行"列就地更新：N 个形状命中"（不混进"闭包融合"命中数）。
新增 `crates/rua/tests/column_update.rs` 39 条（含字符串条件慢路径、深层算术
慢路径、条件运行期溢出 / 常量折叠溢出报错 4 条），记录见
`others/Rua-ADR-094-列就地更新.md`。

### 修：编译期去平方（常量池去重 + 函数表共享，ADR-092）

复盘时发现 `emit` 阶段随函数数呈平方增长，定位到三处：

- `ConstantPool::push` 用线性扫描去重，池子涨到几千常量时每个新插入都全表扫一遍；
  加一张 `HashMap<ConstKey, u32>` 索引（`Float` 落 `to_bits()`，`0.0` / `-0.0` 与
  NaN 的口径不变）。`push_raw` 哨兵槽与 `set` 回填槽的语义原样保留。
- 每个函数 job 都把全程序函数表 `by_module` 整张克隆一份；改成 `Arc` 共享，
  每 job 只增引用计数，不复制表。
- 本模块可见名 `visible`、本模块方法表 `methods` 同样每 job 克隆全集；改成
  `Arc` 写时复制 —— 没有祖先链 / import 插入时直接读基底，要插才 `make_mut`。

实测（release，单文件，min-of-5）：2000 个函数的 `emit` 从约 2.3 s 降到十几毫秒
量级，曲线从翻倍 ×4 回到线性；空函数体的同档脚本更低（约 4 ms）。运行期行为
与产物逐位不变，只动编译期查表方式。

### 记一笔：融合内核与 GC 的隐性契约，现在有测试钉着了

`run_fused` 的 `out` / `buf` 是 Rust 堆上的 `Vec<Value>`，**不在 GC 根里**。它现在
不悬垂，靠的是三条同时成立：`collect()` 只在解释器主循环的两条指令之间调用；融合
内核是在一条 `CallBuiltin` 的处理中间跑完的，回不到那个安全点；内核体内没有
`GcCheck`。缺一条，`out` 里已经算好、还没交给栈槽的值就会被静默收掉 —— 读到空串
或 `None`，不报错，最难查的那种。

新增 `crates/rua/tests/fuse_gc.rs`：批内分配 5000 个字符串跨过
`DEFAULT_GC_THRESHOLD`(4096)，然后验首尾两个元素的值。把安全点临时加进内核循环
验证过这条测试的灵敏度 —— `tags[0]` 立刻从 `"node-0"` 变成空串。`run_fused` 的
文档注释里也写清了"要加安全点，先把 `out` / `buf` 登记成临时根"。

### `string::count`：数出现次数，不分配

`split("x").len()` 会为每一段造一个 `String` —— 18 MB / 30 万行的文本就是 30 万次
分配。`count` 只在原串上扫一遍，两种写法都可用（`string::count(s, p)` / `s.count(p)`）。

实测（`bench/README.md`「2026-12-08 零分配原语」）：数行那一步 119 ms → 27 ms
（4.4×），`wc` 类负载对 CPython 从"慢 5×"缩到 1.4×（扣掉进程启动）。**归因被证实了
—— 差的是原语，不是执行速度。**

空 `part` 给字符数，和 `split("")` 的段数一致：同一个问题不该有两个答案。

### `array.reduce` / `array.flat_map`

- `reduce(init, f)`：`f(累积, 元素)`，累积值可以和元素不同类（`["a","b"].reduce("", …)`
  是 `string`）。空数组直接给 `init` —— 不需要"没有初值"的重载，而初值同时定下了
  结果类型。
- `flat_map(f)`：函数返回数组，结果拼成一条。`lines.flat_map(|l| l.split(","))`
  比 `map` + 展平少造一层中间数组。

### `dict.entries` / `dict.merge`

- `entries()` 给 `[[键, 值], …]`（插入序）。没有元组，一项就是两元素数组。
  `keys` / `values` 分开取要求两边按下标对齐 —— 中间只要 `remove` 过一次，
  那个假设就悄悄错了；成对导出把"同一项"交给运行时保证。
- `merge(other)` **原地**把 `other` 写进来，同名以后者为准，返回 `None`。
  和 `push` / `sort` / `insert` 同一个约定（容器方法一律原地改，不让调用点猜）。
  键值类型都已知时逐项验能赋进去，`dict<string, int>` 里合并 `dict<string, string>`
  是编译错误。

### 修：关掉 `io` 之后 `rua-std` 编不过

`install_io` 少了 `#[cfg(feature = "io")]`，它调的 `io_err` / `rename_refuses_dir_target`
/ `strip_utf8_bom` 都在 feature 后面 —— 于是 `cargo check -p rua-std`（不带 `io`）
一片 `E0425`。**所有测试和 CLI 都开着 `io` 跑，这个组合从来没人编译过。**

"关掉文件能力"正是这个 feature 存在的理由（ADR-037），现在 `cargo check -p rua-std`
和 `--features io` 两条路都干净。

### 记一笔：加一个内建方法要同步四处

这次加 `count` 时踩了：`compile_graph` 的 `BUILTIN_METHODS` 符号预登记、分析器的
`ExternalSymbols::builtin_methods`（`declare` 填）、分析器的 `container_method`
复述表（数组/字典）、VM 的 `array_method` / `dict_method`。漏了第一处就是
"分析过了、编译说 `string` 没有方法 `count`"，而且错误点离真正原因很远。

### 新 crate：`rua-wasm`（wasm32-unknown-unknown 能跑了）

`doc/05` 里那句"wasm 有三处运行期障碍、16 处 `HashMap::new()` 启动即崩"是推测，
被实测推翻了 —— 六个内核 crate `cargo check --target wasm32-unknown-unknown`
零错误。真障碍只有两类**能力错配**，都不在内核：

- `std::time` 编得过、`Instant::now()` 运行 panic → 关 `std-time`；
- 文件系统编得过、运行时没有文件 → 源码走 `MemoryLoader`，生产走 `.ruab`。

`crates/rua-wasm` 就是补这层胶水，五个导出：`rua_alloc` / `rua_run`（吃源码）/
`rua_run_image`（吃镜像）/ `rua_out_ptr` / `rua_out_len`。node 里与原生 CLI
逐条对拍（整数循环、递归、标准库、容器、多模块镜像、退出码、错误路径）全部一致。

两种形态的体积（`opt-level=3` + thin LTO）：带前端 **1198 KB**，关掉 `source`
feature 只剩镜像入口 **437 KB** —— 差的 761 KB 就是整个前端。生产该用后者。

顺手抓到三件只有上 wasm 才会暴露的事：

1. **`rua-analysis` 自己也在用 `Instant::now()`** 做分项计时（`parse_ns` /
   `collect_ns` / `analyze_ns`），那是内核算不了 feature，于是改成 `Clock`：
   非 wasm 真计时、wasm 上恒 0，按目标平台在**编译期**决定。加 feature 是最后
   手段 —— `rua-std` 的 `io` 已经证明"关掉才编得过"的组合没人记得测。
2. **`Vm::set_output` 的回调拿到的是一段、不含换行**，`println!` 那个 `\n` 只有
   走 stdout 才补。8 处现有调用方都自己补了，但文档没写 —— 补上，否则下一个换
   sink 的宿主必然让整段输出粘成一行。
3. **镜像的入口名是 `<crate>::main`，crate 名取自源文件名**（`rua export demo.rua`
   → `demo::main`），不能写死 `main::main`。

### 字段读写：静态类型确定时编成「类型 + 下标」（第一层）

`p.x` / `p.x = 1` 以前一律走 `GetFieldDyn` / `SetFieldDyn`，运行期按**名字**在
descriptor 的字段表里线性扫。现在接收者类型静态确定（`let` 变量、参数、构造
表达式）就编成 `Op::LoadField`（`0x66`）/ `Op::StoreField`（`0x67`），指令自带类型
下标与字段下标，运行期只剩边界检查 + 一次 `ptr::eq` 校验。

**对象表示没动**（还是 `Vec<Value>`），所以省下的只有那次名字扫描 ——
`bench/README.md`「2026-12-08 字段读」实测（8 字段结构体，读 / 写各 200 万次）：

| 侧 | 每次读省 | 每次写省 |
| --- | --- | --- |
| 解释器 | 5.3 ns | 测不出（噪声内） |
| AOT | 2.6 ns | 2.65 ns |

**收益跟字段数成正比** —— 名字扫描的代价就是字段数。2 字段时读每次只省 0.8–1.8 ns。
ECS 的组件在 6–10 字段这一档，落在 8 字段那行。

读和写的数字不对称（解释器侧写没人省）：同一份布局、同一个判据，但解释器里写
字段的成本压在 `objects.get_mut` 与写回那一格上，扫描占的比例小得多。**这恰好是
"读写要分开量"的例子**——拿读的结论去推写会错。

**真正的一条 `mov` 要等第二层**：字段内联进对象、偏移固定、`Object` 的
`Vec<Value>` 换成打包布局。这一层只是先把「(类型, 字段名) → (类型下标, 字段
下标)」这一步从运行期挪到编译期。

### 修：字段读拿不到接收者类型

`ExprKind::Field` 原来只从 `expr_tys`（槽 → 类型）取接收者类型。但接收者常常
命中 `operand` 快路径 —— `p` 是个变量时直接返回变量槽、什么都不写进
`expr_tys` —— 于是类型恒为 `None`，`LoadField` 一条也发不出去，**编译通过、
值也对，只是白丢静态下标**。

变量槽的类型要反查声明：`slot_ty` 比 `expr_tys` 多两条腿（参数槽反查
`slot_types`、构造表达式靠 `static_ty_of`）。同一个文件里 `Add` 早就是这么查的，
字段读漏了这一步。修完参数、`let` 变量、`T { … }.x` 三种接收者都发得出去。
### 记一笔：加一条指令要同步的地方比想象的多

`LoadField` 加完、解释器 651 条测试全绿、`rua disasm` 也确认发出来了 —— AOT
侧 `dot` 却从 47 ms 变成 174 ms。

原因是 AOT 有一张**支持指令面白名单**（`rua_codegen::supported`）：函数体里只要
有一条指令不在里面，**整个函数**都不编机器码、退回解释器。输出仍然正确，只是
慢好几倍，而且不会有任何提示。白名单漏了 `LoadField`。

这类"漏了不报错、只是静默变慢"的表最难发现，所以补了两条护栏
（`crates/rua-aot/tests/static_fields_supported.rs`）：

1. `LoadField` / `StoreField` 必须在 `supported()` 里；
2. 一个含字段读写的探针必须被判成可编 —— 断言之前先断言它里面**确实**有这两条
   指令，否则这条测试会悄悄退化成什么都没测。

### 修：`rua bench` 的预热轮没装标准库

预热那一轮是 `Vm::new().run(...)`，没有 `std::install` —— 于是**任何用 `std` 的
脚本**（`math::sqrt`、`thread::spawn`、`io::read_all`）都在这里报
"宿主函数 `X` 没有注册（`Vm::register`）"。那条错误看起来像脚本写错了，实际是
这个脚本根本量不了，而且预热轮跑的东西和正式轮不一样，读出来的数也没有意义。

补上 `install` + `attach_unit`（和正式轮同一套装配），并加一条 CLI 回归测试
（`bench_warms_up_with_the_standard_library_installed`，脚本里直接 `thread::spawn`）。

### 记一笔：ECS 多线程的账（实测，未改代码）

问"ECS 多线程怎么解决"，先量了三件事，结论推翻了一个直觉：

| 量什么 | 结果 |
| --- | --- |
| 16 核分段并行（3200 万次纯计算） | 10.34×，结果与串行一致 |
| 一次 `spawn` + `join`（空任务） | 48 µs，其中 `std::install` 19 µs、线程唤醒约 28 µs |
| `Wire` 传 8000 个组件值（一来回） | 291 µs，36 ns/元素 |

拿 1000 实体 × 8 组件算一帧：串行 680 µs，而 **8 段并行 + `Wire` 是 760 µs** ——
并行省下的 595 µs 被 384 µs 的固定开销和 291 µs 的搬运吃回去还倒亏。

所以 ECS 多线程的前置条件不是"加线程"，是两条通道：**`bytes`（把 36 ns/元素
压成一次 memcpy）** 和 **worker 常驻 VM（把 48 µs 压到约 10 µs）**。两条都到位，
同一帧落到 171 µs（约 4×）。顺序不能反 —— 先做并行优化只是把慢的地方搬家。

数字留在 `bench/README.md`「2026-12-08 ECS 多线程」，探测脚本是
`crates/rua/tests/probe_costs.rs`（`--ignored --nocapture`，必须 `--release`：
debug 下 `install` 是 144 µs，比 release 慢 7 倍）。



`LoadField` 加完、解释器 651 条测试全绿、`rua disasm` 也确认发出来了 —— AOT
侧 `dot` 却从 47 ms 变成 174 ms。

原因是 AOT 有一张**支持指令面白名单**（`rua_codegen::supported`）：函数体里只要
有一条指令不在里面，**整个函数**都不编机器码、退回解释器。输出仍然正确，只是
慢好几倍，而且不会有任何提示。白名单漏了 `LoadField`。

这类"漏了不报错、只是静默变慢"的表最难发现，所以补了两条护栏
（`crates/rua-aot/tests/load_field_supported.rs`）：

1. `LoadField` 必须在 `supported()` 里；
2. 一个含字段读的探针必须被判成可编 —— 断言之前先断言它里面**确实**有
   `LoadField`，否则这条测试会悄悄退化成什么都没测。

## 0.4.0 — 2026-12-08

这一版是**映射模型收口**。宏系统从"把一个类型摊平给脚本看"变成两条完整通道：

- **值投影**（`#[rua::ty]`）—— 数据。可 Clone、没有资源所有权的类型（`Vec2`、
  `Config`）摊成一条记录，脚本侧看到的是值。
- **引用语义**（`#[rua::handle]`）—— 身份。有 `Drop`、可能不可 Clone 的类型
  （`File`、`TcpStream`、连接池）只递一个 16 字节的 `GcRef`，宿主和脚本指向同一个
  对象。

两条通道共用同一套方法导出宏（`expand_impls_as` + `SelfMode`），脚本名必须不同
（同名撞 `E0428`）。到这儿概念定了，后面主要是维护和补标准库。

0.3.0 打 tag 之后补的几批：trait 那半边（外部 trait impl、`#[rua::impls]` 收 trait
impl）、`#[rua::ty]` 那两条缺口（容器字段、外部类型免声明）、引用语义 `Kind::Host`
的主体，以及它的收尾（相等性、句柄进 `Option`/容器/字段、跨 VM 拒绝、错误文案分叉）。

### 容器字段：`Vec` / `HashMap` / `BTreeMap`

`#[rua::ty]` 的字段以前只能是标量、`String`、`Option`、`Result` 和别的
`#[rua::ty]` 类型 —— `Vec<i64>` 直接撞 `E0277: Vec<i64>: RuaTy`。补上三组 impl：

| Rust | 脚本 |
|---|---|
| `Vec<T>` / `VecDeque<T>` | `array<T>` |
| `HashMap<String, V>` / `BTreeMap<String, V>` | `dict<string, V>` |
| `Option<T>`（容器里也能用）、`i64` / `f64` / `bool` / `String` | 标量位递归 |

递归自动成立：`Vec<Vec<Item>>`、`HashMap<String, Vec<Item>>` 不用额外写映射。
键写死 `String`（脚本 dict 的键就是 string），`HashMap<i64, _>` 编译期就过不去。
`Vm` 加了 `host_dict` / `host_dict_get`，与既有的 `host_array` / `host_array_get`
对称。

**`dyn` 仍然到不了这里**：`RuaTy: Sized`，trait object 不是 `Sized`，而且它要的是
"身份"不是"字段表"。那是 `Kind::Host` 的地盘，值投影到此为止。

### 外部类型不用脚本再声明一份 `struct`

`#[rua::ty]` 的字段表以前只到分析器为止：编译期的 `ClassDescriptor` 仍然只从脚本
源码里造，脚本不写一份 `mod demo { struct Vec2 { … } }` 就直接报「未知类型 `Vec2`」。
字段名和字段类型宿主明明已经给过一遍，脚本还得抄一遍，两处不同步就是运行期读到
错位的字段。

`Compiler::with_externals(&ext)` 把这份字段表交给编译器，由它按脚本对象的同一套规则
合成 descriptor：偏移按声明顺序、每字段 16 字节、`size = 字段数 × 16`、
`layout_hash` 与脚本 struct 同一个算法。于是：

```
fn main() -> float {
    let v = demo::Vec2 { x: 1.0, y: 2.0 };   // 没有 struct 声明
    v.scaled(3.0).x
}
```

- 只补**脚本里没有**的名字：脚本自己声明了同名 `struct` 就以脚本为准。
- 分析器与编译器必须吃同一份 `ext` —— 只给编译器，脚本那边连类型名都认不得。
- 方法表留空是对的：宿主方法不在 `Unit.functions` 里，运行期由 `Vm` 的
  `type_methods` 接住，编译期走 `is_host_method` → `CallMethodDyn`。
- 语义没变，还是**值投影**：`to_value` / `from_value` 按字段拷，脚本内部对象共享
  可变（与脚本 struct 完全一致）。真正的"引用语义宿主对象"需要 `Value` 加一个
  `Kind::Host`，那是动 ABI 的事，另立一版。

### trait 名也带模块前缀

`#[rua::module]` 里的 `#[rua::interface] trait Codec` 现在导出成 `demo::Codec`，
和 `#[rua::ty]` 的 `demo::Vec2` 对齐。两个模块各导出一个 `Codec` 不再互相覆盖，
脚本侧各 `impl` 各的。

脚本引用这套名字要经过 `use`：`use demo;` 之后写 `demo::Codec`，或
`use demo::Codec;` 之后写裸 `Codec`。`demo` 是**宿主模块**（没有 `demo.rua`），
`use` 能解析到它：`ExternalSymbols` 加了 `declare_module` / `has_module`，
`Loader` 碰到宿主模块名不再去加载文件。裸名仍然认，但只在"末段名唯一命中某个
导出"时算数 —— 两个模块同名就成了歧义，必须 `use` 指明。

### `#[rua::impls] impl Trait for T`

Rust 侧已经写好的 `impl Codec for Enc` 直接导出成 `Enc` 的方法，不用再抄一遍固有
impl（两份实现迟早对不上）。脚本侧还是 `e.encode("x")`；调用形式是
`<Enc as Codec>::encode`，不依赖 `Enc::encode` 的内联可见性。

同一类型可以既有固有 impl 又有 trait impl：注册函数、安装函数、清单都带 trait
后缀（`__RUA_METHODS_ENC_CODEC`），不会撞。

### 引用语义：`#[rua::handle]` 与 `Kind::Host`

值投影到此为止的那一半补上了：有 `Drop`、不可 `Clone`、本来就不该摊开的东西
（文件、连接、锁），现在能按**引用**交给脚本。

- `Value` 加一个 `Host(GcRef)` 变体，`Kind::Host`（逻辑编号 13，占用 ctypes 删除后
  空出来的位置）。布局没动：还是 16 字节，tag 在 0、载荷在 8 —— 这是 ABI 扩展，
  不是重排。`Value` 的 tag 是变体序号、`Kind` 是逻辑分类，两套编号从 `Str` 起就
  错位（`Host` 的 tag 是 12、`Kind` 是 13），判类型只能走 `Value::kind()`。
- `Vm` 加 `host_slots: Arena<HostSlot>`，`host_object` / `host_ref::<T>` /
  `host_any` / `host_name` 四个入口；GC 把 `Value::Host` 当**叶子**（无出边），
  槽被清掉时 `Rc` 计数减一 —— 宿主留着那份就不会析构。
- `RuaHandle` trait：`NAME`、`into_handle` / `share` / `share_rc`（交出去）、
  `from_handle`（取回同一个 `Rc<RefCell<T>>`）。对象用 `RefCell` 包，`&mut self`
  的方法才能真改到它。
- `#[rua::handle]` 标在 `impl` 上：`self` 从宿主槽里借（`try_borrow_mut`；
  `self` 按值取走编译期拒收），参数与返回值和 `#[rua::impls]` 完全一样。
  固有 impl 和 trait impl 都能标（`<T as Trait>::m`），**固有 impl 是注册点**
  —— `impl RuaHandle` 与脚本名占位常量只由它生成。报错文案按模式分叉，
  不再让 `#[rua::handle]` 说"`#[rua::impls]` 不支持…"。
  生成 `__rua_methods_<T>` 那套同名符号，宿主照旧 `install` + `with_type_methods` +
  `declare`。
- 相等性比"是不是同一个对象"（`Rc::ptr_eq`），不比槽号。同一对象落到两个槽里
  `==` 仍是 `true`；两个长得一样的宿主对象永远不等。
- `Rc<RefCell<T>>` 实现了 `RuaTy`，所以句柄能进 `Option` / 容器 / `#[rua::ty]`
  字段：`Option<Rc<RefCell<Conn>>>` 是脚本侧的 `Conn?`，`Vec<…>` 是 `array<Conn>`。
  过边界的仍是那个 `GcRef`，`to_value` 是 `Rc::clone` 加一次槽分配。
  `&T` 不映射成句柄 —— 手里没有宿主那份 `Rc`，硬映射只能 `clone` 出新对象。
- 句柄带 16 位 VM 标签（`GcRef` 40..56 位，`index` / `generation` 不受影响）：
  跨 VM 使用明确报「属于另一个 VM」，而不是命中对方同号的槽静默拿到错对象。
- 分析器：`ExternalSymbols::handles` + `declare_handle`，句柄因此能当类型名写；
  但 `Counter { … }` 字面量构造会报「是宿主句柄，脚本造不出来」。
  动态分派也认句柄（`method_host_on_object` 用槽里的名字查 `type_methods`）。
- 一个 Rust 类型可以同时按值（`#[rua::ty(module = "val")]`）和按句柄
  （`#[rua::handle(module = "hnd")]`）导出，但**脚本名必须不同**。同名由 rustc 报
  `E0428`：两个宏往同一个作用域里放 `__RUA_SCRIPT_TYPE_<名字>` 常量。同名时拷时递
  脚本侧看不出来，是最难查的一类 bug，所以这条不留运行期余地。
- 句柄不能跨线程：`wire_of` 遇到 `Value::Host` 报「代表同一个实体，不能复制到
  另一个线程」。

### 顺带

- **模块里的 `#[rua::ty] enum` 以前根本不会被 `#[rua::module]` 注册** ——
  `expand_module` 只认 `Struct`，`Enum` 落进了 `_ => {}`。整类类型在模块里是隐形的。
- `#[rua::module]` 的 declare 分两组：类型与 trait 先注册，函数与 impl 后。
  签名里写末段名（`dyn Codec`、`Point`）时的归一发生在声明那一刻，结论不该取决于
  用户把谁写在 `mod` 前面。
- `ExternalSymbols::resolve_name` 公开；`external_name` 对 `use a::X` 返回带限定的
  全名 —— 以前只返回末段，而宿主表里的键是 `a::X`，永远查不到。

## 0.3.0 — 2026-12-08

**宿主绑定这一层齐了。** 前面几版回答的是"脚本怎么写"，这一版回答"Rust 那边怎么
把东西交出去"：函数、trait、类型、方法、enum 各有一条路径，写完不用再手抄一遍名字。
衡量标准就是这一条 —— 宿主侧零手写字符串，脚本侧四种形态都能调。

### 五个属性宏

| 导出什么 | Rust 写法 | 宏 |
| --- | --- | --- |
| 自由函数 | `fn f(x: i64) -> i64` | `#[rua::func]` |
| 关联函数 | `impl Point { fn new(..) }` | `#[rua::impls]`，或 `#[rua::func(name = "Point::new")]` |
| 自有类型的方法 | `impl Point { fn m(&self) }` | `#[rua::impls]` |
| 内建类型的方法 | 没有 Rust 类型可挂 | `#[rua::func(method = "int.abs")]` |
| 脚本对象实现的能力 | `trait Codec` | `#[rua::interface]` |
| 类型映射 | `struct P` / `enum E` | `#[rua::ty]` |
| 上面全部的聚合 | `mod demo { … }` | `#[rua::module]` |

- `#[rua::impls]` 从 `impl` 的 self type 推类型名，不用写字符串。带 `self` 的进
  类型方法表，不带的按关联函数进宿主函数表，脚本名自动拼成 `类型::方法名`。
- `&mut self` 真的改到脚本侧那个对象（同一个句柄，不是副本）；`Result<T, E>` 的
  `E` 一律按 `Display` 降成 `string`；`Option<T>` 就是 `T?`。
- `#[rua::interface]` 在分析器里登记一份 trait 声明，脚本 `impl` 它时逐条核对方法、
  超 trait、默认方法。`dyn Trait` / `&dyn Trait` / `Box<dyn Trait>` 三种形参写法都接
  脚本对象。

### 不用手抄名字

- `#[rua::module]` 把一个 `mod` 聚成一对 `__rua_x_declare(ext)` /
  `__rua_x_install(vm)` + 两份清单：`__RUA_METHODS_X`（只收带 `self` 的，直接喂
  `Compiler::with_type_methods`）和 `__RUA_HOSTS_X`（自由函数与关联函数，
  喂 `Compiler::with_hosts`）。
- 清单里全是常量字面量，宿主侧一条语句吃进去，不可能和 `impl` 块不同步。
- 成员的 `#[cfg]` 跟着带到调用点，feature 关掉时那几行一起消失。
- 嵌套 `mod` 支持：层级由每层自己声明，不靠猜。

### 类型名自动带模块前缀

`mod demo` 里的 `Vec2` 导出成 `demo::Vec2`，脚本侧对应 `mod demo { struct Vec2 }`，
用的时候写 `demo::Vec2 { … }`。两个模块各导出同名类型（`a::P` / `b::P`）天然不冲突，
同一份脚本里可以各用各的 —— 以前后者会静默盖掉前者的字段表，脚本报
"`struct P` 没有字段 `x`"，完全指不到病灶。

函数签名里的类型串写末段名（`Vec2`）也认，分析入口按"唯一命中某个全名的末段"归一到
`demo::Vec2`。真的撞上（同一份脚本名被声明两次）在声明期就 panic，早于脚本加载。

### 明确拒收

- `impl int { … }`：内建类型没有 Rust 类型可挂，报错并指向 `method = "int.abs"`。
  以前这种情况是"假通过"—— 声明进去了，调用照样落不到实现上。
- trait 的关联类型、trait 的泛型方法、泛型 trait：`#[rua::interface]` 直接拒收。
  脚本侧的 trait 没有泛型，静默忽略比报错更难查。

### 下线

- **接口文件 `.ruai` 删掉**。它原本是给 `rua check` 看宿主契约的，代价是要维护一份
  和 Rust 代码并行的文件，且必然不同步。改成宿主在进程内 `declare`（或宏），
  `check` 子命令由宿主自己的二进制提供（`rua/examples/host_check`）。

### 修

- **"trait 没导出"的核对只认最窄的一种形态**：以前只看形参类型串是否以 `dyn `
  开头，于是返回值里的 `dyn X`、容器里的 `array<dyn X>` / `dict<string, dyn X>`、
  以及 `declare_builtin_method` 的方法参数全漏。放到宏那条路上无所谓（Rust 编译期
  先报 `RuaObj: X` 不成立），但手工写字符串的入口就没人兜底了。现在扫整条串，
  报错带位置（`参数 1` / `返回值`），同一个 trait 只报一条。
- 顺手修掉一处假报错：类型串写成 `dyn Codec?` 时，以前报"trait `Codec?` 没有导出"
  —— 一个根本不存在、也永远导不出的名字。`?` 在 Rua 里只能跟在完整类型后面
  （`string?`），`dyn Codec?` 连 parser 都过不去（实测
  `参数列表：期望 )，实际是 ?`），所以现在先说串不合法。

### 例子

- `Rua/examples/host/`：`main.rua` 通过，`bad_impl.rua` 报错。
- `crates/rua/tests/bind_macro.rs`（26 条）钉住每种形态的宏展开与清单内容；
  `bind_conflict.rs` 钉住重名与模块前缀。

### 仍然是缺口（留给后续版本）

- ~~`#[rua::interface]` 的 trait 名不带模块前缀~~ —— 见「未发布」。
- ~~`#[rua::impls]` 遇到 `impl Trait for T` 会明确报错~~ —— 见「未发布」。
- 脚本侧 `impl Trait for T` 只能实现宿主导出过（或脚本自己声明）的 trait，
  不能凭空造一个 trait 名——trait 的声明与实现是两件事，前者只在声明处。

## 0.2.0 — 2026-12-07

**第一个"能当命令行小工具用"的版本。** 0.1.0 是语言内核的完成；
这一版补的是"写个脚本交给 shell 跑"所缺的那一圈 —— 参数、退出码、
标准输入 —— 以及标准库里最疼的几处缺口。

### 语言

- **闭包捕获**（ADR-082）：匿名函数能捕获外层局部变量。按值快照：标量拷值，
  `array` / `dict` / 对象拷句柄（内容改动互通），`self` 也捕。三条硬规矩：
  给捕获变量赋值是编译期错误（要可变副本就在函数体里 `let 新名字 = 它;`）、
  只做一层（嵌套匿名函数仍报错）、只捕建闭包那一刻已存在的名字。
- `match` 对 `T?` 收窄（ADR-080）：`None` 臂写在前面，后续臂里的值就是非空的，
  不必再写 `as string` 断言。
- **禁 `break 值`**：之前 `break v` 被静默丢弃，现在是编译期错误
  （`loop` 没有值语义，要用就 `return`）。
- `dict.get(k, default)`、`array.sort_by(f)`。

### 标准库

- **新增 `std.env`**：`args()` / `var(name)` / `cwd()` / `script_path()`（脚本自己的
  绝对路径 —— "按脚本目录找资源"靠它）。不挂 feature。
- **新增 `std.process`**：`exit(code)`。不杀进程，只落一个码沿错误通道展开，
  `Vm::call` 折回 `Ok(None)`；码截到 `0..=255`。
- **新增 `std.path`**：`join` / `file_name` / `parent` / `extension` / `stem` /
  `is_absolute` / `separator`。
- **`std.io` 补破坏性操作**（ADR-081）：`remove` / `rename` / `mkdir`（递归），
  以及对应的 `_async`；`read_all()` / `read_line()` 读标准输入。

### 命令行

- **脚本参数**：`rua run tool.rua a b` 里 `a b` 原样进 `std.env.args()`；
  `--` 之后的一律算脚本参数（脚本自己也可能有个参数叫 `--jit`）。
  `check` / `disasm` / `export` 仍拒多余位置参数 —— 那是打错字。
- **退出码**：`fn main() -> int` 的返回值就是进程退出码；`std.process.exit(n)`
  优先。运行时错误给 1。之前 `main` 的返回值被 `Ok(_)` 吞掉，脚本没法告诉
  shell 自己失败了。
- 把 stdin 接到脚本：`rua run a.rua < in.txt`、`cat x | rua run a.rua`。
- **`rua --help` / `-h`**（之前只有"不给子命令"才打印用法）；用法里补了
  `run` 的参数传递与退出码口径。
- AOT 产物同样带这三条：参数是 `argv[1..]`（跳过产物自己的路径），退出码
  取 `Vm::exit_code()` 或 `main` 的返回值。

### 修

- `every_host_decl_has_a_matching_module` 一直按名字猜 host 归属
  （`__std_int_abs` 被猜成 `std.time`），`--no-default-features` 下必挂。
  改成"有方法形式，或被某个编进来的模块包装"。
- `Vm::call` 入口先清上一轮的退出码，否则复用同一个 `Vm` 时，本轮的运行时
  错误会被"提前退出折 `Ok`"吞成成功。

### 跨平台（ADR-084）

标准库不是"在 Windows 上碰巧能用"，而是**三个系统给同一个答案**，由三平台 CI 守着。

- 读取去掉开头的 UTF-8 BOM（`read_text` / `read_all` / `read_line` / 异步版）：
  记事本 / Excel 导出的文件第一次不会把 `U+FEFF` 算进第一个字符。
- `std.path` 修盘符根：`parent("C:\a")` = `C:\`（以前是 `C:`，下游 `join` 会变成
  `C:x` 这种"盘符相对路径"）、`file_name("C:\")` = `None`（以前是 `C:`）、
  `join("C:", "a")` = `C:\a`。
- `rename` 的口径改正：**文件**目标存在就覆盖（Rust 在 Windows 上也走
  `MOVEFILE_REPLACE_EXISTING`，以前文档写"Windows 不覆盖"是错的）；
  **目录**目标存在就报错 —— 这条现在由代码先判，不靠 OS：`rename(2)` 会把目标的
  空目录顶掉，Windows 不会，不判的话同一条脚本换个系统就少一个目录。
- 新增 `.github/workflows/ci.yml`：Windows / Linux / macOS 各跑
  全 feature 测试、最小面测试、release 构建。

### 性能

首次系统的三档实测（解释器 / JIT / AOT / CPython），数据落在
`Rua/bench/README.md`「2026-12-07 三档实测」，结论：

- 解释器合计 **1.12×** CPython（算术、调用、列表反超，字符串 0.55×）；
  AOT 几何 **3.8×** CPython，其中数值循环 5.9–13.8×、容器 2.0–3.1×。
- JIT 只对数值循环有效（10× 以上），调用/容器/字符串 0.9–2.1×；且**带 `jit` feature
  构建后解释器慢约 50%**，所以它现在不是免费档。
- 真实工具负载（`wc.rua` 过 20 MB）比 CPython 慢约 5×，瓶颈是
  `string::split` 的 50 万次分配，不是执行引擎。

同时修掉一处"标注反而更慢"的编译缺陷：

- `emit` 的数组快速路径只认 `Ty::Array`，没认 `Ty::ArrayOf(_)`。于是
  `let a: array<int> = []` 的 `a.push(i)` 掉进 `CallMethodDyn`，比不标注还慢 22%
  （32.2 ms vs 26.3 ms）。修完之后标注版 23.7 ms，**比不标注快 11%** ——
  静态标注才真正"只赚不亏"。

### 例子

- `doc/examples/wc.rua`：数行、数字节；给文件名就读文件，没给就读 stdin，
  读不到以退出码 1 结束。

### 仍然是缺口（留给后续版本）

- 标准库没有 JSON、正则、日期格式化、递归删除、网络。首发不等这些。
- `ruac` 编译缓存仍只在进程内。
- AOT 只在 Windows 上实测过。

## 0.1.0

语言内核完成：解释器 + baseline JIT + AOT 三档同语义执行，模块系统、
闭包（不含捕获）、`Result` / `T?`、trait、模式匹配、最小标准库。
tag `v0.1.0-aot`。
