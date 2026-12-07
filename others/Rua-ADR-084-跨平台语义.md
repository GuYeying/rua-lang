# ADR-084：跨平台语义 —— 最小标准库在三个系统上给同一个答案

- 状态：已采纳
- 日期：2026-12-07
- 相关：ADR-037（`std.io` 的 feature 门控）、ADR-081（`std.io` 破坏性操作 + `std.path`）、
  ADR-083（命令行三件套）

## 1. 问题

标准库要"最小且可用"。最小这一半已经做到了（9 个模块，按 feature 编入）；
"可用"这一半在三个系统上并不自动成立 —— 同一份脚本，Windows 与 Linux 会给出
不同结果的地方有六处，其中三处是**真 bug**，三处是**文档写错了**：

| # | 位置 | 症状 | 判定 |
| --- | --- | --- | --- |
| 1 | `io.read_text` | 记事本 / Excel 导出的文件开头有 UTF-8 BOM，脚本读到的第一个字符是 `U+FEFF`：`starts_with("a")` 是 false、第一列字段名对不上 | 真 bug（只在 Windows 上发作） |
| 2 | `path.parent("C:\\a")` | 给 `"C:"`，下一次 `join` 得到 `C:x` —— "盘符相对路径"，语义完全变了 | 真 bug |
| 3 | `path.file_name("C:\\")` | 给 `"C:"` —— 把盘符当成文件名 | 真 bug |
| 4 | `io.rename` | 文档说"Windows 上不覆盖"，实测**是覆盖的**；反过来目录目标在 Unix 上会被顶掉 | 文档错 + 代码补一处检查 |
| 5 | `path.join("C:", "a")` | 给 `C:/a`（Windows 上等于根下的 a），但和盘符相对的 `C:a` 只差一个字符 | 取值含糊 |
| 6 | `io.read_text` 编码 | Windows 上大量文本是 GBK；读不到时静默给 `None` | 需要写明，不需要改 |

第 6 条不改：标准库不做编码探测（猜错比不猜更糟）。口径写进文档：**只读 UTF-8**。

## 2. 决定

### 2.1 BOM 在读取层去掉

`read_text` / `read_all` / `read_line` / `read_text_async` 在返回值之前去掉开头的
`U+FEFF`，只去**一个**，只去**开头**：

- 中间的 `U+FEFF` 是零宽不换行空格的正常用法，不动它。
- 写出去的一律是 UTF-8 无 BOM（`fs::write` 原样写字节）。
- 理由：BOM 是**编码标记**，不是内容。把它留给脚本，等于要求每个读文件的人
  都自己 `if s.starts_with("\u{feff}")` 一次 —— 而这件事只在 Windows 上会忘。

### 2.2 盘符按"带分隔符的根"处理

```
parent("C:\a")   = "C:\"     （以前是 "C:"）
parent("C:\a\b") = "C:\a"
file_name("C:\") = None      （以前是 "C:"）
join("C:", "a")  = "C:\a"    （以前是 "C:/a")
is_absolute("C:foo") = true  （刻意：宁可当绝对，也别让脚本以为是相对）
```

- `parent` 必须把分隔符带上。少一个字符，下游 `join` 的语义就从"根下"变成
  "盘符相对"——这是最难查的那类错：路径看起来对，指向的地方不对。
- `join` 遇到**纯盘符**（`C:`）补 `\`，不是 `/`：`C:\` 是根，`C:/` 也对，但
  `C:` 单独出现时读者分不清。收敛到一种写法。
- `is_absolute("C:foo")` 算绝对，是刻意的取舍：真正的"盘符相对路径"几乎不该
  出现在脚本里，把它当绝对至少会让 `join` 的结果带着盘符，不会悄悄跑到 cwd 下。

### 2.3 `rename`：文件覆盖、目录不覆盖，三平台一致

实测（Rust `std::fs::rename`）：

- Unix → `rename(2)`，覆盖已存在的**文件**。
- Windows → `MoveFileExW(..., MOVEFILE_REPLACE_EXISTING)`，**也覆盖**已存在的文件。
- **目录**：目标不存在时两边都能改名成功；目标存在时 **Windows 一律失败**
  （空目录也是），**Unix 在目标是空目录时成功** —— 它会把这个空目录顶掉。
  这是真正要处理的一条：同一条脚本在 Linux 上删掉了一个目录，在 Windows 上
  报错，脚本作者不可能想到自己的结果取决于操作系统。

所以：文件的覆盖**不改代码**（那是想要的行为），目录的目标存在**先自己判一下**
（`Path::is_dir` 是就抛错），把 Unix 的"顶掉空目录"堵掉。代价是一次 `stat`，
收益是 `rename` 的结果不再依赖平台。之前文档写的"Windows 上不覆盖"是错的，
一并改正。

### 2.4 三平台 CI 是"保证"的唯一形式

本机只有 Windows，读代码判断不了 Linux / macOS。新增 `.github/workflows/ci.yml`：
`windows-latest` / `ubuntu-latest` / `macos-latest` 三份，各跑

1. `cargo test --workspace --all-features`
2. `cargo test --workspace --no-default-features`（最小面：模块缺失要在 `use` 那行报）
3. `cargo build --release --workspace`

**不做** `cargo fmt --check` 与 `clippy -D warnings`：仓库里既有代码有大量格式
diff，一上来就红，红着的 CI 等于没有 CI。要开就先单独提交一次全仓 `cargo fmt`。

## 3. 被否掉的替代

- **读文件时把 `\r\n` 归一成 `\n`**：那会改数据。BOM 是标记可以去掉，换行是内容
  不能动 —— 要按行处理就用 `split_lines()`（它已经吃掉 `\r`）。
- **`read_text` 自动猜 GB18030 / UTF-16**：猜错比不猜更糟，而且"猜"会随环境变。
  要支持就显式加 `read_text_encoding(path, "gbk")`，那是另一个决定。
- **`rename` 在 Windows 上先删目标再改名**：不需要（Rust 已经覆盖），而且会引入
  "删掉了但改名失败"的窗口。
- **按平台给 `path.is_absolute` 不同答案**：`path` 是纯字符串模块，它的卖点就是
  "同一串进来、同一串出去，和平台无关"。

## 4. 后果

- `doc/examples/wc.rua` 读 Windows 上生成的 CSV 不会再数错第一行。
- 从任意目录调用、按脚本目录找资源（ADR-083）+ BOM 去掉，这两条合起来才让
  "脚本拷到别的机器上还能跑"成立。
- 新增测试：`io_ops` 里 `read_text_drops_a_leading_utf8_bom`、
  `rename_overwrites_an_existing_file`、
  `rename_refuses_an_existing_directory_target`、
  `path_handles_windows_drive_roots_the_same_everywhere`。这四条在 Linux / macOS
  上给同样的期望值 —— 它们测的正是"跨平台一致"本身；`rename` 那条在 Linux 上
  是唯一能挂住"顶掉空目录"回归的测试。
- 仍然随平台走、只写进文档的：路径分隔符（`env::cwd` / `script_path` 给原生形式）、
  文件系统大小写敏感、只读文件在 Windows 上删不掉、`print` 输出是 UTF-8
  （`cmd.exe` 需要 `chcp 65001`）。
