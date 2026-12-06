# ADR-053：静态 tier 第 1 步——类型事实到位，且覆盖率可查

状态：已采纳
日期：2026-12-06

## 1. 先解决"看不见"

以前判断"某个槽有没有类型事实"只能靠调试打印（`RUA_GC_DEBUG` 那种临时手段）。
这一步先给 `rua-aot stats` 加一个正式开关：

```
RUA_AOT_META=1 rua-aot stats x.ruab
```

每个函数后面跟一段帧信息与旁表明细（槽号、`type_id`、`nullable`、`checked_at`）。
静态 tier 之后每一步的判据都靠它，不能是一次性的 print。

## 2. 标注局部变量：本来就在表里

```
01_int_ann::hot   帧 9 槽，类型旁表 3 条
   r0  type_id=0x103   r2  type_id=0x103   r3  type_id=0x103
```

`let s: int = 0` / `let i: int = 0` 已经是事实（0x103 = `Ty::Int`）。
这条以前没人确认过，现在确认了：**标量标注不缺数据**。

## 3. 具名类型：以前整条被跳过（本次修掉）

`06_obj` 的 `let p: P = P{ x: 0, y: 0 }` 在旁表里什么都没有。根因：
`Ty::is_dynamic()` 把 `Ty::Named(_)` 也算"不确定"（这是类型检查侧的正确取舍——
具名类型的一致性要查符号表），而旁表构造直接 `if is_dynamic() { continue; }`，
于是**所有 struct 类型的槽一条事实都不留**。

对 codegen 来说"这是个 `P`"恰恰是最确定的事实——静态字段偏移全靠它。
修法（`rua-compile/src/emit.rs` 旁表构造处）：`Ty::Named(n)` 先用
`Types::by_name(n)` 解析到 descriptor 下标，取它发的 `type_id` 入表；解析不到才跳过。

修后：

| 用例 | 旁表 |
| --- | --- |
| 01_int 标注版 | r0/r2/r3 = `0x103`（n、s、i） |
| 05_arr 原版 | r0=`0x103`、r2=`0x107`(array, checked_at=3)、r3/r4=`0x103` |
| 06_obj 标注版 | r0=`0x103`、r2=`0x1001`(P)、r3=`0x103` |

三个基准的局部变量现在**全部**有具体类型事实。新增测试
`type_meta_keeps_named_types` 守住这条（断言 slot 0 拿到非内建段的 id）。

## 4. 推迟：`Ty::Inst`（泛型实参保留）

ADR-052 定了"泛型按使用点标注实例化"。但**今天还没有消费者**：
`SlotType` 只装一个 `u32`，实参无处安放，codegen 也还没读旁表。
而新增变体要动 `types.rs` 里 40 处 `Ty::Named` 站点（`compatible`、`narrow`、
`struct_field_tys`、`method_sig`…），现在付这笔改动面换不到任何收益。

推迟到真正要单态化泛型时再加，那时的形状是 `Ty::Inst(String, Vec<Ty>)` +
`SlotType` 扩一个 `args` 位。**记录在此，避免以后重复讨论。**

## 5. 下一步

codegen 读旁表：两个操作数槽都是 `Int`/`Float` 且不可空时，跳过分派，
直接一张单态指令 + 一次 store。判据仍是 CLIF——循环体里不再出现
`icmp_imm eq v, 2 / band / brif` 那组 tag 判断。
