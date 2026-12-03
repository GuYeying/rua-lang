# Rua 项目架构

> 版本 0.1｜2026-12-03｜对应《Rua 完整设计文档》v0.1
> 本文定 crate 划分、依赖方向、模块树、关键接口与测试布局。不重复语言语义，语义看设计文档。

---

## 1. 四条分层原则

1. **依赖单向，永不成环**。`core` 是最底层，不依赖任何内部 crate。
2. **编译期与运行期分离**。`rua-vm` 不许依赖 `rua-compile`，否则跑脚本的运行时会白白拖着 lexer/parser 进二进制。
3. **宿主扩展点一律用 trait 注入**，不做全局单例、不做脚本可注册的回调（`use` 发生在编译期，脚本那时还不存在）。
4. **一个 crate 只暴露一个理由**。如果某个类型同时被前端和后端需要，它就该下沉到更低的 crate，而不是让两端互相依赖。

---

## 2. crate 图

```
                       ┌──────────┐
                       │ rua-core │  Value / Descriptor / GC / Error / Span / Loader
                       └────┬─────┘
              ┌─────────────┼──────────────┬──────────────┐
              │             │              │              │
       ┌──────▼─────┐ ┌─────▼──────┐ ┌─────▼─────┐       │
       │rua-bytecode│ │ rua-syntax │ │rua-macros │       │
       │ op/instr/  │ │ lexer/ast/ │ │ proc-macro│       │
       │ unit/池    │ │ parser/diag│ └─────┬─────┘       │
       └──┬──────┬──┘ └─────┬──────┘       │             │
          │      │          │              │             │
          │      │   ┌──────▼────────┐     │             │
          │      │   │ rua-analysis  │     │             │
          │      │   │ 模块图/符号/  │     │             │
          │      │   │ 类型/trait/   │     │             │
          │      │   │ 诊断（只查）  │     │             │
          │      │   └──────┬────────┘     │             │
          │      │          │              │             │
   ┌──────▼───┐  │   ┌──────▼───────┐      │             │
   │ rua-vm   │  └───► rua-compile  │      │             │
   │ 解释器   │      │ regalloc +   │      │             │
   │ GC 驱动  │      │ 指令发射     │      │             │
   └────┬─────┘      └──────┬───────┘      │             │
        │                   │              │             │
   ┌────▼─────┐             │              │             │
   │ rua-std  │             │              │             │
   │ math/    │             │              │             │
   │ time/    │             │              │             │
   │ reflect  │             │              │             │
   └────┬─────┘             │              │             │
        └────────┬──────────┘              │             │
              ┌──▼─────────────────────────▼─────────────┐
              │                   rua                    │
              │      门面 / 组装 / 注册宏 re-export       │
              └──┬──────────────────────────────────────┘
                 │
           ┌─────▼──────┐
           │  rua-cli   │  run / check / disasm / bench
           └────────────┘
```

依赖表（箭头 = 依赖）：

| crate | 依赖内部 crate | 引入的外部 crate |
| --- | --- | --- |
| `rua-core` | — | 无（只 std） |
| `rua-bytecode` | core | 无 |
| `rua-syntax` | core | 无 |
| `rua-analysis` | core, syntax | 无 |
| `rua-compile` | core, bytecode, analysis | 无（v1） |
| `rua-vm` | core, bytecode | 无 |
| `rua-std` | core, bytecode | 无（v1） |
| `rua-macros` | —（proc-macro，只生成 token） | `syn`+`quote`（M4 再加） |
| `rua` | vm, compile, analysis, std, syntax, bytecode | — |
| `rua-cli` | rua | 无 |

**v1 外部依赖为零**是刻意的：先把地基用自己的代码跑通，别一开始就欠 syn/quote 的债（只在 macros 里用）。

---

## 3. 各 crate 的职责与模块树

### 3.1 `rua-core`：运行时地基

```
src/
  lib.rs
  span.rs        Span / SymbolId / ModuleId
  value.rs       Value / Kind / GcRef / FuncRef / TypeId
  num.rs         Number 兜底盒与算术矩阵（int/float/number 的 3×3）
  object.rs      ObjectHeader / GcHeader / 字段区访问
  arena.rs       分槽 arena + 代际位
  descriptor.rs  ClassDescriptor / FieldDesc / TraitImpl / GcLayout / TypeKind
  error.rs       RuaError / ErrorKind / Frame
  loader.rs      ModuleLoader / ModuleSource / LoaderError / FsLoader
  gc/
    mod.rs       Gc 门面（分配、增减引用、触发回收）
    cycle.rs     分代 + 引用计数减法
    handle.rs    宿主句柄表
  objects/       内置容器
    string.rs
    array.rs
    dict.rs
    number.rs
```

**不做什么**：不解析源码、不认识 `use`、不打印诊断。

为什么 `loader.rs` 在 core 而不是 compile：`std.module` 在运行期也要读源码，而 `vm` 不许依赖 `compile`。loader 只是"给路径、还文本 + revision"，跟编译无关。

### 3.2 `rua-bytecode`：字节码与产物

```
src/
  lib.rs
  op.rs          Op 枚举（57 条，显式 discriminant）
  instr.rs       Instr { op, a, b, c, aux } + 编解码
  pool.rs        ConstantPool / Const / 字符串 intern
  unit.rs        Unit / Module / Function / CompiledFunction / SlotType / ProfileSlot
  disasm.rs      反汇编（golden test 的唯一真相来源）
```

**不做什么**：不含执行逻辑，不含代码生成。它只是"编译器和虚拟机之间的合同"。

`rua-vm` 与 `rua-compile` 都依赖它、互不依赖，这是第 2 条原则的落地。

### 3.3 `rua-syntax`：词法与语法

**已落地**（M1 完成），实际结构是四个平铺文件，不是原计划的多层目录：

```
src/
  lib.rs          re-export，唯一入口 parse_source
  lexer.rs        Token / TokenKind / Keyword / Punct / Lit / StrLit + 词法
  ast.rs          Module / Item / Expr / Stmt / Pattern / TypeRef
  parser.rs       递归下降 + 优先级爬升 + 错误恢复 + `.ruai` stub 模式
  diagnostic.rs   Diagnostic / DiagnosticBag / Severity / render
tests/
  parse.rs        13 条验收测试（含设计文档 §2.3 示例逐字通过）
```

**为什么平铺不嵌套**：代码量还在两千行以内，`parser/item.rs` 这种层次只是让 `use` 路径变长。等 parser 超过三千行、或要并行改两个互不相干的解析域，再拆——那是 crate 内部的改动，对外零影响。原计划的分层树留在设计里，不作为 v1 的施工要求。

**已定的四个实现取舍**：

| 取舍 | 决定 | 理由 |
| --- | --- | --- |
| 语句分隔 | **`;` 强制**（`let` 与值语句），块尾表达式与块状表达式豁免 | 换行断句要词法插虚拟分号，用户得记两条规则；分号漏写时报错位置精确，不会把两行悄悄并成一行 |
| `if x {` 与 `Name { .. }` | 条件位置的 `{` 一律属于块，靠 `no_struct` 标记 | Rust 同款解法；括号能解除限制 |
| 字符串插值 | 词法切片段，parser 递归解析片段源码 | 不需要在词法器里实现表达式解析；代价是插值内表达式的 span 以片段为准 |
| trait 方法 | `sig_only` 分支解析，缺函数体不算错 | trait 没有默认方法（ADR-002 §3.5），签名和实现是两件事 |

**对外契约**：

```rust
let (module, diags) = rua_syntax::parse_source(src);   // 永不 panic、永不全停
```

出错不中断，一次报出所有语法错误（`DiagnosticBag`）。这条是 ADR-002 错误模型的直接落地——编译器风格，不在第一条错误处停下。

**不做什么**：不查符号、不做类型检查、不生成字节码。

**不做独立 HIR**：解析、类型检查、代码生成共用同一棵 AST + 侧表（符号表、类型标注表、trait 表）。理由：一门几十条指令的语言不值得两套树；Rune 有 HIR 是因为它还要做常量求值和 async 变换，我们 v1 都不做。等 `match`/`for` 的降糖复杂到 AST 撑不住，再引入 HIR——那时改的是一个 crate 内部。

### 3.4 `rua-analysis`：语义分析（只查，不产码）

**已落地**（M2）：`lib.rs`（符号 + impl/trait 检查 + `ExternalSymbols` + 产物）、`graph.rs`（模块图）、`types.rs`（表达式级类型推导）。M2.5 再按"符号 / 解析 / 作用域 / 检查 / lint"拆细。

`graph.rs` 的环策略（设计文档 §6.4）：DFS 只负责加载，不再对边报错；加载完成后用 Tarjan 一次性求出全部 SCC，`cycles: Vec<Vec<String>>` 挂到 `ModuleGraph` 上，只有 `check_init_cycles` 可能因环失败——且仅当环里存在加载期要执行的代码。`has_init_code` 故意不写通配分支，新增 `Item` 变体时编译失败，强迫回答"它是不是初始化代码"。环内的 trait/impl 走两遍分析（先收符号、再建 ext 复查），可见性与检查完全不受环影响。

`types.rs` 的三条实现约定：

| 约定 | 理由 |
| --- | --- |
| `Ty::Dynamic` 不是错误，是"不知道" | 类型链断裂就放行（§3.1 第 4 条），假错误比没检查更伤 |
| 未标注变量**记类型但不进作用域** | 记录是给 JIT 的，参与检查就违反"未标注即动态" |
| `Named` 一律视作相容 | 名义 / 结构匹配的细节留给运行时 descriptor |

```
src/
  lib.rs          符号收集 / use 名字解析 / impl-trait 检查 / AnalyzedProgram / ExternalSymbols
  graph.rs        模块图：递归加载、use 依赖边（最长真实前缀）、SCC 环判定（声明环放行 / 初始化环报错）、跨模块导出表   ← 已落地
  ↓ 待拆
  session.rs      一次分析的上文（loader、诊断收集）
  symbols.rs      扁平全局索引分配、跨模块符号表
  resolve.rs      AST → 符号绑定 + 类型标注收集
  scope.rs        作用域链
  check.rs        表达式级类型检查（参数/返回/可空/字段）
  lint.rs         纯语法层检查（未使用变量、空分支等），不依赖类型信息
```

**当前能查什么**（都有测试）：

| 检查 | 级别 |
| --- | --- |
| 函数 / struct / enum / trait 重复定义 | error |
| struct 字段、enum 变体、trait 方法、参数重名 | error |
| impl 的目标类型不存在 | error |
| impl 的 trait 不可见 | error（`use` 引入但模块未加载 → warning，过渡态） |
| `use` 的符号未引入却被裸用 | error（`use a;` 不等于全导入，见 `external_visible`） |
| 引入/使用私有项 | error（`` `a::X` 是私有的（定义处没有 `pub`） ``，与"模块里没有 `X`"分开报） |
| `f(x: impl A)` 的实参是具名类型但没实现 A | error（全程序 impl 表，§3.6.1；表不全时关闭） |
| 同一 `trait for type` 重复实现 | error（只报后一个） |
| trait 方法未实现 / 多实现 / 参数个数不符 | error |
| 内建 trait（`Display` `Drop` 加减乘除 `Neg`）的方法签名 | 按 §3.6 的表校验 |
| 返回非 `None` 但函数体为空 / 末尾是 `let` 且全函数无 `return` | error（隐式返回的配套检查，§2.8；块状表达式保守放行） |

**trait 可见性的三级行为（本 crate 第二重要的规则）**：

| 情形 | 行为 |
| --- | --- |
| 本地声明 / 已显式引入的模块导出 / `.ruai` prelude（`ExternalSymbols`） | 严格检查方法集合与参数个数 |
| 名字来自 `use`，但模块未加载且无 `.ruai`，外部表不完备 | **warning** + 跳过检查 |
| 名字没被引入、也不在 prelude，或外部表已完备 | **error**：trait 未定义 |

"trait 必须可见，否则等同未定义的名字"——这跟变量未定义是同一条规则。宿主绑定的 trait 在 Rua 侧没有源码，`.ruai` 是它唯一的声明出口（ADR-006 §2.3）。中间那档 warning 只出现在模块加载失败时。

**`use` 的名字解析（`resolve_use` + `external_visible`）**：

* `ExternalSymbols.prelude` 记"无需 `use` 即可见"的名字（`.ruai` / 宿主注册）；`ExternalSymbols.modules` 记已加载模块的逻辑名，用来判断 `a::b` 里的 `b` 是模块还是项。
* 三种可见来源：prelude / `use a::X`（含 `as` 别名，别名只改本地名）/ `use a;` 后写 `a::X`（限定名自带出处）。三者都不是 → 未定义。
* `use a;` **不导入**模块符号。`Import.names` 存 `(本地名, 原名)` 对，查外部表用原名，所以 `use a::Shape as Form` 能正确查到 `Shape` 的签名。
* `graph::use_module` 取 `use` 路径的**最长真实前缀**作为依赖边：`use game::entity::Entity` 的依赖是 `game.entity` 而不是 `game.entity.Entity`。

**`pub` 与导出（文件布局见设计文档 §6.0、可见性见 §6.6）**：

* 文件布局只有一种：`game.rua` 是模块本体，`game/entity.rua` 是子模块；没有 `mod.rs`，也不需要 `mod` 声明，父模块文件可以缺席。
* `Symbols.pub_names` 记带 `pub` 的顶层名字；`graph::export_into` **只把 `pub_names` 里的名字并进 `ExternalSymbols`** 的合并视图（`traits` / `structs` / `fns`），同时按模块往 `ExternalSymbols.exports: HashMap<String, ModuleExports>` 里记一份导出面（`names` / `private`）。
* 为什么要按模块记：合并视图只能回答"这个名字在不在"，回答不了"它在哪个模块"。而诊断必须分两种错因——`` `a::X` 是私有的（定义处没有 `pub`） `` vs 「模块 `a` 里没有 `X`」。前者是忘了开 `pub`，后者是拼错了；一句 `use a::X` 不能被隔壁模块的同名项骗过去。
* `ExternalSymbols.impls` 是**全程序** `(trait, 目标类型)` 表，由 `analyze_all` 在进入循环前统一汇总所有模块的 `symbols.impls` 后下发，**不按 `pub` 过滤**。`impl A for T` 可以写在第三个模块里，只看直接依赖会假报（§3.6.1）。
* 依赖模块加载失败时 `assume_complete = false`，此时关闭 trait 实现断言与外部 trait 的 error 档：宁可漏报，不能假报。
* `impl` 不参与可见性：它是类型的能力，M3 做跨模块分派时要把所有模块的 impl 表合并，不能按 `pub` 过滤。
* 私有只限制跨模块，本模块内一切照旧可见（`module_scope_still_sees_its_own_private_items`）。

**为什么单独成 crate**：三个消费者都只要这一段——`rua check`（CI 只查不跑）、编辑器/LSP 的实时诊断、`.ruai` 接口导出。把它们塞进 `rua-compile` 意味着任何"只想查一下"的工具都要链接整个后端。

**唯一会失败的方式**：检查和产码各算一遍。所以 `AnalyzedProgram` 是唯一真相，`rua-compile` 只读**不重算**。这条比 crate 边界本身重要——边界切对了但数据传不过去，等于没切。

**不做什么**：不生成指令、不分配寄存器、不碰 GC。类型推导的结论只用于诊断与 `SlotType` 标注，**不改指令形态**（§11.1）。

### 3.5 `rua-compile`：代码生成

```
src/
  lib.rs          Compiler 门面（loader / cache 两个注入接缝）
  cache.rs        编译缓存（默认关闭，必须 Compiler::with_cache 显式打开）
  emit.rs         槽分配 + Instr 发射 + 跳转回填 + SlotType 标注
```

**`emit.rs` 的三个不变量**（写新指令前先读这三条）：

1. `expr()` 的结果槽 = 进入时的 `next`，返回后 `next == 结果槽 + 1`。连续调用天然得到连续槽 —— 调用窗口靠它。
2. 变量槽只在函数结束时消失；临时值用 `free_to(mark)` 栈式归还。所以 `frame_slots` 是**历史最高水位**。
3. 跳转相对、单位是指令条数，`rel = target - (at + 1)`（`ip` 在取指后已前移）。

**当前支持的子集**：整数 / 浮点 / 字符串（含插值）/ `bool` / `None`、数组、算术与比较、`&&`/`||` 短路、`if`、`while`、`loop`、`for`（降糖成索引循环）、`match`（字面量 / 通配 / 绑定）、`return`/`break`/`continue`、递归、`print`。
**尚未支持**（M2.5）：struct 字面量、字段访问、方法调用、闭包、区间。

**`Compiler` 的形态**（已落地，不是设想）：

```rust
pub struct Compiler {
    loader: Box<dyn ModuleLoader>,   // 必填，没有默认实现
    cache: Option<CompileCache>,     // 默认 None = 每次重编
}
```

两个接缝都是注入的，没有全局状态。**缓存是能力，不是默认行为**：不调 `with_cache` 就完全不会命中也不会落盘，隐式缓存会让"改了代码却在跑旧版本"变成最难查的 bug，这种代价必须由使用方主动承担。

**两个入口，不是一个**：

| 入口 | 输入 | 用在 |
| --- | --- | --- |
| `compile(&AnalyzedProgram)` | 单模块 | 单元测试、`std.module` 运行时加载单段脚本 |
| `compile_graph(&ModuleGraph)` | 整个模块图 | `rua run` / `rua disasm` 的常规路径 |

后者产出的 `Unit` 覆盖所有已加载模块，`Function.name` 是 `模块::函数`。**跨模块调用在字节码里毫无痕迹**：`Call.aux` 就是 `Unit.functions` 的全局下标，和同模块调用是同一条指令、同一套窗口。`FnIndex` 只活到编译期，负责把"本模块可见的短名 / 限定路径"翻成全局下标。

`Unit.name` 是 `graph.entry`，`vm.call(&unit, "main::main")` 是 CLI 的入口形式——函数名带模块前缀是一次性约定，不是查找规则（`Vm::find` 仍按名字精确匹配）。

**不做什么**：不解析源码、不查符号、不做类型检查。输入是 `&AnalyzedProgram` 或 `&ModuleGraph`，前者只读，后者只读各模块里已算好的 `symbols` / `types`。

`regalloc.rs` 单独成文件是关键：换线性扫描只改它，其他一行不动。（M2 暂时写在 `emit.rs` 的 `alloc` / `free_to` 里，独立 pass 在槽复用落地时抽出。）

### 3.6 `rua-vm`：解释器

```
src/
  lib.rs
  vm.rs          Vm / 配置 / 生命周期
  frame.rs       帧栈、调用/返回、帧清零
  dispatch.rs    主循环（大 match）
  exec/
    arith.rs     算术矩阵
    compare.rs
    object.rs    字段读写、构造
    array.rs
    dict.rs
    call.rs
    module.rs    LoadGlobal / LoadMember
  profile.rs     类型反馈槽（feature = "jit-hooks"）
  std_module.rs  内建 std.module（通过注入的 ModuleCompiler）
  error.rs       运行时错误构造 + 栈回溯
```

`std_module.rs` 依赖的是 **注入的 `ModuleCompiler` trait**，不是 `rua-compile`：

```rust
pub trait ModuleCompiler {
    fn compile(&self, path: &str) -> Result<Arc<Unit>, CompileError>;
    fn invalidate(&self, path: &str);
}
```

门面 `rua` 负责把 `rua-compile` 的实现塞给 `Vm`。这样 `rua-vm` 的二进制里没有 parser。

**对象堆**（M2.5 已落地）：`objects: Arena<Object>`，`Object { desc: &'static ClassDescriptor, name: &'static str, fields: Vec<Value> }`。

- 字段按 descriptor 顺序排，不存名字：取字段就是在 `desc.fields` 里找相等的 `SymbolId` 再取下标。struct 字段通常个位数，线性扫比哈希快，还省一层间接。
- `desc` 是 `&'static`，来自 `Unit.types`；descriptor 进程级，热重载不释放（§6.5）。
- `name` 冗余存一份，是为了 `print` 不必回头找 `Unit`（`display` 拿不到 `unit`）。
- **v1 不走 `ObjectHeader` 那套手工内存布局**：那是给 JIT/GC 的（`[ObjectHeader][字段区]`），解释器用 `Vec<Value>` 就够，等 GC 落地再统一切过去。

**方法分派**：`self` 是**显式第一个参数**，占槽 0，所以 `Call` 的 `arg0` 天然是接收者，`Function.params` 含它。接收者推导类型是具体 struct 时，编译期就定到具体函数、发一条 `Call`；推不出来（数组元素、`array` 参数、`Dynamic`）才发 `CallMethodDyn`，运行期在 `descriptor.methods` 里按名字找 `has_self` 的那条 —— **不需要 vtbl**，因为 descriptor 装的是该类型全部 impl 的方法。没有 `self` 的是关联函数，只能 `Type::name(...)` 调，当方法调会报错。

`FnIndex` 因此有三种解析路径：单段裸名 → `use` 引入的名字；多段 → 从最长模块前缀往下试（`a::Player::take` 要能落到模块 `a` 的 `Player::take`）；落到本模块 `类型::方法`。

**字典与数组**（M2.5 已落地）：

| 项 | 内容 |
| --- | --- |
| 存储 | `dicts: Arena<Dict>`、`arrays: Arena<Vec<Value>>`，与 `objects` / `strings` 并列 |
| `Dict` 结构 | `rua-core::dict`：`entries`（按插入顺序）+ `indices`（2 的幂稀疏表），CPython 3.6 compact dict 那套 |
| 键比较怎么拿字符串 | `StrStore` trait：`rua-core` 不依赖 `rua-vm`，VM 侧用 `Strings(&self.strings)` 实现。单独抽这一层是为了 `dicts.get_mut(..)` 和它同时存在（两个不同字段，借用能分开算） |
| array / dict 的方法 | 没有 descriptor，方法名在 `CallMethodDyn` 里按字符串查 VM 的固定表（`len` / `push` / `pop` / …） |
| 方法名从哪来 | `compile_graph` / `compile` 建完符号表后调 `intern_builtin_methods` 预登记。符号表之后是只读的，漏登记就报"方法名不在符号表里" |
| 下标取 | `ArrayGet` / `ArraySet` 语义是"下标"不是"数组"：运行期按 tag 分派 array / dict。拆成两条指令只会让主循环多一个分支 |

**动态调用**：`CallDyn a=dst, b=argc, c=值槽`。被调值是 `Value::Func`，压帧逻辑与 `Call` 共用；差别只有"下标从寄存器里取"而不是从 `aux` 里取。编译期能定到函数表的调用**永远走 `Call`**，`CallDyn` 只留给真正的运行时值（函数参数、数组里存的函数、返回函数的表达式）。

### 3.7 `rua-std`：标准库绑定

```
src/
  lib.rs          注册入口 register(&mut Registry)
  math.rs
  time.rs         Clock 注入，保证可复现
  reflect.rs      读 descriptor，只读 + 慢路径 get/set
  ffi.rs          feature = "ffi"，默认不编译
```

**不做什么**：不实现 `std.module` / `std.gc`——它们要碰 VM 内部，内建在 `rua-vm`。

### 3.8 `rua-macros` 与 `rua`

`rua-macros`：过程宏，把 Rust 函数导出成脚本可调用的绑定：

```rust
#[rua::function]
fn spawn_enemy(x: f64, y: f64) -> Handle { ... }
```

展开成"注册签名 + 类型标签 + 包装函数"三件套。ADR-001 §5.2 要求"注册声明与实际打标签由同一套自动生成产出"——这就是它存在的唯一理由。

`rua`：门面。re-export 常用类型，提供 `Engine`/`VmBuilder` 把 loader、compiler、std、宏注册拼起来。用户只 `use rua::prelude::*`。

### 3.9 `rua-cli`

`rua check x.rua` / `rua run x.rua` / `rua disasm x.rua` / `rua bench x.rua` / `rua parse x.rua`。开发期的调试入口，不追求功能完整。`run` / `disasm` / `bench` 走完整链路：模块图 → 分析 → 编译 → VM。

`bench` 不引入任何外部计时库：`std::time::Instant` + `Vm::steps()`（VM 里已有的指令计数器），预热一轮后跑 `--iters` 轮，输出每轮耗时与 ns/指令。脚本约定 `fn main(n: int) -> int`，`n` 由 `--n` 传入，这样"内层次数"是脚本自己的事，CLI 只负责重复与计时。指标只报**实测指令数**，不估。

**包根约定（设计文档 §6.0）**：入口文件所在目录就是包根，也是模块根。

| 目录 | 内容 | CLI 行为 |
| --- | --- | --- |
| `ruai/` | `*.ruai` 接口声明 | `load_external` 按文件名排序全部加载，合并进一张 prelude 表；`--stub` 追加在其后。**三个子命令共用同一张表**，否则会出现"check 通过、run 报未知函数"的语义裂缝 |
| `ruac/` | 字节码缓存 | `--cache` 时 `create_dir_all` 并启用内存缓存；落盘格式待 M3（ADR-006 §3） |

`.ruai` 自身有语法错误**算检查失败**，不再"忽略继续"：它是接口真相，错了就等于检查建立在一张缺项的表上。两个文件声明同名 trait 只警告并保留先到的那份——多半是复制粘贴留下的，修法明确。

`ruac/` 目录固定在这里，不随模块散落：缓存与源码必须一眼分得开，`game.rua` 与 `game.ruac` 并排只会让人误提交。

---

## 4. 关键接口（seam）清单

这五个 trait 是整个架构里"宿主可以换掉的东西"，其余一切都不对外暴露可变点。

| 接口 | 所在 crate | 谁实现 | 为什么必须可换 |
| --- | --- | --- | --- |
| `ModuleLoader` | core | 宿主 | 跨平台 IO、从内存/网络/数据库读源码 |
| `ModuleCompiler` | bytecode（trait 定义）| compile | 让 vm 不依赖 parser；定义放在 bytecode 是因为它要返回 `Arc<Unit>` |
| `Clock` | core | 宿主 | 时间必须可注入，否则测试不可复现 |
| `JitBackend` | bytecode 或独立 | rua-jit（v2） | 换 Cranelift / LLVM 不改 VM |
| `HostFn` 注册 | macros 生成 | 宿主调用 | FFI 边界的唯一形状 |

共同点：**都是 `&dyn` 注入，没有全局注册表**。全局单例会让"同时跑两个 VM、两个不同 loader"变成不可能，而热重载与多实例测试都需要这个能力。

---

## 5. 数据流

```
源码文本
  │  syntax: lexer
  ▼
Token 流
  │  syntax: parser
  ▼
AST（每模块一棵）
  │  compile: module_graph → 拓扑序 → resolve
  ▼
AST + 符号表 + 类型标注表 + trait 表
  │  compile: check（只产诊断）
  ▼
已检查的 AST
  │  compile: codegen + regalloc
  ▼
Unit { modules, functions, consts, globals }   ← Arc，不可变
  │  vm: 压帧、执行
  ▼
Value / RuaError
```

两条硬规矩：

1. **`Unit` 一经产出即不可变**，`Arc` 共享。热重载 = 用新 `Unit` 替换模块表里那一格，旧对象仍拿着旧 descriptor（descriptor 是进程级的）。
2. **诊断只在 `compile` 阶段产生**，`vm` 只产生 `RuaError`。两者类型不同、生命周期不同，不要合并成一个 `Error`。

---

## 6. feature 矩阵

| feature | 默认 | 作用 | 关掉的影响 |
| --- | --- | --- | --- |
| `jit-hooks` | **关** | 编译 `profile` / `type_meta` 旁表 | 不影响语义，只影响 v2 可优化性 |
| `ffi` | **关** | 编译 `std.ffi` | 无 |
| `dynamic-module` | 开 | `std.module.load/reload` | 无热重载 |
| `std-time` | 开 | `std.time` | 无时间函数 |

两条纪律：

* **feature 不许改变语义**。同一个脚本在任何 feature 组合下必须算出同一个结果。
* feature 会改变产物形状 → 产物与缓存必须带 `format_version + feature_fingerprint`，否则跨构建加载会读到错位数据而非报错。

---

## 7. 测试布局

| 类型 | 位置 | 目的 |
| --- | --- | --- |
| 单元测试 | 各 crate 内 `#[cfg(test)]` | Value 尺寸、算术矩阵、GC 减法、parser 优先级 |
| golden 反汇编 | `crates/rua-bytecode/tests/golden/*.txt` | 代码生成的任何改动都会改变文本，逼人 review diff |
| 端到端脚本 | `tests/scripts/*.rua` + 期望输出 | 语言语义的回归 |
| bench | `benches/`（rua-vm） | 纯整型循环必须证明 `number` 分支命中为 0 |
| 属性测试 | `crates/rua-core/tests/` | 引用计数不变量：任意构造/销毁序列后 refcount 归零 |

**golden 测试是这套架构里最值钱的东西**：字节码格式、寄存器分配、跳转回填全是"改一行、错一片"的活，文本 diff 是最省人力的回归手段。

---

## 8. 里程碑与 crate 对应

| 阶段 | 落地 crate | 产出 |
| --- | --- | --- |
| **M0** | `rua-core` | ✅ `Value`（16 字节，测试钉死）+ arena + 对象头 + `ClassDescriptor` |
| **M1** | `rua-syntax` | ✅ lexer + parser + 诊断；§2.3 示例逐字通过；`rua check` 可用 |
| **M2** | `rua-analysis` + `rua-bytecode` + `rua-compile` + `rua-vm` | ✅ 模块图（SCC 环判定 + `use` 名字解析：`::` 路径、`use a;` 不全导入、别名、限定名）、impl/trait 检查、表达式级类型推导 + `SlotType` 标注、codegen（槽分配 / 跳转回填 / 调用窗口）、VM（算术 / 比较 / 分支 / 循环 / 数组 / 字符串 / `print` / 递归）；`rua run` + `rua disasm` 可用 |
| **M2.5** | `rua-core::descriptor` + `rua-compile` + `rua-vm` | struct 字面量、`obj.field`、`x.method()`、trait 分派；错误栈打出源码行 |
| **M3** | `rua-core::gc` + `rua-vm::error` | 环可回收；错误打出 `module:line` 栈；`rua bench` |
| **M4** | `rua-macros` + `rua` + `rua-std` | 宿主注册函数被脚本调用；`std.module` 热重载 |

M2 的四个已知代价（别再当新发现）：槽位不复用、插值是 `Add` 链、堆只增不减、`run` 只编译入口模块。

M0 结束时整个 workspace 应该 `cargo check` 干净、`cargo test` 只有 core 的几条断言。这是"骨架能站住"的最低标准。

---

## 9. 几个被明确拒绝的架构方案

| 方案 | 为什么不做 |
| --- | --- |
| 单 crate 多模块 | 编译期/运行期分不开，`rua-vm` 迟早会 import 到 parser；且 proc-macro 必须独立 crate |
| 引入 HIR | v1 的降糖太少，两棵树只会让"改一处、同步两处"变成常态 |
| 全局注册表（`static REGISTRY`） | 多实例、多 loader、并行测试全部做不了 |
| `vm` 直接依赖 `compile` | 运行时二进制拖进 lexer/parser；用注入的 `ModuleCompiler` 解决 |
| 把 `std.module` 放 `rua-std` | 它要改 VM 的模块表，属于 VM 内部能力 |
| 一开始就用 syn/quote | v1 的宏只有一个用途，手写 token 生成足够；等需要解析复杂签名再引入 |
| 把检查塞进 `rua-compile` 一个 crate | 只做 `rua check` 的 CI/编辑器要链接整个后端；且检查与产码各算一遍必然走偏 |
| 只把检查代码搬到新 crate，产码仍重算 | 最坏的拆法：边界有了，真相有两个 |

---

> 架构的验收标准只有一条：**能不能在不改其他 crate 的前提下，替换 loader、替换编译器、替换 JIT 后端。** 三样都能换，说明边界是真的。

## GC：标记-清除（§7）

四个 arena（`strings` / `arrays` / `objects` / `dicts`）统一由 `Vm` 管理，回收入口只有
`Vm::collect()`。

**为什么不是引用计数**：RC 的成本摊在每条指令上（每次赋值都要 inc/dec），而这个 VM 的
全部筹码就是"一条指令多少钱"；标记-清除把成本集中成一次扫描，摊下来便宜一个量级，
而且环天生能回收，省掉整套 CPython 式减法算法。

**三个入口**（`crates/rua-vm/src/lib.rs`）：

| 位置 | 做什么 |
| --- | --- |
| `alloc_str` / `alloc_array` / `alloc_object` / `alloc_dict` | 唯一分配通道，`insert` 之后 `tick()` |
| `tick()` | 分配计数 +1，到阈值只置 `gc_pending`，**不立刻扫** |
| 主循环开头 | 检查 `gc_pending`，在此处调用 `collect()` |

**安全点是这套实现里最容易踩的坑**：分配点上的对象"已经进 arena、引用还没写回栈槽"，
在这里扫会把它当场判死。实现第一版就是直接在 `tick()` 里扫，跑出
`array 引用已失效`，这才改成"置标志 + 指令边界扫"。

**根集合**只有两处：整个 `stack`（含已退出帧的残留槽，保守但安全）、`interned`
（字面量去重表，不当根会让 §7 的 `LoadConst` 缓存变成悬垂指针）。

**阈值**按槽位数（不是存活数）定：`Arena` 的槽只增不减，一次峰值之后若按存活数定阈值，
会退化成"每几千次分配扫一遍巨大的位图"。

**已知代价**：槽位表不收缩；栈保守标记；全堆扫描无分代。详见文档 §7.7。


## 寄存器机为什么会退化成栈机（M3.5 的 emit 优化）

`bench/rp/` 与 CPython 对照，第一次跑出 0.70x。原因不在 VM，在 emit：
`disasm` 出来的 `s += i` 循环体是 15 条指令，其中

```
Move  r6  r3        ; 为了比大小，把 i 复制到临时槽
Move  r7  r0
Lt    r5  r6  r7
Move  r8  r3        ; 为了相加，再把 i 复制一遍
Add   r9  r2  r8
Move  r2  r9        ; 结果再搬回 s
LoadNone r7         ; 清临时槽
```

**寄存器机的全部优势是"操作数直接引用已绑定的槽"**。一旦每个子表达式都先
`alloc` 一个临时槽、算完再 `Move` 到目标，它就只是"用寄存器数组实现的栈机"，
还白搭了槽位管理的开销。

修了四处（`crates/rua-compile/src/emit.rs`）：

| 改动 | 效果 |
| --- | --- |
| `operand()`：二元运算两侧、条件判断里，变量直接返回它自己的槽 | 每轮少 3 条 `Move` |
| `block_value(..., want_value)`：void 块不再补 `LoadNone` | 每个块少 1 条 |
| 复合赋值 `x += e` 直接写同一个槽（VM 的算术先读 `a` 再写 `dst`，`dst == a` 安全） | 每轮少 1 条 `Move` |
| `discard` 标志：语句带分号 / 不是块尾值时，赋值表达式不再补 `LoadNone` | 每轮少 2 条 |

加上三项特化：

* `xs.push(v)` 在 `xs` 类型已知为 array 时直接生成 `ArrayPush`（连接收者的 `Move` 都省）。
* 新的 `Op::ConcatN = 0x79`：插值各段求值到连续槽，VM 按精确总长一次 `with_capacity` 拼出；
  单段插值 `"{i}"` 不走它，直接 `ToString`。
* `strings` arena 从 `Arc<str>` 改为 `String`：单线程 VM 没人共享，`Arc` 每次构造都多分配一次；
  新增 `alloc_owned(String)` 让 `ToString` 与拼接直接接管缓冲，不再拷贝。

结果：`01_int` 的循环体从 15 条降到 **7 条**，九项合计从 0.70x 到 **1.1x**
（`01_int` 单项 1.5–1.7x）。

**教训写在这里**：寄存器机的性能上限取决于"每个源级操作落到几条指令"，
而不是"有没有寄存器"。评估 VM 时先 `disasm` 数指令条数，再谈分派开销。

## VM 主循环的代码体积是性能项（M3.6）

加 `?` 的 `TryPropagate` 时踩到的，值得记下来：

把 handler 内联写在主循环的 `match` 里，`01_int` 从 **35 ms 涨到 46 ms**（`--n 1000000`，同一台机器，
字节码一个字都没变，`disasm` 确认循环体还是 7 条）。抽成 `#[inline(never)] fn try_propagate(...)`
后回到 **35 ms / 5.0 ns 每指令**。

原因不是指令本身贵，而是**主循环这块代码变大了**：解释器的分派循环是全程序最热的一段，
多几十行就会挤掉 I-cache 里的分派热点、改变分支预测布局。这是解释器设计的常见陷阱——
"我这条指令几乎不执行"不代表"它对性能没影响"。

**规则：新指令的复杂逻辑一律抽成 `#[inline(never)]` 函数，主循环里只留一层薄壳。**
薄壳的形态固定为：

```
Op::Xxx => {
    if let Some(out) = self.op_xxx(...)? {
        return Ok(out);
    }
}
```

验证方法也固定：改主循环后立刻跑 `rua bench bench/rp/01_int.rua --n 1000000 --iters 15`，
和 5.0 ns 对比。这是最灵敏的回归探针，比整组九项都快。

**第二次实证（ADR-010 的 `IsType`）**：这条指令只有 9 行（读一个槽、比 `type_id`、写一个 `Bool`），
而 `01_int` 里一次都不执行。写进主循环后 `01_int` **35 → 45 ms（+29%）**；抽成
`#[inline(never)] fn op_is_type` 后回到 **33.9–35.5 ms / 4.8–5.1 ns**。

所以"这条指令几乎不执行"完全不能作为留在主循环里的理由。判据只有一条：
**handler 里有没有字符串查找、多路分支、堆分配**。有一个就抽出去。

## 槽号一律过 `r!()`，顶层帧会掩盖一切（ADR-009 附带教训）

写 `Display` 时发现 `ConcatN` 读段槽用的是裸 `b`：

```rust
let base = b;      // 错
let base = r!(b);  // 对
```

`r!(x)` 是 `frame_base + x`。**当函数在顶层帧跑时 `frame_base == 0`，错误和不错误的结果完全一样**，
所以 202 条测试全绿，而所有函数内部的字符串插值实际上都在读别人的槽 —— `fn wrap(a) { "[{a}]" }`
返回 `11` 而不是 `[7]`，`fmt` 里 `"({self.x})"` 输出 `(1`。

两条结论：

1. **新指令里读/写 `stack` 的每个槽号都必须过 `r!()`**，例外只有"参数已经是绝对槽号"的场景
   （`try_propagate`、`op_call_dyn`、`call_builtin` 的 `base`），这些要在函数头明确写一句注释。
2. **测新指令必须放在函数体内测**，不能在顶层测。顶层的 `frame_base == 0` 是所有槽号 bug 的遮羞布。
   `e2e.rs` 里 `interpolation_inside_function_frame` 就是补上的这条。

顺带：`grep` 时用 `stack\[(a|b|c|base)` 能一次扫出所有裸槽号，人工确认每一个是不是故意的。
