# Rua 语言手册

用 [mdbook](https://github.com/rust-lang/mdBook) 构建。

```powershell
cargo install mdbook
mdbook serve --open
```

## 目录约定

- `src/` 是正文，每章一个 `.md`
- `src/examples/` 是章节引用的 `.rua` 源码，正文用 `{{#include examples/xxx.rua}}` 引入
- 示例都必须是能跑的：改完示例要真的跑一遍，把输出贴回正文

示例写成独立文件而不是直接贴在正文里，是为了让「文档里的代码」和「能跑的代码」是同一份。贴两份的话，改了一边忘了另一边是常态。

## 跑示例

```powershell
cargo build -p rua-cli --release
.\target\release\rua.exe run book\src\examples\hello.rua
```
