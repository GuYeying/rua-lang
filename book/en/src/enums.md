# Enums

> [中文版](./zh/enums.html)

```rua
{{#include ../../examples/enums.rua}}
```

Output:

```text
3.14159
6
0
```

## Three forms of variant

```rua
enum Shape {
    Circle(float),                  // one payload
    Rect { w: float, h: float },    // named fields
    Empty,                          // no payload
}
```

All three can be mixed in one enum. At runtime it is uniformly "object plus tag"; the form only affects how you read it.

## Construction needs the enum name

```rua
Shape::Circle(1.0)
Shape::Rect { w: 2.0, h: 3.0 }
Shape::Empty
```

Writing just `Circle(1.0)` does not compile — `Circle` is not in scope.

## How it splits work with struct

| | struct | enum |
| --- | --- | --- |
| Means | **all** fields exist together | **exactly one** variant exists |
| Construct | `Point { x: 1, y: 2 }` | `Shape::Circle(1.0)` |
| Read | `p.x` | only through `match` |

You cannot reach an enum's field with `.field` — the static layer does not know which variant it holds. It has to go through `match` first.

## `print` also gives just the tag

```rua
print(Shape::Circle(1.5));      // <Shape#0>
```

Same as structs. `Result` prints as `Ok(1)` only because the standard library gives it a `Display`.

## Exhaustiveness

When `match`ing an enum, every variant needs an arm, otherwise it is a compile error:

```text
error: `match` is not exhaustive: enum `Shape` still has variant(s) `Empty` without an arm (add them, or add a `_ => ...` arm)
```

This is not a style rule; it is the precondition for pinning down the `match`'s result type.

## Next

Enums give "several shapes"; traits give "several types sharing one set of methods".
