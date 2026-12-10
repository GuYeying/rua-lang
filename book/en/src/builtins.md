# Builtin Functions

> [中文版](./zh/builtins.html)

```rua
{{#include ../../examples/builtins.rua}}
```

Output:

```text
42
1.5
true
[1, 2]
Point
["x", "y"]
1
None
3
3
```

## The whole set

These are all of them, declared in `rua-bytecode/src/builtin.rs`:

| Name | Args | Effect |
| --- | --- | --- |
| `print(v)` | 1 | output, through a replaceable sink |
| `to_string(v)` | 1 | the same rendering as `print` |
| `to_int(v)` | 1 | to integer; floats truncate toward zero |
| `to_float(v)` | 1 | to float |
| `reflect.type_of(v)` | 1 | the type object |
| `reflect.name(t)` | 1 | the type's name |
| `reflect.fields(t)` | 1 | array of field names |
| `reflect.get(v, name)` | 2 | read a field; `None` when absent |

`implements` is in the enum as well, but **no user code can write it** — the compiler generates it for `has` and `dyn` patterns, so that "the assertion says it implements" and "the pattern says it does not" can never disagree.

## Why the `reflect.` prefix

`type_of` / `name` / `fields` hang under `reflect` rather than being bare names, because bare names would pollute the script's namespace — a script writing `let name = ...` would collide.

`reflect` and `std::reflect` are the same thing: `reflect::name(t)` is equivalent to `std::reflect::name(t)`.

## What is not there

- calling `type_of(v)` as a bare name: compile error, `unknown function `type_of``
- `typeof` / `size_of` / `format`
- `panic`: the static layer types it as `never`, but scripts are not encouraged to use it for error handling

## Next

That completes the language itself. The next chapter changes the angle: if you know Rust, what habits need to change.
