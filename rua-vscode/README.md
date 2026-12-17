# rua-vscode

Rua 语言的 VS Code 插件（v0.1）：

- 自带 Rua 语法高亮（TextMate grammar）与语言配置（`//` / `/* */` 注释、括号配对、自动缩进）；
- 内置诊断入口：调用 `rua check --message-format=json`；
- 可配置后端：嵌入 Rua 的宿主项目可以配置自己的检查器 exe（加载自定义绑定库），只要按[诊断协议 v1](./PROTOCOL.md)输出 JSON；
- 跨文件诊断、工作区信任保护、超时终止、输出大小限制、状态栏摘要与输出日志。

v0.1 刻意**只做 1 个插件**：语法高亮随插件自带，语义诊断交给可配置的检查器进程。
以后如果要做 hover / 补全 / 跳转，由 Rust 后端的 `rua-lsp` 承接，这个插件继续作为唯一的 VS Code 入口。

## 快速使用

### 1. 独立使用 Rua

先让 `rua` 可执行文件在 `PATH` 中（或直接配置绝对路径）：

```powershell
cd Rua
cargo install --path crates/rua-cli
# 或者：cargo build -p rua-cli，然后把 Rua\target\debug 加入 PATH
```

打开任意 `.rua` 文件即可看到语法高亮；打开 / 保存 / 编辑（500ms 防抖）时会运行：

```text
rua check <当前文件绝对路径> --message-format=json
```

默认配置就是这套参数，无需额外设置。

### 2. 宿主项目使用自己的检查器 exe

嵌入 Rua 的宿主通常注册了自己的 `ExternalSymbols`（例如 `#[rua::module]` 生成的
`declare(ext)`），内置 `rua` 不认识这些绑定。此时在**宿主项目的 `.vscode/settings.json`** 里配置：

```json
{
  "rua.tooling.command": "${workspaceFolder}/tools/mygame-rua-check.exe",
  "rua.tooling.args": ["--json", "{file}"],
  "rua.tooling.cwd": "${workspaceFolder}"
}
```

也可以直接包装宿主可执行文件：

```json
{
  "rua.tooling.command": "${workspaceFolder}/build/mygame.exe",
  "rua.tooling.args": ["--rua-check", "{file}"]
}
```

检查器 exe 内部注册宿主绑定，复用 Rua 的模块图 / 分析 / 编译检查，然后按
[PROTOCOL.md](./PROTOCOL.md) 把诊断写到 stdout。插件侧不需要改代码，也不需要
`rua-lsp` 或跨进程接口文件。宿主完全可以自己决定命令行参数名字（上面只是示例）；
`rua.tooling.args` 就是传给它的参数模板。

## 配置项

全部配置都在 `rua.tooling.*` 下，可以写在用户设置，也可以写在项目 `.vscode/settings.json`：

| 配置 | 默认值 | 说明 |
| --- | --- | --- |
| `rua.tooling.enabled` | `true` | 关闭后只保留语法高亮，不运行检查器 |
| `rua.tooling.command` | `""` | 检查器命令 / exe；留空时在 `PATH` 中查找 `rua`。支持 `${workspaceFolder}`。**配置了但找不到会明确报错，不会悄悄回退到 `rua`** |
| `rua.tooling.args` | `["check", "{file}", "--message-format=json"]` | 参数模板；支持 `{file}`、`${file}`、`${workspaceFolder}` |
| `rua.tooling.cwd` | `"${workspaceFolder}"` | 工作目录；支持 `${workspaceFolder}`、`${file}`，相对路径按工作区根解析 |
| `rua.tooling.timeoutMs` | `15000` | 单次检查超时（1000–120000 ms）；超时会终止进程 |
| `rua.tooling.runOnChange` | `true` | 编辑时自动检查（500ms 防抖）；关闭后只在打开 / 保存 / 切回时检查 |

单文件模式（没有打开文件夹）下，`${workspaceFolder}` 回退为文件所在目录。

## 行为与安全

- **工作区信任**：未受信任的工作区只启用语法高亮，不执行工作区配置的检查器；信任后自动恢复检查。这是为了避免打开陌生仓库时自动运行仓库里的 exe。
- **本地文件**：v0.1 只检查 `file://` 文档；未保存的 untitled 文档不会启动检查器。
- **不经过 shell**：检查器通过 `spawn(command, args, { shell: false })` 启动，路径和参数不会被 shell 二次解释。
- **超时与限额**：默认 15 秒超时；stdout 超过 4 MB 会终止进程并报错；stderr 日志截断后输出到 `Rua` 面板。
- **状态栏**：显示检查中 / 通过 / 有警告 / 有错误 / 被信任策略暂停；点击状态栏或运行 `Rua: 重新检查当前文件` 可手动重跑。
- **输出日志**：`Rua: 显示检查日志` 打开输出面板，可以看到实际执行的命令、cwd、检查器 stderr。
- **错误可见**：检查器缺失、退出码异常、超时、输出不符合协议 v1 时，会在 Problems 面板给出一条 error 诊断，并在输出面板留下日志（同一错误只弹一次通知）。

## 开发与测试

插件是**纯 JavaScript，无运行时依赖、无需构建步骤**（`extension.js` + `lib/tooling.js`）。

```powershell
cd rua-vscode
npm test
```

测试覆盖：

- 占位符展开与 cwd 解析；
- 协议 v1 解析 / 校验（BOM、版本、severity、空输出、非法坐标）；
- 检查器进程：成功、带诊断退出码 1、非法输出、超时终止、AbortSignal、stdout 超限、可执行文件不存在（ENOENT）。

在 VS Code 中调试：用 VS Code 打开 `rua-vscode` 目录，按 `F5`（`.vscode/launch.json` 已配置
Extension Development Host），打开一个 `.rua` 文件即可。也可以从其他目录启动：

```powershell
code --extensionDevelopmentPath="D:\Projects\Rust\Rua\rua-vscode" "D:\Projects\Rust\Rua\样例.rua"
```

打包（需要能访问 npm 的 `@vscode/vsce`）：

```powershell
cd rua-vscode
npx @vscode/vsce package
```

## 目录

```text
rua-vscode/
├─ package.json                 # 插件清单、语言 / 语法 / 配置贡献点
├─ extension.js                 # VS Code 侧：事件、诊断集合、状态栏
├─ lib/tooling.js               # 纯逻辑：模板展开、协议校验、子进程运行
├─ language-configuration.json  # 注释、括号、缩进
├─ syntaxes/rua.tmLanguage.json # Rua TextMate 语法高亮
├─ PROTOCOL.md                  # 检查器诊断协议 v1（宿主对接看这份）
├─ test/                        # Node 内置测试运行器测试 + 假检查器
└─ .vscode/launch.json          # F5 调试 Extension Development Host
```

## v0.1 边界

- 只做语法高亮 + 诊断（Problems 面板 / 行内波浪线）；**不做** hover、补全、跳转、语义高亮，这些属于后续 `rua-lsp`。
- 一次检查启动一个子进程（不是常驻 LSP）；适合中小项目的保存 / 防抖检查。
- 编译阶段 `CompileError` 目前没有精确 span，协议里以 `phase: "compile"`、第 1 行第 1 列报告；分析 / 语法 / 语义诊断有精确行列与 UTF-8 中文列宽处理。
- 语法高亮是 TextMate 规则，不做完整语法分析；细微的语法错误仍以检查器诊断为准。
- 未实现“启动时预热全部打开文件”；首次打开 / 切到 Rua 文件时触发检查。
- 不提供通用“任意语言插件平台”；宿主接入复用同一个诊断协议和插件，若以后有第二种语言，再按同样结构拆独立插件。