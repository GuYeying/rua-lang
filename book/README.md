# Rua 语言手册

用 [mdbook](https://github.com/rust-lang/mdBook) 构建，中英双语，两版源码并列。

```powershell
cargo install mdbook
.\build-book.ps1          # 英文（默认）→ book\site\，中文 → book\site\zh\
```

只想预览一版时用 `mdbook serve en -d site`（英文，默认 3000 端口）或
`mdbook serve zh -d site/zh --port 3001`（中文）。

## 目录约定

```
book/
  en/book.toml  en/src/    英文正文（默认站点），每章一个 .md
  zh/book.toml  zh/src/    中文正文，文件名与英文一一对应
  examples/                两版共用的 .rua 源码与 .expected 基线
  build-book.ps1           双语构建
  run-examples.ps1         逐个跑示例并比对输出
  site/                    构建产物（已 gitignore）
```

两版的正文都用同一条路径引用示例：

```
{{#include ../../examples/xxx.rua}}
```

示例写成独立文件而不是直接贴在正文里，是为了让「文档里的代码」和「能跑的代码」是同一份。贴两份的话，改了一边忘了另一边是常态。

示例的输出是英文的（Rua 的诊断与运行时消息都是英文），所以两版正文里的输出块内容相同，只有叙述语言不同。示例自己 `print` 出来的数据保持原样，不翻译。

## 双语维护

英文版是独立目录，不是 gettext 单源：改中文正文时记得同步 `en/src/` 的同一章。两版页首各有一行互链（`./zh/xxx.html` 与 `../xxx.html`），依赖 `build-book.ps1` 的输出布局，改目录结构时一并改链接。

英文版已覆盖全部 36 章，与中文版逐章对应；两版的章节顺序、示例引用、输出块完全一致，改动时按同一章同步即可。

## 跑示例

```powershell
cargo build -p rua-cli --release
.\target\release\rua.exe run book\examples\hello.rua
```

`run-examples.ps1` 会按 `examples/*.expected` 逐字比对全部示例的输出：

```powershell
.\run-examples.ps1
```
