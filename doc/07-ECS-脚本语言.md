# Rua 作为 ECS 引擎的脚本语言

> 写法：先给结论，再从三个实测数字推出三条铁律，最后才是怎么接线、怎么验收。
>
> 宿主 API 的完整用法在 [04-嵌入宿主](04-嵌入宿主.md)，本文不重复；所有性能数字的原始记录在
> [`Rua/bench/README.md`](../Rua/bench/README.md)。

---

## 0. 结论

**一个 ECS，两套语言分工。**

| 谁 | 写什么 |
| --- | --- |
| **Rust** | 存储、archetype、遍历、并行、平台、渲染、物理 |
| **Rua** | 规则、数值、决策、事件回调、工具 |

Rua 不是"ECS 的实现语言"，是"**ECS 的内容语言**"。它不碰执行，但也不是可有可无——它换来的是"改规则不用重编、策划自己能改"。

**实现语言是 Rust，而且只能是 Rust**——理由跟快慢无关（§3 给了三条），所以本文从头到尾都没有在"用哪种语言实现 ECS"上做选择。它只在"脚本能碰到哪儿、付多少钱"上划界。

而"不碰执行"这句话要精确：**碰是必然的**，任何 `vm.run` 都在帧里。能约束的是**碰的形状**，三条铁律：

1. **跨边界次数是唯一预算**（每帧约 2100 次封顶）
2. **数据只有一份**（组件存储全在 Rust，脚本不持有平行状态）
3. **并行只在批量形状下成立**（常驻池 2.8–5.4×，每轮 `spawn` 0.16×）

三条都是被数字逼出来的，不是偏好。下面一条条推。

### 本文只管接缝

这份文档不教怎么写 ECS。存储、archetype、chunk 布局、调度器、借用冲突检测——那些在 Rust 里怎么写，是引擎那个层次的事（Bevy / hecs / 自己撸），本文一个字不碰。

它只回答一个问题：**Rust 侧的 ECS 已经在那儿了，脚本从哪儿进去、进去能干多久、边界上要付多少钱。**

所以下面凡是"Rust 做 X"的表述，意思都是"这件事在 Rust 侧做"，**不是**"这件事应该改造成 Rust 做"。ECS 本来就是 Rust 写的，不存在改造这回事。

---

## 1. 三个数字

本机实测（AMD Ryzen 7 H 255，16 逻辑核 / 8 核 16 线程，release）：

| 量什么 | 成本 |
| --- | --- |
| 一次 VM 循环体（`acc += i % 7`） | **41 ns** |
| 一次宿主边界（脚本调宿主，或宿主调脚本） | **158 ns** |
| 一次容器元素（读或写 `array` / `dict` 的一个） | **≈85 ns** |
| 一次静态字段读（AOT / 解释器） | **2.6 / 5.3 ns** |

三个数字的比例决定了整份文档：

- 边界 **158 ns** 是容器的 **1.9 倍**、是 VM 循环的 **3.9 倍**、是字段读的 **60 倍**。
- 所以"让脚本算得更快"收益有限，"**少跨一次边界**"收益巨大。

**额外两个批量数字**（后文要用）：

| 量什么 | 成本 |
| --- | --- |
| 1000 个元素逐个跨边界 vs 一次传 `array` | **158 µs vs 85 µs** |
| 8 线程常驻池并行（每段 50 µs / 1600 µs） | **2.8× / 5.3×** |

---

## 2. 铁律一：跨边界次数是唯一预算

60 fps 一帧 16.7 ms。给脚本 2% 的预算，即 334 µs：

$$334\,\mu s \div 158\,ns \approx 2114$$

**每帧约 2100 次跨边界是上限。** 这是整份文档唯一需要记住的数。

### 同一个活，两种形状

1000 个元素，每帧读一遍：

| 形状 | 成本 |
| --- | --- |
| 逐个跨边界 | 1000 × 158 ns = **158 µs** |
| 一次传 `array`，脚本内循环读 | 构造 + 1000 × 85 ns ≈ **85 µs** |

省 46%。省下来的是"每次调用的边界"，没省的是"碰一个 `Value` 要 85 ns"。

**注意两个口径**：85 µs 是只读一遍，写回再加一遍；脚本内按元素循环也不免费——读一个 `array` 元素 85 ns，比一次 VM 循环（41 ns）还贵一倍，因为格子里是 16 字节的 `Value`，要拷贝。

### 换个问题：能不能只要一套纯 Rua 的 ECS

这不是"要不要用 Rust 写 ECS"的问题（那个没有选项，见 §3），是另一个真实存在的需求：**回合制、模拟经营、编辑器工具这类项目，能不能干脆不要 Rust 侧，用 Rua 写一套小 ECS？**

技术上能，最小实现只要 `struct` + `array` + 一个循环：

```rua
struct World {
    hp: array<int>,
    armor: array<float>,
}

fn tick(w: World, dmg: int) -> None {
    let i = 0;
    while i < w.hp.len() {
        w.hp[i] = w.hp[i] - dmg;
        i = i + 1;
    }
}
```

（`World` 是堆对象，`tick(w, 10)` 递的是 16 字节引用，不是复制——改的就是 `w` 自己。）

但账不这么算。8000 个值（1000 实体 × 8 组件），每帧读一遍、算、写回：

| 方案 | 每帧 |
| --- | --- |
| 宿主逐个跨边界（读 158 + 写 158 + 算 41） | ≈ **2.9 ms** |
| 全在 Rua（`array` 读 85 + 写 85 + 循环 41） | ≈ **1.7 ms** |
| Rust 的 `Vec<Health>` 连续遍历 | ≈ **8 µs** |

**只省 41%，不是省 100 倍。**

根因不在边界，在布局：`array<T>` 存成 `Vec<Value>`——每个元素 16 字节带 tag，AoS 装箱；`Vec<Health>` 里一个 `i32` 是 4 字节、连续、能 SIMD。这个差 200 倍，跟跨不跨边界已经没有关系了。

要真让"全 Rua ECS"成立，需要两样现在都没有的东西：

1. **扁平数值数组**（`array<int>` 存成 `Vec<i64>`，访问 85 ns → 个位数）；
2. **AOT 把循环编成机器码**（41 ns → 几 ns）。

缺一样都没用：只做扁平数组，瓶颈换成 41 ns 循环；只做 AOT，瓶颈换成 85 ns 访问。

**但这不代表现在不能做**，只是要分规模：

| 实体量 | 建议 |
| --- | --- |
| **< 500**（回合制、模拟经营、小游戏、工具） | **纯 Rua ECS 完全够**，换 mod 和热改的极大便利 |
| 1000–10000，要 60 fps | Rust ECS + Rua 规则（本文主体） |
| > 1 万 | Rust 全包，Rua 只做配置和决策 |

**读这张表别读反了**：它决定的是"小项目要不要为了省事不上 Rust 侧"，不是"大项目该不该用 Rust 写 ECS"。后者没有选项。

---

## 3. 铁律二：数据只有一份

常见误解是"system 和 component 绑在一起写"。准确说法是：**system 声明它依赖哪些组件的类型**（`Query<(&Transform, &mut Velocity)>`），这是**编译期的类型依赖**，不是"代码要放在一起"。

这个区别决定了脚本能碰哪一层。

| 三要素 | 是什么 | 归谁 |
| --- | --- | --- |
| Entity | 一个 id，加上它挂了哪些组件 | **Rust** |
| Component | 纯数据，没有方法 | **Rust**（形状与存储） |
| System | 读组件、写组件的函数 | **Rust**（遍历、并行） |
| 数值与规则 | "这一刀多少伤害""这只怪掉什么" | **Rua** |

**这张表有一个特别容易被读反的地方：Rust 写 ECS 不是"因为脚本慢所以留着"，是定义。** 三个跟性能无关的理由：

1. **archetype、chunk、sparse set 是数据结构设计，不是数值计算。** 它决定的是"遍历 1000 个实体要跳几次内存、每次跳多远"，跟哪门语言算得快没关系。
2. **组件的生命周期是内存管理。** spawn 分配、despawn 回收、加组件时迁移 archetype（复制到新 chunk、释放旧的）——这是 `Vec` 和指针的活，不是脚本的活。
3. **ECS 是渲染、物理、平台的胶水。** 那些本来就写在 Rust 里，中间插一层脚本只会多两次边界。

所以就算 Rua 明天快 100 倍，Rust 侧这套还是这么写。会变的只有一件事：**多少逻辑能挪到脚本那边**——那正是本文讨论的东西。

按层看是这样：

| 层 | 写什么 | 什么时候写 |
| --- | --- | --- |
| **引擎层（Rust）** | 存储、system、遍历、并行、平台、渲染、物理 | 一次，跟着引擎走 |
| **内容层（Rua）** | 数值表、决策、事件回调、工具 | 每次改玩法 |
| **下沉通道** | 热点从内容层搬回引擎层 | 每帧调用次数超预算时 |

中间这一层不是"可有可无的胶水"，也不是"Rust 的替代品"。它是**同一套 ECS 的第二类作者**：引擎作者写"怎么遍历"，内容作者写"每个实体怎么表现"。

### 主循环放哪：内容可以，节拍不行

"整套系统连主循环都写进 Rua"这个说法里，主循环和 ECS 要分开看——**主循环其实能放**，ECS 不能。

先说默认形态长什么样。一帧里脚本只出现两次：

```
input.poll()                  Rust
physics.step()                Rust ── 遍历全部实体
combat.resolve()              Rust ── 遍历，命中时调脚本
   └─ vm.run("on_hit")        ←  接缝，一帧几十次
ai.decide()                   Rust ── 遍历，决策时调脚本
   └─ vm.run("decide")        ←  接缝，一帧几十次
render.submit()               Rust
swap_buffers()                Rust
```

除了两个 `└─`，其余全是 Rust。这是默认形态，也是性能最好的形态。

如果想让"一帧做什么"也进脚本，就换成脚本编排：主循环不遍历实体，只按顺序调几个粗函数：

```rua
fn tick(dt: float) -> bool {
    poll_input();
    world_step(dt);        // 宿主里跑：遍历、物理、动画
    let ev = drain_events();
    handle_events(ev);     // 规则在脚本里
    render();
    should_continue()
}
```

（`poll_input` / `world_step` / `drain_events` / `render` / `should_continue` 都是宿主用
`#[rua::func]` 导出的——这段单独 `rua check` 会报未知函数，是预期的。）

每帧进一次 VM（158 ns）+ 十来次宿主调用，约 2 µs，占 60 fps 帧预算的 0.01%。**主循环本身不是性能问题，遍历才是。**

注意即使走了这条路，`world_step` 里面**还是** Rust 的遍历——变的是"谁决定顺序"，不是"谁遍历"。ECS 一步都没挪进脚本。

但"节拍"必须留在宿主：

```rust
loop {
    let done = vm.run(&unit, tick_idx, vec![Value::Float(dt)])?;
    if matches!(done, Value::Bool(true)) { break; }
    // 帧同步、垂直同步、GC、事件泵都在这一层
}
```

三条原因：帧之间要能提交渲染命令和等垂直同步；GC 要在帧边界跑；`vm.run` 一旦进去就不回来，宿主拿不回控制权。

所以准确表述是：**"一帧做什么"可以写在 Rua，"什么时候开始下一帧"必须在宿主。** 前者是内容，后者是节拍。

### 为什么 component 的形状必须由 Rust 持有

三条，任一条都够：

1. **Rust 的 system 编译期要看得见类型。** `Query<&Health>` 里的 `Health` 必须是 Rust 类型。脚本定义的新组件，system 里写不出来——除非退到 `HashMap<TypeId, Box<dyn Any>>` 的动态组件，那已经不是高性能 ECS。
2. **权威存储必须在宿主。** 组件躺在紧凑数组里，这是 ECS 的性能来源。数据挪到脚本堆，system 每次读都跨边界，§2 的账直接爆。
3. **不能跨帧。** 组件天然跨帧，而脚本没有全局状态。

结论：**component 的形状是编译期契约，Rua 只能给"值"。**

### "注册到 ECS"有四种意思，只有一种能用脚本

| 注册什么 | 什么时候 | 谁做 |
| --- | --- | --- |
| **类型**（让 ECS 认识 `Health`） | 编译期：`Component` + `TypeId` | Rust |
| **存储**（`Vec<Health>` 放哪） | 编译期：archetype 布局 | Rust，且只有一份 |
| **实体**（spawn 一个带 `Health` 的） | 运行期 | **Rua 可以** |
| **行为**（system 挂进调度表） | 初始化 | 宿主；Rua 提供规则内容 |

脚本能直接做的是第三种——**往世界里加东西**，这本来就是内容层最常干的事。

### 为什么不能有两个 ECS

假设 Rua 侧有 `World { hp: array<int> }`，Rust 侧有 `Vec<Health>`。三个问题都没有好答案：

- **谁改？** Rua 改了 `hp[3]`，Rust 的 `Health` 怎么知道？每帧同步。
- **同时改呢？** 两个 system 动了同一个实体，谁赢？
- **存档、网络同步、回放？** 都要处理两份。

**这不是性能问题，是正确性问题**——一份数据两个作者，必然出现"逻辑全对、状态不同步"这种最难查的 bug。

ECS 的整个不变量就是"世界只有一份"。破掉它就不是 ECS 了，是"两个引擎之间做同步"。

**所以准确表述是**：一个世界（Rust 持有）+ 两层内容（Rua 写规则，Rust 写热点）+ 一个调度器（行为可以两边都挂）。**Rua 注册的是 system 的脑子，不是肚子。**

### 那"用 Rua 写 entity 和 component"能写到什么程度

三种，都是"产出一份数据、宿主拿去用"。

**A. 组件的初始值**（spawn 时，最常用）

```rua
fn monster_stats(level: int) -> combat::Stats {
    combat::Stats {
        hp: 80 + level * 12,
        armor: (level * 3).to_float() * 0.01,
        fire_res: 0.0,
    }
}
```

Rust 侧 `#[rua::ty] struct Stats { hp: i64, armor: f64, fire_res: f64 }`，spawn 时 `vm.get_field(&v, "hp")` 读出来建组件。**一只怪一次，不是每帧。**

**B. 组件的组合**（预制体 / 模板）

```rua
fn prefab(kind: string) -> array<string> {
    if kind == "slime" {
        ["Health", "Armor", "SlimeAI"]
    } else {
        ["Health"]
    }
}
```

Rust 按名字查注册表组装。工具层用，运行时不走这条。

**C. 不碰存储，只碰规则**——主形态，见 §4。

### 句柄能不能当组件

能，而且这是 `#[rua::handle]` 真正的用武之地：组件里存一个句柄，指向外部资源。

```rust
#[rua::ty]
struct MaterialRef { handle: Rc<RefCell<Material>> }   // 组件里存引用，不存数据
```

`RuaTy` 已经给 `Rc<RefCell<T>>` 做了递归映射（→ 脚本 `Material`，可空则是 `Material?`）。

**约束要看清**：`RuaHandle` 生成的是 `Rc<RefCell<T>>`，不是 `Arc`。`Rc` 不是 `Send`，影响分情况：

- **要求 `Component: Send + Sync` 的框架（如 Bevy）**：`Rc` 组件注册不进去，编译期失败，只能换 `Arc`。
- **自己写的 ECS**：能存，但含它的那条 system 不能并行处理这批实体。

所以约束不是"所有组件都要 `Send`"，是"**要在并行 system 里碰的组件要 `Send`**"：

| 组件 | 能并行处理吗 |
| --- | --- |
| 纯数据 `#[rua::ty]`（`i64` / `f64` / `bool`） | ✅ 天然 `Send + Sync` |
| 句柄 `Rc<RefCell<T>>` | ❌ |
| 句柄 `Arc<Mutex<T>>`（**待做**） | ✅，代价是每次访问一把锁 |

**结论：`Arc` 版句柄是可选项，不是前置条件。** 句柄多数是"只读地指向一个资源"（材质、网格、预制体），串行读几纳秒，`Rc` 够用。

另外，句柄组件只适合**共享资源**。两个实体共享同一个 `Inventory` 通常是 bug 而不是特性——那该是数据，不是引用。判据还是那句：**是数据还是身份。**

---

## 4. 铁律三：并行只在批量形状下成立

先分清两件事：**并行加速"计算"，不加速"搬运"。**

ECS 的并行有两种，别混：

- **system 之间**：靠 `Query` 不相交借用，多个 system 同时跑；
- **system 内部**：把 `&mut [T]` 切段，`par_iter_mut` 各跑一段。

后者才是主力——绝大多数负载都是"同一件事作用于一大批同构数据"。**它只要求被切的那批元素是 `Send`，不要求整个 `World` 是。**

### 实测：常驻池 vs 每轮 spawn

8 个 worker，各持一个常驻 `Vm`，channel 派活、`Barrier` 同步（排除了线程与 VM 创建的固定成本）：

| 每段计算量 | 串行（8 段） | 池并行 | 倍数 |
| --- | --- | --- | --- |
| 50 µs | 0.53 ms | 0.19 ms | **2.8×** |
| 200 µs | 2.60 ms | 0.61 ms | **3.1×** |
| 800 µs | 9.49 ms | 2.02 ms | **4.7×** |
| 1600 µs | 20.1 ms | 3.77 ms | **5.3×** |
| 6400 µs | 80.1 ms | 15.3 ms | **5.2×** |

**封顶 5–6×，不是 8×**（抢内存带宽 + 超线程，效率 65–75% 到头）。

而"每轮重新 `spawn`"的版本（8 个任务、每段 82 µs、跑 200 轮）：

| 形态 | 耗时 | 相对串行 |
| --- | --- | --- |
| 串行 | 26.9 ms | 1× |
| 常驻池 | 35.9 ms | 0.75× |
| 每轮 `spawn` | 160.7 ms | **0.16×（慢 6 倍）** |

**差别全在"线程和 VM 是不是常驻"**。`spawn` 每次要付 48 µs（`Vm::new` 0.2 + `std::install` 19.2 + 唤醒约 28），8 个任务就是 384 µs——比 82 µs 的活本身贵 4.7 倍。

所以：

> **ECS 并行跑脚本，入口不是脚本里的 `spawn`，是宿主自己开线程池、每线程一个常驻 VM，按实体切批。**

```rust
struct Worker { vm: Vm, unit: Arc<Unit> }   // 线程与 VM 都常驻

// 每帧：按实体切批，各跑一批
for (chunk, w) in chunks.iter_mut().zip(workers.iter_mut()) {
    w.vm.run(&w.unit, idx, vec![w.vm.host_array(chunk.clone())])?;
}
```

`Arc<Unit>` 只读可共享，`Vm` 各自独立，切批由宿主保证不相交——并行度 = 核数，派活成本 µs 级。

### `spawn` 还留着干什么

**一次干几毫秒、和帧率无关的活**：生成地形、烘焙光照、批量校验、读大文件。

用错地方才叫危险：**在帧里 `spawn` 就是拿 48 µs 买什么都没有。**

### 那 Rua 的线程模型危险吗

不危险，反而安全得过头。四条从类型层面堵死共享：

1. `Vm` 不是 `Send` —— 想共享一个 VM 给两个线程，编译期就过不去；
2. `Wire` 没有 Object / Func 变体 —— 跨线程只能传值快照；
3. 每个 worker 自建 `Vm`，堆各归各的；
4. 禁止嵌套 `spawn` —— 池容量固定，嵌套必然死锁，入口就拦。

**借不出共享引用，就没有竞争可谈。** 真正的危险在宿主怎么切批（两个 system 同时 `&mut` 同一份组件），那是借用设计的问题。

---

## 5. 于是脚本写这四类

判据一句话：**调用次数由"事件"或"批"决定，不由"实体数量"决定。**

### A. 内容表求值（最推荐）

刷怪表、掉落表、技能数值、装备词缀、成就条件。

```rua
fn roll_drop(monster_level: int, luck: int, roll: int) -> int {
    let threshold = 20 + monster_level * 3 - luck;
    if roll < threshold {
        0
    } else if roll < threshold + 15 {
        1
    } else {
        2
    }
}
```

一只怪死一次调一次，跟实体总数无关。

### B. 决策

行为树叶子、状态机转移条件。**脚本只出主意，不动世界。**

```rua
fn decide(hp_ratio: float, dist: float, cooldown_ready: bool) -> int {
    if hp_ratio < 0.3 {
        if dist > 8.0 { 1 } else { 2 }
    } else if cooldown_ready && dist < 3.0 {
        3
    } else {
        0
    }
}
```

`0`=待机 `1`=逃跑 `2`=喝药 `3`=攻击。宿主拿到数字自己执行——**"想干什么"和"怎么干"被切开了**，前者改脚本，后者留引擎。

### C. 事件处理

`on_hit` / `on_pickup` / `on_level_up`，一帧几十次。

```rua
fn on_hit(base: int, crit: bool, armor: float, elem: int) -> int {
    let v = base.to_float() * (1.0 - armor);
    if crit {
        v = v * 1.75;
    }
    if elem == 1 {
        v = v * 1.25;
    }
    v.to_int()
}
```

### D. 工具与调试

编辑器批处理、资源校验、控制台命令、场景初始化。这类不需要性能，但需要"改完立刻生效"和"非程序员能改"。

### 一个很像 Godot 的方案，为什么不行

很自然会想到：把 ECS 抽象成 trait，脚本实现，Rust 侧 `dyn` 派发。技术上能跑（`#[rua::interface]` 生成 `impl Trait for RuaObj`，走 `Vm::call_nested` 重入），但三个理由否掉：

1. **形状没变。** 一次 `dyn` = 一次进 VM = 至少 158 ns。1000 实体各调一次 = 158 µs，跟直接调宿主函数一样，只是看起来面向对象了。
2. **`dyn` 本来就是 ECS 要消灭的东西。** 纯 Rust 里逐实体虚调用也比连续遍历慢一截——每个实体一次 cache miss、内联不上。
3. **`RuaObj` 不能跨线程。** 里面是 `*mut Vm`，所以"多线程派发脚本 trait"这一环直接断。

**能落地的变体是把粒度从"个体"换成"类"**：一个实例管一类实体、方法收一批，落在批量形状。这其实不是"ECS 抽象化"，是"system 里的规则函数"套了个 trait 外壳。

**要抽象的是"批"，不是"个体"。**

### 特殊行为怎么办

不要给 entity 挂脚本对象，让脚本**返回一个动作描述**，宿主执行：

```rua
fn boss_special(phase: int, hp_ratio: float) -> array<int> {
    if phase == 2 && hp_ratio < 0.4 {
        [9, 3, 120]        // 动作码 9，参数 3 与 120
    } else {
        []
    }
}
```

"独一无二"体现在**返回什么**，不体现在**对象是谁**。

### 什么时候必须重编译

分界线是**改的是值还是结构**：

| 改什么 | 要 `cargo build` 吗 |
| --- | --- |
| 数值、公式、掉率、技能参数 | 不要 |
| AI 的决策条件与优先级 | 不要 |
| 新怪物（用已有组件） | 不要 |
| 关卡、波次、刷怪表 | 不要 |
| 新组件类型、新 system | **要** |
| 新宿主函数（脚本要调的新能力） | **要** |
| 引擎底层（渲染、物理、平台） | **要** |

上四行是**内容迭代**，一天几十次，改完 `rua check` 过一遍就能跑，不碰 cargo。下三行是**引擎开发**，
跟 Bevy 一样要编译——但它发生在"这个玩法需要一种新数据"的时候，不是"调数值"的时候。

一个具体例子，加一只会分裂的史莱姆：

- 用已有组件，只是数值不同 → 写进刷怪表，**不编译**
- 需要一个"分裂时生成 2 只、血量各半"的新 system → **要编译**
- 分裂能拆成已有动作（`spawn` + `damage`）的组合 → 写在脚本里，**不编译**

判据不是"新不新"，是"**有没有引入新的数据形状或新的遍历**"。有新形状 → Rust；只是新组合 → Rua。

这也是这套架构唯一真正的卖点。编译次数不是零，是**从"每次调数值"降到"每次改机制"**——
两者频率差一个数量级以上。

> 脚本改坏了不用等到跑起来：`rua check` 是离线的，内容作者提交前自己就能挡。

### 怎么设计，让玩法改动不用编译

上一节"要编译"那三行不是固定的——它取决于**导出的是"具体功能"还是"机制原语"**。

反例，一个功能一个函数：

```rust
#[rua::func] fn knockback(id: i64, power: f64) { /* 位移 + 硬直 */ }
#[rua::func] fn slow(id: i64, pct: f64, secs: f64) { /* 减速 */ }
```

"击退 + 减速"的组合技 → 得再加一个 `knockback_and_slow` → **编译**。

正例，导出语义级动作，组合留给脚本：

```rust
#[rua::func] fn damage(id: i64, amount: i64, kind: i64) {}
#[rua::func] fn heal(id: i64, amount: i64) {}
#[rua::func] fn push(id: i64, dx: f64, dy: f64) {}
#[rua::func] fn apply_status(id: i64, status: i64, power: f64, secs: f64) {}
#[rua::func] fn spawn(prefab: i64, x: f64, y: f64) -> i64 {}
#[rua::func] fn despawn(id: i64) {}
```

"击退 + 减速"就是脚本里两行：

```rua
fn cast_thunder(id: int, power: float) {
    push(id, 0.0, -power);
    apply_status(id, 2, 0.3, 3.0);   // 2 = 减速
}
```

改数值、改组合、加新效果——都不编译。

**判据：导出"物理/语义动作"（打、推、加状态、生成、销毁），不导出"某个技能的效果"。**
前者稳定，后者天天变。

规模上有个经验值：一个有战斗的游戏，原语大概 **20–40 个**——伤害、治疗、位移、状态、
生成、销毁、属性、事件、批量查询、动画、音效、镜头。这组覆盖约 95% 的玩法改动。
真要加原语的是"游戏里第一次出现这种物理"：绳索、流体、可破坏场景、载具。

**所以"频繁"这个词要限定**：频繁的是**玩法组合**（不编译），不是**机制原语**（编译）。
如果发现自己每周都在加原语，那不是脚本层的问题，是原语切得太细——把"技能"当成了"机制"。

---

## 6. 接线：三条通道

选错通道是性能问题的主要来源，比"脚本写得慢"常见得多。

### 通道 1：值投影（`#[rua::ty]`）

**适合**：纯数据、没有身份、可以随便复制的。

```rust
#[rua::module(name = "combat")]
mod combat {
    #[rua::ty]
    pub struct Hit { pub base: i64, pub element: i64, pub crit: bool }
}
```

字段按声明顺序摊平，每字段 16 字节，和脚本自己声明的 `struct` **完全同一套规则**。脚本侧不用再写一遍声明，直接 `combat::Hit { base: 10, element: 0, crit: true }`。

**关键**：字段访问类型静态确定时编成 `LoadField` / `StoreField`（静态下标 + 一次指针校验），不是哈希查找。8 字段读一遍 20.8 ns（AOT）。

**方向限制**：记录目前只能"脚本产出、宿主读"。宿主构造记录传进脚本**没有公开接口**（`alloc_object` 是 VM 内部的，`host_object` 是给句柄用的）。放进 ECS 这恰好是对的——宿主读脚本产出的唯一时机就是 spawn（一次性），反向传数据本该走批量 `array`。

### 通道 2：引用语义（`#[rua::handle]`）

**适合**：有身份的东西——`World`、资源池、文件、网络连接。

```rust
pub struct World { /* ... */ }

#[rua::handle]
impl World {
    fn entity_count(&self) -> i64 { /* ... */ }
    fn damage(&mut self, id: i64, amount: i64) { /* ... */ }
}
```

脚本拿到 16 字节的 `GcRef`，指向**同一个** `Rc<RefCell<World>>`。`&mut self` 方法真的改到宿主那一份。规则（`self` 必须第一个参数、不可 `Clone` 类型怎么处理）见 [04-嵌入宿主 §7](04-嵌入宿主.md)。

### 通道 3：宿主函数（`#[rua::func]`）

**适合**：引擎能力本身——生成实体、查组件、发事件。

一次调用 = 一次 158 ns 边界，所以**函数要设计得"粗"**：`world.damage(id, 10)` 好过 `get_hp` + `set_hp` 两次往返。

### 批量：`array` 现在能用，`bytes` 还没有

| | 成本 | 状态 |
| --- | --- | --- |
| 逐个跨边界（1000 元素） | 158 µs | — |
| `array` 一次传 | 85 µs | **现在就能用** |
| `bytes`（连续内存，一次 memcpy） | 约 1–2 µs | **待做** |
| `Wire`（`spawn` 用） | 36 ns/元素 | 只服务线程池 |

**不需要等 `bytes`**：1000 元素用 `array` 批量传只要 85 µs，已经落在帧预算 0.5% 以内。`bytes` 解决的是"每帧上万元素"那一档。

### 判据表

| 要传什么 | 用哪个 | 方向 |
| --- | --- | --- |
| 几个数字/布尔 | 直接进 `Vec<Value>` | 双向 |
| 记录（多字段） | 值投影 `#[rua::ty]` | 脚本 → 宿主 |
| World、资源、文件（有身份） | 句柄 `#[rua::handle]` | 双向 |
| 一批同构数据（≤ 几千） | `array`（`Vec<T>` 映射） | 双向 |
| 一批同构数据（上万） | **还没有** | — |

判断顺序：**先问能不能合成一次调用，再问用值还是句柄，最后才考虑批量。**

---

## 7. 引擎侧的三条收口

靠文档求人"别写 system"没有意义——**靠不给能力**。三条做到，脚本在物理上就写不出"逐实体交叉"。

**1. 不导出遍历器。**
只给单点动作和"一次性取批"，不给 `iter` / `query` / `for_each`。脚本拿到的必须是数据（`Vec<T>` → `array<T>`），不是可以自己推进的游标。

```rust
// 坏：脚本能遍历，于是脚本能写 system
#[rua::handle]
impl World {
    fn alive(&self) -> Vec<i64> { /* ... */ }   // 返回集合…
    fn hp(&self, id: i64) -> i64 { /* ... */ }  // …但只能逐个读 → 每实体一次边界
}

// 好：单点动作 + 批量进出
#[rua::func] fn damage(id: i64, amount: i64) { /* ... */ }
#[rua::func] fn hp_batch(ids: Vec<i64>) -> Vec<i64> { /* ... */ }
```

**2. 脚本不能发起查询，只能响应。**
帧末把这一帧的事件攒成一个批，一次交给脚本；脚本在**脚本堆里**循环（41 ns/次，不跨边界），算完一次交回。分工是：**宿主负责观察，脚本负责判断。**

**3. 凡是返回集合的接口，必须配批量消费点。**
这条最容易漏——返回了 `array` 却只给逐个读的函数，脚本只能退化成逐实体调，第一条就白做了。判据很硬：**一个返回集合的 API，如果不能一口气吃完，就不要导出。**

---

## 8. 一个完整例子

### 宿主侧

最小可跑版本：不声明任何宿主类型，参数全是标量。

```rust
use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::{analyze_source, Compiler, Unit, Value, Vm};

fn load(src: &str) -> Arc<Unit> {
    let program = analyze_source(src);
    assert!(program.is_clean(), "脚本有诊断：{:?}", program.diagnostics);

    Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile(&program)
        .expect("编译失败")
}

fn main() {
    let unit = load(include_str!("combat.rua"));

    let mut vm = Vm::new();                        // Vm 有状态，全程复用
    let idx = Vm::find(&unit, "resolve").expect("脚本里没有 resolve");

    let out = vm
        .run(&unit, idx, vec![
            Value::Int(120),     // base
            Value::Int(1),       // element
            Value::Bool(true),   // crit
            Value::Int(10),      // level
            Value::Float(0.25),  // armor
        ])
        .expect("运行失败");
    println!("{}", vm.display_value(&out));
}
```

要用 `#[rua::ty]` 时多两步：

```rust
use rua::ExternalSymbols;

#[rua::module(name = "combat")]
mod combat {
    #[rua::ty]
    pub struct Stats { pub hp: i64, pub armor: f64, pub fire_res: f64 }
}

let mut ext = ExternalSymbols::default();
combat::__rua_combat_declare(&mut ext);          // 喂分析器

let unit = Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
    .with_externals(&ext)
    .compile(&program)
    .expect("编译失败");
```

`#[rua::module]` 生成两个入口：`__rua_combat_declare`（给分析器）和 `__rua_combat_install`（给 VM 注册宿主实现）。这个方向是"脚本实现、宿主调用"，所以只用得上 `declare`。

**实践建议**：接口别急着用结构体。三四个标量比一个结构体省事，也更容易演化。等参数稳定、超过五六个，再包成 `#[rua::ty]`。

### 脚本侧

```rua
fn crit_multiplier(level: int) -> float {
    1.5 + level.to_float() * 0.02
}

fn resolve(base: int, element: int, crit: bool, level: int, armor: float) -> int {
    let v = base.to_float() * (1.0 - armor);
    if crit {
        v = v * crit_multiplier(level);
    }
    if element == 1 {
        v = v * 1.25;
    } else if element == 2 {
        v = v * 1.1;
    }
    v.to_int()
}
```

三个从 Rust 过来最容易踩的语法点：

- **`let` 语句后面必须有 `;`**，换行不算结束；非 `let` 语句（赋值、表达式）不用。
- 没有 `let mut`：`let v = ...;` 之后 `v = v * 2.0;` 就是赋值。
- `int` 和 `float` 之间**没有隐式转换**，也没有 `as`：必须 `to_float()` / `to_int()`。

### 每帧怎么调

```rust
// 命中发生时才调——不是每帧遍历实体时调
for hit in frame.hit_events {
    let out = vm.run(&unit, idx, vec![
        Value::Int(hit.base),
        Value::Int(hit.element as i64),
        Value::Bool(hit.crit),
        Value::Int(attacker_level),
        Value::Float(target_armor),
    ]);
    match out {
        Ok(v) => apply_damage(v),
        Err(e) => log::error!("脚本出错，按默认值处理：{e}"),   // 不 panic
    }
}
```

一帧几十次命中 → 几十次跨边界 → 十几微秒。

---

## 9. 反模式

**1. 每实体一次调用地遍历世界。**
`for id in world.alive() { world.hp(id) }`。1000 实体 158 µs，5000 实体 790 µs，每多读一个组件再翻一倍。罪不在"脚本碰了世界"，在于"碰了 N 次"。

**2. 脚本持有实体列表。**
"脚本自己维护一个 `array<int>` 记住所有怪物"——等于在脚本堆里造第二份世界状态，和宿主不同步。**违反铁律二。**

**3. 每帧 `spawn`。**
48 µs 一次，8 个任务 384 µs，且没有任何收益（详见 §4 的 0.16×）。

**4. 逐字段跨边界。**
`get_x(e)`、`get_y(e)`、`get_z(e)` 各一次边界。应该一次传整个 `#[rua::ty]`，脚本内部读字段（2.6 ns）。

**5. 用 `string` 传二进制。**
`string` 是 UTF-8 文本，塞 `f32` 数组要么 base64（多 33% 体积 + 编解码），要么长度前缀拼字节（每次读都要分配）。

**6. 在脚本里排序大数组。**
`sort_by` 收键函数，每次比较一次跨边界。1 万元素约 13 万次比较，光边界就 20 ms。

**7. 给 entity 挂脚本对象。**
见 §5 的"像 Godot 的方案"。要抽象的是"批"，不是"个体"。

---

## 10. 现在还缺什么

| 想做的事 | 现状 |
| --- | --- |
| 零拷贝传大数组 | **没有**，`array` 是 85 ns/元素 |
| `bytes`（连续内存块） | **没有**，下一个要做的 |
| 扁平数值数组（`array<int>` 存 `Vec<i64>`） | **没有**，纯 Rua ECS 的前置条件 |
| `Vm::reset()`（清堆保留注册） | **没有**，长跑 worker 只能定期 `collect()` |
| `Arc<Mutex<T>>` 句柄 | **没有**，`RuaHandle` 只生成 `Rc`（可选项，几十行） |
| 宿主构造记录传进脚本 | **没有**公开接口（`alloc_object` 在内部） |
| 跨帧脚本状态 | **没有**，设计上不做 |
| 共享一个 `Vm` 给多线程 | **不行**，`Vm` 不是 `Send` |
| 脚本里 `async` / `await` | **不做** |
| 从脚本调任意 Rust 函数 | 不行，必须显式注册 |

两条交付路径是通的，各有边界：

- **AOT**（`rua export` → `rua-aot build`）：相对解释器 **1.7–11.1×**（数值循环 11×，字典 1.7×）。但 AOT 是**整函数粒度**——函数体里只要有一条指令不在支持面里，整个函数安静退回解释器（`rua-aot build` 会打出来）。详见 [06-构建与交付](06-构建与交付.md)。
- **wasm**：给模组/UGC。带前端 1198 KB，仅镜像 437 KB。导出 5 个函数（`rua_alloc` / `rua_run` / `rua_run_image` / `rua_out_ptr` / `rua_out_len`）。注意镜像入口名是 `<crate>::main`。

---

## 11. 验收清单

### 三条不变量

1. **世界只有一份。** 组件存储全在 Rust；Rua 没有平行存储。
2. **跨边界都是"进一批、出一批"。** 没有逐实体接口。
3. **有下沉判据。** 每帧调用次数 × 单次成本 > 帧预算 2%（约 2100 次）→ 下沉 Rust。

### 两个前置条件

- **`bytes`**：没有它，"每帧上万元素"落不了地（`array` 只能到几千）。
- **常驻池 + 常驻 VM**：没有它，并行只能是 `spawn` 的 0.16×。

### 逐条检查

- [ ] 组件存储只有一处（grep 一遍：脚本里没有平行的 `array<Health>` 当权威数据）
- [ ] 脚本接口没有 `iter` / `query` / `for_each`
- [ ] 每个返回集合的接口都配了批量消费点
- [ ] 每帧跨边界次数可测，且 < 2100
- [ ] 热点函数有 AOT 产物，且 `rua-aot build` 没报"不在支持面里"
- [ ] 脚本错误全走 `Result` + 默认值，没有 `unwrap` 到引擎崩
- [ ] `.ruab` 与引擎版本配套发布（旧产物遇新操作码会明确报错）
- [ ] 下沉到 Rust 的每一处都记了理由（哪个指标超了线），不是"感觉慢"

### 一个不会出现在 benchmark 里的成本

**判断成本。** 每个新需求都要先回答"这是 Rua 的活还是 Rust 的活"，判断错了就是白写一遍。

所以上面这些要写进项目文档、写进接口评审清单，而不是留在某个人的脑子里——**这份文档从头到尾就是为了减少这一项。**

---

## 12. 一页速查

```
三条铁律     → 跨边界是唯一预算；数据只有一份；并行只在批量形状下成立
预算         → 每帧约 2100 次跨边界（158 ns × 2100 ≈ 334 µs）
             → 1000 元素批量传 85 µs，逐个调 158 µs
接口设计     → 一次调用传整结构体，里面读字段（2.6 ns/字段）
             → 宁可少传参数，也不要多次调用
数据 vs 身份 → 数据用 #[rua::ty]，身份用 #[rua::handle]
组件         → 形状在 Rust，值可以由 Rua 产出（spawn 时读一次）
并行         → 宿主线程池 + 每线程常驻 VM（2.8–5.4×）
             → 帧里别 spawn（48 µs/次）；spawn 留给偶发的重活
状态         → 永远放宿主
错误         → Result 当数据，默认值兜底
交付         → 启动时编译成 Arc<Unit>，多 VM 共享
分层         → Rust 写 ECS 本身（定义，不是选择），Rua 写内容
             → 下沉判据：每帧超 2100 次跨边界就搬回 Rust
```
