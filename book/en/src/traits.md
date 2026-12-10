# Traits

> [中文版](./zh/traits.html)

```rua
{{#include ../../examples/traits.rua}}
```

Output:

```text
12.56636
9
12.56636
```

## Declare methods, no bodies

```rua
trait Area {
    fn area(self) -> float
}
```

Note that there is **no semicolon and no braces** at the end. Both alternatives are errors:

```text
error: a trait body may only contain method declarations, found `;`
error: trait methods cannot have a body (Rua has no default methods)
```

No default methods is deliberate: with them, working out "which implementation actually runs for this type" takes several hops.

## Implementing

```rua
impl Area for Circle {
    fn area(self) -> float {
        return 3.14159 * self.r * self.r;
    }
}
```

The signature must match the trait exactly, or it is a compile error.

## `has` is an assertion, not a test

This is the most frequently misread part:

```rua
let checked = c has Area;      // if it passes, checked is c
print(checked.area());
```

The **result of `c has Area` is still `c`**, just with its static type narrowed to "the type that implements `Area`". If it does not implement it, execution stops:

```text
runtime error: error raised by script (14:14): `has` assertion failed: this value does not implement Area
```

So `if c has Area { }` is not valid — `has` does not return a bool, and the condition check reports that a branch condition must be a bool.

To "do it if possible, skip otherwise", you need `dyn` patterns in `match` (see [Pattern Matching](./pattern_matching.md)).

## Only trait names are accepted

```rua
c has Circle        // compile error: undefined trait `Circle`
c has int           // compile error: undefined trait `int`
```

The right side of `has` must be a trait. To test "is it this concrete type", use `as`.

## Next

Traits narrow types, and `match` is the only place an enum can be taken apart. Together they are pattern matching.
