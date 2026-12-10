# Pattern Matching

> [中文版](./zh/pattern_matching.html)

```rua
{{#include ../../examples/pattern_matching.rua}}
```

Output:

```text
0
7
3
大
```

## Variant patterns

```rua
match m {
    Msg::Quit => 0,
    Msg::Move(x, y) => x + y,
    Msg::Say(s) => s.len(),
}
```

Both payload forms can be destructured:

```rua
Shape::Circle(r) => ...
Shape::Rect { w, h } => ...
```

`{ w, h }` binds the fields to variables of the same name. To rename, write `{ w: width, h }`.

## Numbers, strings, or-patterns

```rua
0 => print("零"),
1 | 2 => print("小"),
"stop" => ...
_ => print("其它"),
```

`|` folds several patterns into one arm; they must bind the same names (here, none).

## Guards

```rua
x if x > 5 => print("大"),
```

What follows `if` is any bool expression. When the guard fails, matching moves on to the next arm.

## `_` and `v`

- `_` binds nothing
- `v` binds the whole matched value

Both can serve as the catch-all. The difference is that `_` says plainly "not interested", so readers need not hunt for where `v` is used.

## No range patterns

```rua
3..=9 => ...        // compile error: a match arm needs `=>`
```

Ranges only work in `for`. For a range test, write a guard: `x if x >= 3 && x <= 9 =>`.

## Exhaustiveness

An enum needs every variant covered, or a `_` to catch the rest. Open-ended types like `int` and `string` must have a `_`.

## Next

Pattern matching takes data apart; error handling turns failure into data.
