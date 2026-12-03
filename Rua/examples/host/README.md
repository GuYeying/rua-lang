# 宿主绑定示例：`ruai/` 目录

一个 Rua 包的标准布局（设计文档 §6.0）：

```text
host/
  main.rua          入口
  ruai/             接口声明：`*.ruai` 全部自动加载，不用一个个 --stub
    log.ruai
    clock.ruai
  ruac/             编译缓存（`--cache` 时才建；v1 只在内存，落盘待 M3）
```

`.ruai` 收进目录的理由很实际：一个宿主绑定一个文件，多起来放在入口同级会把目录搅乱。
文件怎么切分纯看你自己，**解析上它们并入同一张 prelude 表**——`.ruai` 本来就不带模块名。

```rua
// ruai/log.ruai
pub fn host_log(msg: string)

// ruai/clock.ruai
pub trait Clock {
    fn now() -> int
}
```

## 跑一下

```
rua check examples\host\main.rua
rua run   examples\host\main.rua
rua check examples\host\bad_impl.rua   # 故意报错：impl 多写了一个方法
```

`bad_impl.rua` 报的 `` `Clock` 没有声明方法 `extra` `` 只能来自 `ruai/clock.ruai`：
没有它，`Clock` 就是个未定义的名字。这就是 `.ruai` 的全部价值——**让静态检查看见宿主**。

## `.ruai` 什么时候用、什么时候不用

| 阶段 | 要不要 `.ruai` |
| --- | --- |
| `rua check` / 编辑器诊断 / LSP | 要。宿主 trait 在 Rua 侧没有源码，`.ruai` 是它唯一的声明出口（ADR-006） |
| 从 `.ruai` 生成 Rust 绑定骨架 | 要。它是接口的机器可读版 |
| `rua run`（M2） | 读，但只为让 impl 检查与 `check` 一致；编译产物不依赖它 |
| **发行包运行脚本** | **不要**。宿主用 `Vm::register` 注册真实函数与 trait，运行期不读 `.ruai` |

所以 `.ruai` 是**开发期资产**，不是运行期依赖。发行时删掉 `ruai/` 不影响脚本跑。

## 已知缺口（M2）

`rua run` 现在调用宿主函数会报"未知函数"——编译器还没有外部调用指令（`Call` 只认本模块函数与
`print`）。所以本示例的 `main.rua` 不去调用 `host_log`；`check` 认得它，`run` 还认不得。
这条缺口和跨模块联合编译一起在 M2.5 补。
