# Assertions: as and has

> [中文版](./zh/assertions.html)

```rua
{{#include ../../examples/assertions.rua}}
```

Output:

```text
3
12.56636
```

## `as` checks the type

```rua
let v: any = 3;
print(v as int);        // 3
```

`as` does not change the value; it checks once: "is this really an int?" If not, execution stops:

```text
runtime error: error raised by script (3:11): `as` assertion failed: this value is not int (or its elements are not)
```

The "or its elements are not" part is for containers: `as array<int>` checks every element recursively.

## `has` checks a trait

```rua
let c: any = Circle { r: 2.0 };
let sure = c has Area;      // sure is "the Circle that implements Area"
print(sure.area());
```

What `has` returns is the checked value itself, only with a narrower static type. That is why you can call methods on it right away — and why it is more useful than `as`.

When it fails:

```text
runtime error: error raised by script (14:14): `has` assertion failed: this value does not implement Area
```

## Both are assertions, not tests

| What you want | How |
| --- | --- |
| confirm a type, crash otherwise | `v as int` |
| confirm a trait implementation, crash otherwise | `v has Area` |
| branch on the two cases | `match` |

Neither `as` nor `has` returns a `bool`. To branch, use `match`; to "stop when wrong", use an assertion.

When the static layer can prove the assertion always holds, `as` is optimized away; when it can prove it always fails, it is a compile error:

```text
error: `as` always fails: the static type here is int, not Id
```

## Conversion is not assertion

To **change** a value, use a function, not `as`:

```rua
print(to_int(3.9));     // 3, truncated toward zero
print(to_float(3));     // 3
```

`as` says "it already is", `to_int` says "make it so". Keeping them apart means readers do not have to look back at static types.

## Next

Types are covered; next, whether type names themselves can be shortened: type aliases.
