# ADR-080 `dict.get(k, default)` 与 `array.sort_by(key)`

- 状态：已接受
- 日期：2026-12-07
- 相关：ADR-044（`array.sort`）、ADR-030（`T?` 与 `any` 的空性）、ADR-079（写业务脚本时的实测缺口清单）

## 1. 背景

拿一个 45 行的真实脚本（CSV 解析 + 按类别聚合 + 自定义顺序输出）试语言，两处
写不动，都不是"功能缺"，而是**每天都要写的东西被逼成了三行**：

```rua
// ① 累加：键可能还没有 —— 只能两头各写一遍
if total.has(k) {
    total[k] = total[k] + v;
} else {
    total[k] = v;
}

// ② 按外部顺序排：比较器要自己写"谁前谁后"
rows.sort(|a, b| if a.n > b.n { -1 } else if a.n < b.n { 1 } else { 0 });
```

`array` 有 `sort(cmp)`（ADR-044），但没有"给每个元素算个键"的写法；`dict` 有
`has` / `remove`，但没有"没有就用这个"的写法。两件事都属于"语义上只有一个
显然答案，却要调用点自己拼"。

## 2. 决策

### 2.1 `dict.get(k, default)`：强制两个参数，不插入

```rua
let n = m.get("zzz", 0);       // 值是 int
let q = m.get("zzz", None);    // 类型是 `int?`
```

- **必须给默认值**，没有 `get(k)` 这一版。理由与 ADR-079 强制 `Result<T, E>`
  两个参数同一条：`get(k)` 只能返回 `V?`，调用点紧接着还得判一次空，
  而"没有就取这个"本来就是一个动作。少一种写法，静态也少一处歧义。
- **不插入**。`get` 是读，读不该改结构 —— 想写就 `m[k] = v`。
- 返回类型就是值类型 `V`；默认值写 `None` 时是 `V?`（那一支真的可能是空）。
- 默认值要过类型检查：`dict<string, float>` 里 `get("k", "x")` 报
  "默认值类型不匹配：期望 float，实际 string"。
- 区分"没有这个键"和"存了 `None`"仍然靠 `has` —— 这是 §5.4 一直以来的口径，
  `get` 不改变它。

### 2.2 `array.sort_by(key)`：只写键，不写比较

```rua
names.sort_by(|s| s);              // 按字符串本身
rows.sort_by(|r| r.n);             // 按字段
xs.sort_by(|x| 0 - x);             // 降序：键取负
```

- 一个参数，必须是函数；键函数的返回值要是**数字或字符串**，且全体**同一类**
  （与 `sort()` 完全同一条口径，包括"`NaN` 报错"）。
- **稳定排序**：键相同的元素保持原来的先后。
- 原地改，返回 `None` —— 和 `push` / `sort` 同一个约定。
- 键算完、验完才动数组：半途报错时原数组保持原样。
- 不提供 `sort_by_key` / 多键 / 反序参数：降序就是 `0 - x`，多键就把键拼成
  字符串或先物化。少一层 API，语义就不会分叉。

## 3. 实现

- `crates/rua-vm/src/lib.rs`
  - 新增模块级 `enum SortKey { I, F, S }`，把"值 → 键"（`sort_key`）、
    "键不许跨类"（`check_one_class`）、"键比大小"（`cmp_sort_key`）抽成三条，
    `natural_sort` 与 `sort_by` 共用。原先这段逻辑是 `natural_sort` 里的局部
    `enum Key`，`sort_by` 只是第二个使用者。
  - `array_method` 增加 `sort_by` 分支；`dict_method` 增加 `get` 分支（读，
    `Dict::get` 直接给 `Option<&Value>`，不碰写入路径）。
  - 两处"没有方法"的文案列出新方法名。
- `crates/rua-analysis/src/types.rs`：`array` 方法表加 `sort_by`（1 个参数、
  要函数、返回 `None`），`dict` 方法表加 `get`（2 个参数、键按 `K` 查、
  默认值按 `V` 查、返回值 `V` 或 `V?`）。
- `crates/rua-compile/src/emit.rs`：`BUILTIN_METHODS` 登记 `get` / `sort_by`
  —— 这张表漏了不会报错，只会让方法调用静默退成 `any` 或者报"方法名不在符号表里"。

## 4. 测试

- `e2e::dict_get_takes_a_default_and_does_not_insert`：命中 / 未命中 / 不插入
  （`len` 不变）/ 少给参数报错 / 默认值类型不符报错。
- `e2e::sort_by_sorts_on_a_key`：按 `string.len()` 排（稳定，`a, d, bb, ccc`）、
  按取负的键降序、`sort_by(3)` 报"需要函数"。

## 5. 文档

- `doc/02` 数组方法表加 `sort_by(key)`，`sort` 小节补三条口径；字典方法表加
  `get(k, default)`，"读取不存在的键"一节改成"有默认值用 `get`、要区分用 `has`"。
