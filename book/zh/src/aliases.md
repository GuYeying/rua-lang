# 类型别名

> [English](../aliases.html)

`type` 给类型起短名，**编译期展开**，运行期不存在：

```rua
type Row = array<int>;
type Grid = array<Row>;

struct Board { cells: Grid }

fn first(r: Row) -> int {
    return r[0];
}
```

嵌套别名（`Grid` 里套 `Row`）和链式别名都能解析：

```rua
type A = int;
type B = A;
type C = B;
```

两条硬规则：

| 情况 | 结果 |
| --- | --- |
| `type A = B; type B = A;` | 编译失败：循环定义 |
| `struct Foo { }` + `type Foo = int;` | 编译失败：重复定义 |

`type X = int;` 之后写 `X?` 是**可空**的——可空位挂在**使用处**，不随别名走。否则 `type X = int?;` 会让所有 `X` 都变可空。

## 展开发生在使用点

别名不产生任何运行期表示，静态检查在**每个使用点**把它换掉：参数标注、返回类型、字段类型、局部变量标注都算。

链式别名递归展开，深度上限 32 层——上限是给 `type A = array<A>;` 这种自引用准备的（它不算环，但同样无解）。

## 有测试守着

`crates/rua-analysis/tests/graph.rs` 里有两条：

- `type_alias_expands_under_a_qualified_module_name`：多模块路径下 `Id` 必须展开成 `int`
- `alias_fallback_does_not_swallow_misspelled_types`：拼错的 `Idd` 仍要报"未定义的类型"

第二条是关键。使用点会先给名字加模块前缀（`Id` → `main::Id`），而别名表按裸名登记，所以查找时会在查不到后退回末段。退得太宽就会把拼错的名字也放行 —— 两条测试一起锁住这个边界。

## 为什么别名不是名义类型

有别名但不做"名义类型"（`Id` 与 `int` 严格区分），是因为脚本层不需要它带来的那层隔离，却要付"每个跨类型点都得转换"的成本。别名的作用就是省字。

## 下一章

语言和类型都讲完了。下一章换个视角：会 Rust 的人要注意什么。