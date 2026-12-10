# Functions

> [中文版](./zh/functions.html)

```rua
{{#include ../../examples/functions.rua}}
```

Output:

```text
25
120
36
49
```

## Return value and tail expression

Both forms work:

```rua
fn square(x: int) -> int {
    return x * x;
}

fn square2(x: int) -> int {
    x * x            // the tail expression is the return value
}
```

The value of the body's last expression is the return value. When a `return` runs, that is what comes back.

## No default parameters

```rua
fn f(a: int, b: int = 1) -> int { ... }    // compile error
```

```text
error: parameter list: expected `)`, found `=`
```

Variadic parameters are unsupported too. For optional behaviour, write two functions or pass `None`:

```rua
fn f(a: int, b: int?) -> int {
    if b == None {
        return a;
    }
    return a + (b as int);
}
```

## Functions are first-class values

```rua
let g = square;
print(g(7));               // 49
xs.map(square);            // also fine as an argument
```

The type is `function(int) -> int`, and it can appear in an annotation:

```rua
fn apply(f: function(int) -> int, x: int) -> int {
    return f(x);
}
```

## Recursion

There is no tail-call optimization, but **frames live on the heap**, not on the OS stack. A million levels of recursion returns normally in 236ms.

## Next

A function must be defined before its name is used, but sometimes you want to write "a piece of logic" right where it is needed — that is a closure.
