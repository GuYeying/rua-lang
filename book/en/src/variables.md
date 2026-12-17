# Variables

> [中文版](./zh/variables.html)

```rua
{{#include ../../examples/variables.rua}}
```

```text
$> rua run variables.rua
11
2
1
现在它是字符串了
1
[1, 2]
{"k": 1}
```

## No `mut`

A variable declared with `let` is assignable from the start:

```rua
let a = 1;
a = 10;
a += 1;
```

In Rust, "immutable by default" earns its keep by helping the compiler reason about aliasing. Rua has no borrow checking, so that default has nothing to stand on — keeping `mut` would just be noise. So `mut` is not omitted; it does not exist.

The cost is real: **the compiler will not stop you from assigning to something that should not change**. That kind of constraint has to come from small functions, clear names, and tests.

## Shadowing creates a new variable

```rua
let x = 1;
let x = "现在它是字符串了";
```

The second `let x` is a **new binding**, not a change of type on the old one. The old variable is no longer visible, though objects it kept alive on the GC heap do not vanish immediately.

The most common use of shadowing is turning an intermediate value into its final form: build an empty array, fill it, then rebind it to a name that says what it really is.

## Annotations and inference

```rua
let b: int = 2;     // annotation: a contract
let c = 3;          // inference: provisional, c is currently seen as int
```

The difference is not "typed versus untyped", it is **whether the type can be overruled**:

```rua
let s = "x";
let n: int = s;     // compile error: local variable type mismatch
```

```rua
let x = "x";
x = 1;              // no error: x loosens
x = None;           // no error either
```

The same code is an error with an annotation and accepted without one. The rule runs through the whole language and has its own chapter: [An annotation is a contract, inference is provisional](./typing.md).

## Literals carry their shape

```rua
let arr = [1, 2];        // array<int>
let d = #{ "k": 1 };     // dict<string, int>
let nothing = None;      // ?
```

Element types of array and dict literals take part in inference, so `arr`'s elements are seen as `int` and `d`'s keys and values as `string` and `int`. An empty literal infers no element type and needs an annotation (see [Arrays](./arrays.md)).

## Scope

A variable lives inside the pair of `{}` that contains it: function bodies, `if` branches, `for` bodies, block expressions — all of them are scopes.

```rua
fn main() {
    let outer = 1;
    if true {
        let inner = 2;
        print(outer + inner);   // 3
    }
    print(inner);               // compile error: unknown name `inner`
}
```

There is no local `const` and no `static`. Use a top-level `const` for module-level constants; inside functions use `let`, and share cross-scene state through the host.
