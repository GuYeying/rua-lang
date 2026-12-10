# Structs

> [中文版](./zh/structs.html)

```rua
{{#include ../../examples/structs.rua}}
```

Output:

```text
25
3
116
<Point#0>
true
```

## Definition and construction

```rua
struct Point {
    x: int,
    y: int,
}

let p = Point { x: 3, y: 4 };
```

Field types are mandatory. Without them there is no layout to compute — a `Point` is a fixed-size object at runtime, and the field types decide how it is stored and how the GC walks it.

## Fields are read-write

```rua
print(p.x);        // 3
p.x = 10;          // assignable
```

No `mut`. Mutability is the default, exactly as with variables.

## Methods live in `impl`

```rua
impl Point {
    fn len2(self) -> int {
        return self.x * self.x + self.y * self.y;
    }
}
```

`self` is an explicit parameter — there is no implicit `this`, and no `&self` versus `&mut self` distinction.

## `==` compares field by field

```rua
p == Point { x: 10, y: 4 }      // true
```

Nothing to write by hand. `!=` works the same way.

## `print` does not know about structs

```rua
print(p);           // <Point#0>
```

`<Point#0>` is "type name plus object number". This is deliberate: auto-expanding fields would make logs depend on field order, and nested values would print as one big blob.

To see the fields, read them one by one, or write a `Display`:

```rua
impl Display for Point {
    fn fmt(self) -> string {
        return "(" + self.x.to_string() + ", " + self.y.to_string() + ")";
    }
}
```

## Next

A struct says "all of these exist at once". To say "exactly one of these exists", use an enum.
