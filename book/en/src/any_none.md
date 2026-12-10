# Nullability and any

> [中文版](./zh/any_none.html)

```rua
{{#include ../../examples/any_none.rua}}
```

Output:

```text
None
true
3
2
None
None
3
```

## `T?` simply means "may be None"

```rua
let a: int? = None;
print(a);              // None
print(a == None);      // true

let b: int? = 3;       // with a value it is just an int
print(b);              // 3
```

`int?` is not "another kind of int", it is "an int or None". When it holds a value it behaves exactly like `int`.

## `any` cannot be None

`any` means "any non-empty value". So `let v: any = None;` does not compile.

For "any value, including none", write `any?`.

## Functions can return nullables

```rua
fn find(xs: array<int>, k: int) -> int? {
    for x in xs {
        if x == k {
            return x;
        }
    }
    return None;
}
```

A miss returns `None`. The caller has to know "this may be None", and that is the promise the annotation makes.

## You must confirm before taking the value out

An `int?` cannot be used as an `int` directly:

```rua
let v: int? = find([1], 2);
v + 1                    // compile error: the type cannot be inferred here
```

Two ways forward:

```rua
if v != None {
    print((v as int) + 1);
}

// or make the whole function nullable and pass it out with ?
fn f(v: int?) -> int? {
    return v? + 1;
}
```

## Dicts give you nullability for free

```rua
let d = #{"k": 1};
print(d["zz"]);        // None
```

An out-of-bounds array index, by contrast, is a runtime error. The asymmetry is deliberate: see [Dicts](./dicts.md).

## Next

`as` and `has` are both used when moving from a wide type to a narrow one. The next chapter sorts out which does what.
