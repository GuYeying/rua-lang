# Dicts

> [中文版](./zh/dicts.html)

```rua
{{#include ../../examples/dicts.rua}}
```

Output:

```text
{"a": 1, "b": 2}
2
1
{"a": 1, "b": 2, "c": 3}
["a", "b", "c"]
[1, 2, 3]
true
0
None
```

## The `#` on the literal

The `#` in `#{"a": 1}` is required. The reason is that `{"a": 1}` is already taken by blocks — `let x = { ... }` is a block expression. One extra `#` makes the dict literal syntactically unambiguous.

## A missing key returns None, not an error

This is the most important difference from arrays:

| Operation | When the element is missing |
| --- | --- |
| `xs[10]` | runtime error, execution stops |
| `d["zz"]` | returns `None` |

An out-of-bounds array index means the program is wrong (the index arithmetic is off); a missing dict key is a data problem (that key has not been written yet). So one stops, the other yields `None`.

`get` wants an extra default:

```rua
d.get("zz", 0)     // returns 0 when the key is absent
```

Giving `get` one argument too few is a compile error:

```text
error: `dict.get` takes 2 argument(s), got 1
```

## Insertion is assignment

```rua
d["c"] = 3;        // creates the key if it is absent
```

## Ordering

`keys()`, `values()`, and `print` follow **insertion order**, not hash order. That makes output reproducible — the same script run twice prints exactly the same thing.

The cost is that removing an element is a little slower than in a pure hash table (later entries have to shift).

## Next

Containers are done. Next, a piece of code itself becomes a value: functions.
