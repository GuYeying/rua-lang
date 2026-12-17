# Changelog

## 0.1.0

首个版本：

- Rua 语言注册（`.rua`）、TextMate 语法高亮、语言配置（注释 / 括号 / 自动缩进）。
- 诊断后端：默认运行 `rua check <file> --message-format=json`；可通过 `rua.tooling.*` 指向宿主自定义检查器 exe。
- 诊断协议 v1：stdout 单个 JSON、stderr 日志、退出码 0/1/2；支持跨文件诊断、notes、phase。
- 工作区信任保护、超时终止、stdout 大小限制、AbortSignal 取消。
- 状态栏摘要、`Rua` 输出面板、`Rua: 重新检查当前文件` / `Rua: 显示检查日志` 命令。
- `rua check --message-format=json` CLI 实现与协议文档。