# 宿主绑定示例：宿主自己检查

一个 Rua 包的标准布局（设计文档 §6.0）：

```text
host/
  main.rua          入口
  bad_impl.rua      故意写错，用来看检查报什么
```

**没有接口文件这一层了。** 早期有个 `ruai/*.ruai` 目录，把宿主签名写成 Rua 源码，
让 `rua check` 认识它们。现在这条路砍了：签名跟实现写在同一个进程里，检查也在那里做。

## 宿主怎么做

宿主的接口活在宿主进程里（`declare_host_fn_full` / `declare_trait` / `declare_struct`），
`rua` 这个通用 CLI 根本看不到它们 —— 它只装标准库。所以**检查入口是宿主自己的子命令**：

```rust
// crates/rua/examples/host_check.rs，完整 40 行
let mut external = ExternalSymbols::default();
rua::std::declare(&mut external);
external.declare_host_fn_full("host_log", &["string"], None);
external.declare_trait("Clock", &[("now", &[], Some("int"))]);
external.assume_complete = true; // 声明齐了：查不到就是真不存在

let graph = rua::load_module_graph_with(&entry, &loader, &external);
```

跑一下：

```
cargo run -p rua --example host_check -- examples/host/main.rua
cargo run -p rua --example host_check -- examples/host/bad_impl.rua
```

第二条输出：

```
examples/host/bad_impl.rua:3:1: error: `Clock` 没有声明方法 `extra`
```

这条报错只能来自 `declare_trait` 那一行 —— 没有它，`Clock` 就是个未定义的名字。
**这就是接口文件的全部价值，现在由一次函数调用提供。**

## 编辑器怎么接

VSCode 的 `problemMatcher` 指向宿主的检查命令，不指向 `rua`：

```jsonc
{
  "label": "host check",
  "type": "shell",
  "command": "cargo run -q -p rua --example host_check -- ${file}",
  "problemMatcher": {
    "owner": "rua",
    "fileLocation": "absolute",
    "pattern": {
      "regexp": "^(.*?):(\\d+):(\\d+): (error|warning): (.*)$",
      "file": 1, "line": 2, "column": 3, "severity": 4, "message": 5
    }
  }
}
```

诊断格式是 `{path}:{line}:{col}: {severity}: {message}`（`rua-syntax` 的 `render`），
后面附的源码行和箭头不匹配正则，会被忽略。

## 和 `rua check` 的分工

| 谁 | 能看见什么 | 什么时候用 |
| --- | --- | --- |
| `rua check` | 只有标准库 | 纯脚本包、脚本自己带完整 `trait` 声明 |
| 宿主的 `check` | 标准库 + 宿主全部接口 | 脚本要用宿主的 trait / 类型，且不打算手抄声明 |

## 已知缺口（M2）

`rua run` 现在调用宿主函数会报"未知函数"——编译器还没有外部调用指令（`Call` 只认本模块函数与
`print`）。所以本示例的 `main.rua` 不去调用 `host_log`；`check` 认得它，`run` 还认不得。
这条缺口和跨模块联合编译一起在 M2.5 补。
