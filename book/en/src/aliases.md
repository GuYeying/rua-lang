# Type Aliases

> [中文版](./zh/aliases.html)

`type` gives a type a short name. It is **expanded at compile time** and does not exist at runtime:

```rua
type Row = array<int>;
type Grid = array<Row>;

struct Board { cells: Grid }

fn first(r: Row) -> int {
    return r[0];
}
```

Nested aliases (`Row` inside `Grid`) and aliased chains both resolve:

```rua
type A = int;
type B = A;
type C = B;
```

Two hard rules:

| Case | Result |
| --- | --- |
| `type A = B; type B = A;` | compile error: cyclic definition |
| `struct Foo { }` + `type Foo = int;` | compile error: duplicate definition |

After `type X = int;`, writing `X?` is **nullable** — nullability attaches at the **use site**, it does not travel with the alias. Otherwise `type X = int?;` would make every `X` nullable.

## Expansion happens at the use site

An alias produces no runtime representation; the static checker substitutes it at **each use site**: parameter annotations, return types, field types, local variable annotations.

Aliased chains expand recursively, up to a depth of 32 — the limit exists for self-referencing shapes like `type A = array<A>;`, which is not a cycle but is just as unsolvable.

## Tests guard it

`crates/rua-analysis/tests/graph.rs` has two:

- `type_alias_expands_under_a_qualified_module_name`: under a multi-module path, `Id` must expand to `int`
- `alias_fallback_does_not_swallow_misspelled_types`: a misspelled `Idd` must still report "undefined type"

The second one is the important half. At a use site the name is first module-qualified (`Id` → `main::Id`), while the alias table is keyed by the bare name, so lookup falls back to the last segment when the qualified name misses. Fall back too loosely and misspellings slip through — the two tests together pin that boundary.

## Why aliases are not nominal types

Aliases exist, but there is no "nominal typing" (where `Id` and `int` are strictly distinct), because the scripting layer does not need the isolation it buys yet would pay the cost of a conversion at every cross-type site. An alias is there to save keystrokes.

## Next

Language and types are done. The next chapter changes the angle: what someone who knows Rust should watch out for.
