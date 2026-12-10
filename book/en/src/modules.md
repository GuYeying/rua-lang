# Modules

> [中文版](./zh/modules.html)

```rua
{{#include ../../examples/modules.rua}}
```

Output:

```text
6
1
```

## Two kinds of module

| Form | How | Use |
| --- | --- | --- |
| inline | `mod util { ... }` | grouping inside one file |
| file | `util.rua` plus `use util;` | splitting across files |

## Inline mod

```rua
mod util {
    pub fn twice(x: int) -> int {
        return x * 2;
    }
}

util::twice(3)
```

Access uses the full path `util::twice`. `pub` marks "this is meant for outside use" — for now a `fn` can also be called from outside without `pub`, so `pub` is mostly a statement of intent for readers; tightening that is future work.

## File modules

A module's name comes from the **file name**:

```text
game/
├── main.rua
└── entity.rua        # module name entity
```

In `main.rua`:

```rua
use entity;

fn main() {
    let e = entity::Entity { hp: 10 };
}
```

`use entity;` looks for `entity.rua` beside it. When the file is missing it is a compile error:

```text
error: module `entity` was not found (expected the file entity.rua)
  = check the `use` path, or make sure the file is under the loader root
```

## The standard library needs an explicit use

```rua
use std::math;
```

`std` is a reserved namespace. There is no `use std::math as m` alias import — when you want it short, use the method form (`n.clamp(0, 5)`).

## Only declarations at the top level

`use`, `fn`, `struct`, `enum`, `trait`, `impl`, `mod`, `type`. There are no top-level statements; all code lives in functions.

## Next

The syntax tour is nearly done, but one kind of function has not been covered: the one that does not run immediately — `async fn`.
