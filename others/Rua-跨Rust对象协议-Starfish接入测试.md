# Rua 跨 Rust 对象协议：StarfishEngine 接入测试说明（第 3 层）

对应 ADR-095。Rua 侧第 1、2 层已经落地并有自动化测试；这份说明给
StarfishEngine 团队照着接入，验证引擎的真实使用方式：**脚本对象挂到实体 /
组件上，跨宿主调用、跨 GC、跨场景与热重载继续使用**。

## 1. 依赖与导入

Rua 侧使用当前工作区（尚未合并到远端时直接 path 依赖）：

```toml
# StarfishEngine 的 Cargo.toml
[dependencies]
rua = { path = "D:/Projects/Rust/Rua/Rua/crates/rua" }
```

公开类型在 `rua::bridge`：

```rust
use rua::bridge::{ScriptObject, ScriptView, Untyped};
use rua::{ErrorKind, Value, Vm};
```

宿主约定：

- 接口 trait 用 `#[rua::interface]` 声明；脚本实现它。
- 需要长期保存的参数写 `ScriptObject<dyn Interactable>`，`#[rua::func]`
  宏会在进入宿主函数时自动 pin 并校验接口。
- `ScriptObject` 可以放进组件 / `HashMap` / 场景表，不要求除 `'static` 之外
  的生命周期，也**不要**把 `ScriptView` 存进去。
- 每次要调脚本方法时，用 `obj.bind(&mut vm)` 取临时 `ScriptView`，或直接
  `vm.call_script(&obj, "方法名", &args)`。
- `ScriptObject` 的 `PartialEq` 比较的是**句柄身份**
  （root / generation / vm_id / epoch / unit），不是底层脚本对象的语言级
  相等性；同一个脚本对象被 pin 两次会得到两个独立根槽的句柄，各自释放。

## 2. 建议的接入形状

### 2.1 接口

```rust
#[rua::interface]
pub trait Interactable {
    fn interact(&mut self, entity_id: i64);
    fn describe(&self) -> String;
}

#[rua::interface]
pub trait Damageable {
    fn apply_damage(&mut self, amount: i64) -> i64;
}
```

脚本侧：

```rua
trait Interactable {
    fn interact(self, entity_id: int)
    fn describe(self) -> string
}

trait Damageable {
    fn apply_damage(self, amount: int) -> int
}

struct Door { hp: int, name: string }

impl Interactable for Door {
    fn interact(self, entity_id: int) {
        print(self.name);
    }
    fn describe(self) -> string { self.name }
}

impl Damageable for Door {
    fn apply_damage(self, amount: int) -> int {
        self.hp = self.hp - amount;
        self.hp
    }
}
```

### 2.2 把脚本对象挂到实体上

```rust
use std::cell::RefCell;
use std::rc::Rc;

use rua::bridge::ScriptObject;
use rua::Vm;

const SCRIPT: &str = r#"
// 上面的 trait / struct / impl，再加一个入口：
fn spawn_door() -> any {
    return Door { hp: 100, name: "gate" };
}
"#;

#[rua::module(name = "game")]
mod game {
    use super::*;

    /// 脚本调用 `game::attach_interactable(door)` 时，宏自动 pin 并校验
    /// `Interactable` 接口。`vm: &mut Vm` 是宿主专用参数，不进脚本签名。
    #[rua::func]
    pub fn attach_interactable(
        vm: &mut rua::Vm,
        obj: ScriptObject<dyn Interactable>,
    ) -> i64 {
        let mut view = obj.bind(vm).expect("bind typed view");
        let before = view.describe();
        view.interact(42);
        drop(view);

        // 交给 Starfish 的实体组件 / 场景表保存（这里用 thread_local 模拟）。
        super::store(obj);
        before.len() as i64
    }

    #[rua::func]
    pub fn attach_damageable(
        vm: &mut rua::Vm,
        obj: ScriptObject<dyn Damageable>,
    ) -> i64 {
        let mut view = obj.bind(vm).expect("bind typed view");
        let left = view.apply_damage(25);
        drop(view);
        super::store_damage(obj);
        left
    }
}
```

Starfish 里把 `ScriptObject<dyn Interactable>` 放进实体组件即可：

```rust
struct ScriptInteractable {
    handle: ScriptObject<dyn Interactable>,
}

struct ScriptDamageable {
    handle: ScriptObject<dyn Damageable>,
}
```

如果实体上同时挂两个接口，它们可以来自同一个脚本对象：宿主分别对同一个对象
pin 两次，各得到一个带类型的句柄，分别释放；两者都指向同一个脚本对象，但不是
同一个 `ScriptObject` 句柄（`PartialEq` 为 `false`），状态由底层对象共享。

### 2.3 从引擎事件里回调

```rust
fn on_entity_interact(component: &ScriptInteractable, entity_id: i64, vm: &mut Vm) {
    match component.handle.bind(vm) {
        Ok(mut view) => {
            view.interact(entity_id);
        }
        Err(e) if e.kind == ErrorKind::StaleObject => {
            // 热重载或场景已替换：这个句柄已失效，按引擎策略丢弃 / 重新挂载。
        }
        Err(e) => {
            // 其他错误（例如接口不匹配）按正常错误上报。
            eprintln!("script callback failed: {}", e.message);
        }
    }
}
```

也可以不取 trait 视图，直接按名调用：

```rust
let result = vm.call_script(&component.handle, "describe", &[])?;
```

注意：`ScriptView` 借用了 `vm`，在它存活期间不能再拿 `&mut Vm` 做别的事；
先完成视图调用并 `drop(view)`，再继续操作 VM。

### 2.4 宿主主动 pin（不经由宿主函数参数）

如果脚本对象来自 `vm.call` 的返回值，可以显式 pin：

```rust
let value = vm.call(&unit, "spawn_door")?;
let handle: ScriptObject<dyn Interactable> =
    vm.pin_object_as::<dyn Interactable>(value)?;

// 不校验接口、只保活并按名调用：
let untyped: ScriptObject<Untyped> = vm.pin_object(value)?;
```

## 3. 第 3 层验收测试清单

请让 Starfish 侧至少跑下面五组场景（可以写成 `cargo test` 集成测试）：

### T1. 跨调用 + 跨 GC 保活

1. 脚本创建对象，调用 `game::attach_interactable(obj)`；脚本 `main` / 回调返回。
2. 宿主执行两次 `vm.collect()`，期间不持有脚本栈引用。
3. 确认 `vm.pinned_object_count() >= 1`，通过组件里的
   `handle.bind(&mut vm)` 调用 `describe()`，结果仍是原对象的字段。
4. 预期：对象存活，读数正确。

### T2. `Clone` 与最后一个副本释放

1. 取出组件句柄的一个 `clone()`，从组件里移除原句柄。
2. `vm.collect()` 后原对象仍可调用（clone 仍持有根）。
3. drop 最后一个句柄，再 `vm.collect()`。
4. 确认 `vm.pinned_object_count()` 回到基线，且之后对旧副本的
   `bind` / `call_script` 返回 `ErrorKind::StaleObject`。
5. 注意：释放是延迟到安全点的；不要期望 `drop` 当行就改变计数，调用
   `vm.collect()` 后再断言。

### T3. 重新 `attach_unit`（热重载 / 场景切换）

1. 持有旧 `handle`，调用 `vm.attach_unit(new_unit)`。
2. 对旧 `handle` 调 `bind` 或 `call_script`，预期 `ErrorKind::StaleObject`。
3. 在新 unit 上重新挂载对象，并在同一个/新槽位取得新句柄。
4. 此时 drop 旧句柄并 `vm.collect()`；确认新句柄仍有效、对象未被误释放
   （旧 epoch 的释放请求不能打到新槽）。
5. 确认跨 `Vm` 使用句柄（把句柄传给另一个 `Vm` 的 `bind` / `call_script`）
   同样返回 `StaleObject`，且不影响另一个 VM 的根表。

### T4. 接口校验与 `any` 绕过

1. 把一个**没有实现** `Interactable` 的脚本对象用 `any` 传给
   `game::attach_interactable(x)`。
2. 预期在 pin 阶段失败：`ErrorKind::TraitNotImplemented`，消息包含
   `does not implement trait`；`pinned_object_count()` 不增加。
3. 把 `any = 3` 传给同一宿主函数：预期 `ErrorKind::TypeMismatch`，消息包含
   `must be an object`。
4. 正常静态类型调用（脚本侧声明 `dyn Interactable` 或不绕过类型检查）仍
   编译通过。

### T5. Starfish 真实使用路径

- 场景卸载：清空组件表里的 `ScriptObject`，调用 `vm.collect()`，确认根表
  回到 0、旧句柄报 `StaleObject`；场景重新加载后可以重新挂载。
- 同一实体同时挂 `Interactable` / `Damageable` 两个组件：分别调用，
  确认改的是同一对象状态（例如 `apply_damage` 后再 `describe` 看到变化）。
- 多 VM 隔离：两个 `Vm` 各自挂对象，交叉使用句柄必须报 `StaleObject`。
- 保持现有 `#[rua::func]` 的 `impl Trait` / `Box<dyn Trait>` / `&dyn Trait`
  参数（临时视图）路径不回归：这些调用仍然是一次性 `RuaObj`，不占根表。

## 4. 已知边界（不是 bug，接入时按此设计）

| 行为 | 当前语义 |
| --- | --- |
| `ScriptObject` 跨线程 | 不支持；内部是 `Rc`，不是 `Send`/`Sync` |
| 宿主函数返回 `ScriptObject` | 尚未自动映射；由脚本传参给宿主函数，或宿主对 `vm.call` 返回值显式 `pin_object_as` |
| `ScriptView` 保存到组件 | 不允许；视图生命周期绑定 `&mut Vm`，保存会编译失败 |
| `Drop` 后立即回收 | 不会；释放请求在下一次 `vm.collect()` / pin 安全点处理 |
| 热重载后的旧句柄 | 全部 `StaleObject`；需重新 pin / 挂载 |
| `RuaObj` | 仅作为单次宿主调用的临时适配器；长期保存用 `ScriptObject` |

## 5. 出问题时请回传

- 失败场景的编号（T1–T5）与最小复现脚本 / Rust 代码；
- 出错时的 `ErrorKind` 与 `err.message`；
- 是否涉及热重载、跨 VM、`any` 绕过或组件表清理；
- Rua 侧可对照现有测试：
  `Rua/crates/rua/tests/bind_persist.rs`（6 条协议测试）。