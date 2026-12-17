# Rua 检查器诊断协议 v1

`rua-vscode` 通过“子进程 + stdin/stdout”的方式调用检查器。协议刻意做得很薄：
**检查器负责语义（加载哪些绑定、怎么分析），插件只负责展示 JSON 诊断**。
这样同一个插件既能对接内置的 `rua check`，也能对接嵌入 Rua 的宿主自己提供的检查器 exe。

v0.1 只定义同步的 `check` 模式；以后如果需要 hover / 补全 / 跳转，再引入 LSP，
本协议可以作为 `rua-lsp` 的前置检查接口保留。

## 调用约定

插件按以下规则启动检查器（默认配置）：

```text
command: rua
args:    ["check", "{file}", "--message-format=json"]
cwd:     ${workspaceFolder}
```

- 不经过 shell（`shell: false`），参数逐个传递；路径里有空格不需要手工加引号。
- `{file}` / `${file}` 替换为当前文件的绝对路径，`${workspaceFolder}` 替换为工作区根目录。
- 宿主项目可以在 `.vscode/settings.json` 里改成自己的检查器，例如：

```json
{
  "rua.tooling.command": "${workspaceFolder}/tools/mygame-rua-check.exe",
  "rua.tooling.args": ["--json", "{file}"],
  "rua.tooling.cwd": "${workspaceFolder}"
}
```

宿主的检查器 exe 负责把自身的 `ExternalSymbols`（例如 `#[rua::module]` 生成的
`declare(ext)`）注册进去，再复用 Rua 的模块图 / 分析 / 编译能力；只要命令行参数
符合上面的模板、stdout 输出下面的 JSON，插件不需要任何改动。

## 输出

### stdout：只放一个 JSON 文档

检查器**必须只往 stdout 写一个 JSON 对象**，不要把日志、进度、人类可读的
`check passed` 混进 stdout；日志写到 stderr（插件会显示在 `Rua` 输出面板）。

```json
{
  "protocolVersion": 1,
  "tool": "rua",
  "version": "0.4.0",
  "ok": false,
  "errors": 1,
  "warnings": 0,
  "modules": 2,
  "cycles": 0,
  "diagnostics": [
    {
      "path": "C:\\game\\main.rua",
      "line": 4,
      "col": 18,
      "endLine": 4,
      "endCol": 23,
      "severity": "error",
      "message": "local variable type mismatch: expected int, found string",
      "notes": [],
      "phase": "check"
    }
  ]
}
```

顶层字段：

| 字段 | 类型 | 必填 | 说明 |
| --- | --- | --- | --- |
| `protocolVersion` | number | 是 | 固定为 `1`；插件遇到其他值会明确报协议不兼容，不会猜字段 |
| `ok` | boolean | 是 | 本次检查是否整体通过（没有 `error` 级诊断） |
| `diagnostics` | array | 是 | 诊断列表；没有诊断时写 `[]` |
| `tool` | string | 否 | 检查器名称，例如 `rua` 或宿主自己的名字 |
| `version` | string | 否 | 检查器版本 |
| `errors` / `warnings` | number | 否 | 汇总计数；插件以 `diagnostics` 为准，缺失时也可以自行计数 |
| `modules` / `cycles` | number | 否 | 供日志或后续 UI 使用 |

`diagnostics` 每项：

| 字段 | 类型 | 必填 | 说明 |
| --- | --- | --- | --- |
| `path` | string | 是 | 诊断指向的**源码文件路径**，推荐绝对路径；相对路径按检查器的 `cwd` 解析。跨文件诊断（例如导入模块里的错误）也放这里 |
| `line` | number | 是 | 1 起的行号 |
| `col` | number | 是 | 1 起的列号（按字符计，不是 UTF-8 字节） |
| `endLine` | number | 否 | 1 起的结束行号（结束位置排他）；缺省等于 `line` |
| `endCol` | number | 否 | 1 起的结束列号（结束位置排他）；缺省时插件至少覆盖一个字符 |
| `severity` | string | 是 | `error` / `warning` / `note` 之一 |
| `message` | string | 是 | 主诊断文本 |
| `notes` | string[] | 否 | 附加提示；插件会追加为 `提示: ...` 行 |
| `phase` | string | 否 | 诊断来源阶段，例如 `check` / `compile`；缺省 `check`。非 `check` 阶段会显示在诊断的 code 上 |

空字段、未知字段被忽略；任何必填字段缺失、类型错误或坐标非法都会让插件把该次
输出判为协议错误，并在 Problems 面板与输出日志里提示（不静默吞掉）。

### stderr：日志

stderr 是自由文本，会被转发到 `Rua` 输出面板；不影响诊断解析。

### 退出码

| 退出码 | 含义 |
| --- | --- |
| `0` | 检查完成，无 error（可以有 warning） |
| `1` | 检查完成，诊断里有 error |
| `2` | 调用 / 配置失败（文件不存在、参数错误、无法加载等）；可以没有 JSON，stderr 写明原因 |

插件优先信任 stdout 里的合法 JSON；只有 stdout 为空或不是合法协议 JSON 时才按
调用失败处理，并把 stderr 的首行显示出来。

## 版本演进

- `protocolVersion` 只在破坏兼容时递增；v1 内新增字段必须保持“缺省可用”。
- `rua-vscode` 只接受它认识的协议版本；不兼容时会提示期望版本与实际版本。
- 未来新增的检查模式（例如基于 LSP 的常驻服务）应当复用同一份诊断语义，
  不复用这个 stdout 协议时也要保持字段含义一致。

## Rust 侧参考实现

`rua check --message-format=json` 就是协议 v1 的参考实现
（`Rua/crates/rua-cli/src/main.rs`）。宿主检查器可以照它的流程拼装：

1. 准备 `ExternalSymbols`：先 `rua::std::declare(&mut external)`，再调用自己
   绑定库生成的 `declare(&mut external)`；
2. 用 `rua::load_module_graph_with(&entry, &loader, &external)` 加载模块图；
3. 遍历 `graph.order`，把每个模块的 `m.diagnostics` 转成上面的诊断项，路径取
   `m.display_path()`（入口文件也可以用调用方传入的绝对路径）；
4. `m.diagnostics` 没有 error 时，用 `rua::Compiler::compile_graph(&graph)` 再确认
   一次代码生成阶段；编译错误（`CompileError` 当前没有精确 span）以
   `phase: "compile"`、`line: 1, col: 1` 输出；
5. 最后把 `ok`、计数与 `diagnostics` 序列化为 stdout 上的单个 JSON。

宿主自己的 `--json` 参数、检查模式开关都由宿主 exe 自己决定；只要按模板接收
`{file}` 并输出协议 v1 即可。