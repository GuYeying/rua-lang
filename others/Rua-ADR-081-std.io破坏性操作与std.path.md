# ADR-081 `std.io` 补删除 / 改名 / 建目录，新增 `std.path`

- 状态：已接受（**部分推翻 ADR-037 的一条**）
- 日期：2026-12-07
- 相关：ADR-037（标准库分层）、ADR-068（io 的异步版）、ADR-080（同批方法面补齐）

## 1. 背景

ADR-037 当时把 `remove` / `rename` / `mkdir` 明确挡在外面，理由写在
`std/io.rua` 的头注释里：

> 删除和改名是不可逆的破坏性操作，不该由"一个脚本可能在跑"这件事顺手带进来。
> 宿主真需要就自己注册。

这条理由**站不住**：`write_text` 本来就能覆盖任意文件、`append_text` 能往任意
文件里塞东西 —— 破坏性能力的门在 `io` feature 打开的那一刻就已经开了。把这三个
函数留成"宿主自己注册"，只是让每个想删临时文件的脚本都去写一遍宿主包装，
没有多拦住任何东西。

顺带一个问题：路径操作完全缺失。`join` / `file_name` / `ext` 这些是纯字符串
处理，却只能手写 `index_of` 拼。

## 2. 决策

### 2.1 `io.mkdir` / `io.remove` / `io.rename`：失败即抛错

```rua
io::mkdir("out/reports");              // 递归创建；已存在不算错
io::rename("out/a.txt", "out/b.txt");  // 目标已存在按平台语义报错
io::remove("out/b.txt");               // 文件或空目录
```

三条都按 `write_text` 的既有口径：**失败抛错**。原因同 ADR-037 里对写操作的解释
—— 权限、磁盘、路径写错，脚本都补救不了，静默 `false` 只会让调用点以为做成了。

细节：

- `mkdir` 是**递归**的（`create_dir_all`），已存在不算错。单层语义在脚本里没好处：
  少一级父目录就失败，调用点还得自己补。
- `remove` 只删**文件或空目录**，不做递归删除。递归删是另一个决定（误删的代价
  不对称），真需要就 `list_dir` 自己走一遍。
- `remove` **不存在也抛错**。路径拼错时静默成功，是最难查的一类 bug。
- `rename` 目标已存在时按平台语义报错（Windows 上不覆盖）。
  ⚠️ **这一条是错的，已被 ADR-084 修正**：Rust 的 `fs::rename` 在 Windows 上走
  `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`，**文件也是覆盖的**。只有"目标是个
  目录"才报错 —— 而且这一致是靠 `rua-std` 先 `stat` 一下换来的：`rename(2)` 会把
  目标的**空目录**顶掉，Windows 不会。实测见 ADR-084 §2.3。

每个都配一个 `_async` 版（`remove_async` / `rename_async` / `mkdir_async`），
走同一套池线程投递（ADR-068），语义逐条对齐。

### 2.2 `std.path`：纯字符串，**恒编进来**

```rua
use std::path;

path::join("data", "log.txt");        // data/log.txt
path::file_name("data/log.txt");      // log.txt
path::ext("data/a.tar.gz");           // gz
path::stem("data/a.tar.gz");          // a.tar
path::is_absolute("/tmp");            // true
path::separator();                    // "\\" 或 "/"
```

- 它**不碰文件系统**，所以不挂 `io` feature、默认就编进来（和 `std.result` 一样）。
  拆个路径不该需要"能读写本机文件"的授权。
- 分隔符 `/` 和 `\` **都认**；返回的路径跟着输入风格走。Unix 上 `\` 本是普通字符，
  但把它当分隔符只会让"从 Windows 抄来的路径"少踩一次坑。
- **不消解 `..` / `.`**：那要先决定"相对于谁"，这一层不知道当前工作目录。
- `ext` 对 `.gitignore` 这种点开头的文件名给 `None`（它不是扩展名）。

## 3. 实现

- `Rua/std/io.rua`：三个同步包装 + 三个 `_async` 包装；头注释里那段"没有
  remove / rename / mkdir"改成"**旧说法已作废**（ADR-081）"+ 现在的语义。
- `crates/rua-std/src/lib.rs`：
  - `IO_HOSTS` 增加 6 条 `HostDecl`（同步 3 + 异步 3）。
  - `install_io` 用 `fs::remove_file` / `fs::remove_dir` / `fs::rename` /
    `fs::create_dir_all`；`install_io_async` 用 `thread::spawn_blocking`。
  - `CORE_HOSTS` 增加 7 条 `__std_path_*`，`install_path` 里用纯字符串规则实现
    （`path_sep_of` / `trim_tail` / `path_file_name` / `path_parent` / `path_ext` /
    `path_stem` / `path_is_absolute`）。
  - `SOURCES` 增加 `std.path`（**不挂 feature**）。
- `Rua/std/path.rua`：7 个 `pub fn`，全是裸名宿主函数的包装。

## 4. 测试

`crates/rua/tests/io_ops.rs`（`#![cfg(feature = "io")]`）：

- `mkdir_rename_remove_round_trip`：递归建目录、重复建不报错、写读、改名后旧路径
  不存在、删文件、删空目录。
- `removing_a_missing_path_raises`：删不存在的路径抛"不存在"。
- `async_variants_match_the_blocking_ones`：三个异步版走一遍。
- `path_helpers_are_pure_string_ops`：`join` / `file_name` / `parent` / `ext` /
  `stem` / `is_absolute` 的 13 条输出，含 `\` 当分隔符。

## 5. 文档

- `doc/02` §`std::io` 的函数表补三行，删掉"没有 remove / rename / mkdir"那段；
  新增 §`std::path`；分层表把 `std.path` 记到"恒在"。
- `doc/05` 能力边界：`std.io` 行补三个函数，新增 `std.path` 行；"还是没有的"里
  IO 一行从"删文件、改名、建目录"改成"递归删除、stdin、改属性"。
