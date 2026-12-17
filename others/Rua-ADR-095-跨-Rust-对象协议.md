# ADR-095 跨 Rust 对象协议：`ScriptObject<T>` + `ScriptView<'a, T>`

## 1. 背景

宿主（典型是引擎）经常需要把脚本对象**保存起来**：例如把脚本实现的
`Interactable` 挂到实体组件上，等下一次物理触发或场景事件再回调。旧桥只有
`RuaObj`：它内部存 `*mut Vm`，只保证在一次宿主调用内有效；调用返回后
`RuaObj` 既不能保存，也不能在 GC 后继续指向同一个脚本对象。

原型曾加过公开的 `ScriptRef` + `Pinned<impl Trait>`，但它是补丁式的：

- `ScriptRef` 手动 `release_object`，没有 RAII；忘记释放就一直占根；
- `Clone` 后谁负责释放不清晰，释放一次其他副本变 stale；
- 长期句柄只剩字符串方法名，trait 的静态信息丢了；
- `Pinned` 只是本次调用的视图，长期句柄和临时视图是两个类型。

结论是：**只要 Rua 是 GC 语言、宿主能长期持有脚本对象、调用又要经过解释器，
就存在一个等价的“根化句柄”**。修掉跨边界所有权问题不等于消灭这个概念；应该把它
做成语言/宿主 API 里正式的协议，而不是让使用者看见内部根表。

## 2. 决策

正式协议分两层，宿主只需要认识两个公开类型：

```rust
use rua::bridge::ScriptObject;

// 长期句柄：Clone 共享根，最后一个副本 Drop 时把根交还 VM。
let obj: ScriptObject<dyn Interactable> = /* 由宿主函数参数或 vm.pin_object_as 得到 */;

// 临时类型化视图：生命周期绑定本次 &mut Vm 借用。
let mut view = obj.bind(&mut vm)?;
view.on_interact(&event);        // 生成的 trait 方法，不是字符串方法名
drop(view);

// 同一对象的按名调用入口（view 里也可以用 .call）：
let out = vm.call_script(&obj, "on_interact", &args)?;
```

### 2.1 第 1 层：VM 根表与失效语义

- `Vm` 持有根表 `pinned_objects`，GC 扫描根表；只要对象还在表里，脚本栈上
  没有其他引用也不会被回收。
- 根表槽位记录 `generation`；每个 VM 用已有的 `owner` 作为 `vm_id`；每次
  `attach_unit` 替换 `unit_epoch` 并清空根表。
- 句柄内部保存 `(root, generation, vm_id, unit_epoch, Arc<Unit>)`，不保存
  `*mut Vm`，因此可以放进实体组件、场景表或任意 `'static` 结构。
- `ScriptObject<T>` 内部是 `Rc<RootInner>`；`Clone` 只增加共享引用。最后一个
  副本 `Drop` 时把 `RootRelease` 放入共享释放队列（`Drop` 拿不到 `&mut Vm`），
  VM 在下一次 `collect` / pin 等安全点 drain。释放请求携带旧
  `generation` / `vm_id` / `unit_epoch`，槽位复用时 generation 已递增，旧请求
  不会误释放新对象。
- 解析句柄时统一校验：VM 身份、unit 指针、unit epoch、槽位 generation。任何
  不匹配（跨 VM、热重载、已释放槽）都报 `ErrorKind::StaleObject`。
- 公开入口不再把 `ScriptRef` 作为主 API；它降为 `pub(crate)` 内部凭证。
  宿主不再调用 `release_object`。

### 2.2 第 2 层：类型化句柄、临时视图与接口校验

- `ScriptObject<T: ?Sized>`：`T` 通常是 `#[rua::interface]` 生成的 trait
  object，例如 `ScriptObject<dyn Interactable>`；也支持 `ScriptObject<Untyped>`
  作为不校验接口的保活/按名调用句柄。
- `ScriptView<'a, T: ?Sized>`：一次 `&mut Vm` 借用内的临时类型化视图。
  `bind` 返回的视图生命周期绑定在这次借用上，不能保存；脚本方法调用继续走
  现有 `call_nested`，重入规则不变。
- `ScriptView` 通过 `Deref` 复用 `RuaObj` 上的 trait 实现（`RuaObj` 仍是
  `#[rua::func]` 临时适配器和所有接口 trait 的统一实现者）。这样超 trait
  （`trait A: B`）不会因为每个接口单独给 `ScriptView` 生成 impl 而无法闭合；
  `#[rua::func]` 的 `impl Trait` / `Box<dyn Trait>` / `&dyn Trait` 参数保持
  原来的临时 `RuaObj` 语义，不改变现有调用点的借用与 `'static` 行为。
- 新增 `RuaInterface { const SCRIPT_NAME: &'static str }`；
  `#[rua::interface]` 为 `dyn Trait` 生成它（`Untyped::SCRIPT_NAME == ""`
  表示跳过接口校验）。`pin_object_as::<T>` / `ScriptView::new` 在入口核对：
  - 非对象值：`TypeMismatch`（消息包含 `must be an object`）；
  - 对象没有实现 trait：`TraitNotImplemented`（消息包含
    `does not implement trait`），拦截脚本用 `any` 绕过静态检查的情况。
- `#[rua::func]` 支持参数写成 `ScriptObject<dyn Trait>`：宏自动调用
  `pin_script_object::<dyn Trait>`，把对象登记到根表并校验接口。脚本侧类型串
  仍是 `dyn Trait`，静态检查不变；`vm: &mut Vm` 可作为宿主专用参数，不进脚本
  签名。
- 直接入口：`vm.pin_object(value) -> ScriptObject<Untyped>`、
  `vm.pin_object_as::<T>(value)`、`vm.call_script(&obj, method, args)`、
  `ScriptObject::bind(&mut vm)`、`ScriptObject::root_slot()` /
  `generation()`。

### 2.3 明确没有采用的路线

- **方案 B：所有 `vm.call` 返回值自动加根。** 每次返回整数/字符串/数组都要
  走根表，长期占根或引入借用生命周期，复杂度和开销都不合适。
- **方案 C：拆 `Heap` 与 `Executor`。** 需要重构 VM 所有权结构和所有热路径，
  还要改 `&mut Vm` 单入口，代价远大于收益。
- **方案 D：全量引用计数。** 循环引用仍需 GC，解释器每条指令的拷贝成本上升，
  调用仍需 VM 上下文。
- **把 `RuaObj` 本身改成可长期保存的类型。** 它没有根表凭证，无法在 GC 后
  保证对象存活；长期持有必须经过根化句柄。
- **让每个接口给 `ScriptView` 单独生成 trait impl。** 超 trait 场景无法闭合，
  且与 `RuaObj` 的统一实现重复；采用 `Deref<Target = RuaObj>` 解决。

## 3. 兼容性与边界

- 现有 `impl Trait` / `Box<dyn Trait>` / `&dyn Trait` 宿主函数签名与脚本侧
  静态规则完全兼容；只新增一种 `ScriptObject<dyn Trait>` 参数写法，不影响
  旧脚本。
- 当前只支持把 `ScriptObject` 作为宿主函数**参数**由宏自动 pin，以及宿主用
  `pin_object*` 显式 pin；尚未做宿主函数返回值自动映射成 `ScriptObject`。
- `ScriptObject` 内部含 `Rc` 与 `PhantomData<*const T>`，不是 `Send`/`Sync`；
  只能留在创建它的线程和 VM 上。跨线程传递仍按宿主对象的既有规则拒绝。
- 释放是延迟的：`Drop` 只入队，下一次 VM 安全点（`collect` / pin）才真正
  回收根槽。宿主在场景卸载后调用一次 `vm.collect()` 即可及时回收。
- `ScriptView` 不能保存；需要跨事件保存时保存 `ScriptObject`，每次调用重新
  `bind`。热重载 `attach_unit` 后旧句柄全部失效，宿主应丢弃并重新挂载。
- 性能：`ScriptObject` 只在 pin / resolve / 释放队列上付出常数开销；`bind`
  后的方法调用复用原有方法解析缓存与 `call_nested`，没有新增解释器指令。

## 4. 验证

- `Rua/crates/rua/tests/bind_persist.rs` 六条测试覆盖：GC 存活、`Clone`、
  RAII 释放、类型化视图与按名调用一致、`Untyped` 句柄、重新 `attach_unit`
  失效与旧 epoch 释放不误伤新槽、跨 VM 拒绝、`any` 绕过接口校验拒绝、
  未知 trait pin 失败。
- 工作区全量 `cargo test --workspace -q` 通过（含既有绑定测试与异步 `pump`
  回归）。