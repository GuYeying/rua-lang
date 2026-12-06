"""与 `bench/aot/*.rua` 等价的 CPython 版本，规模逐项对齐（不是 rp/ 那套 1M）。

跑法：`python bench/aot/aot_bench.py [轮数]`，默认 7 轮取最好。
输出每项 best ms，`run.ps1` 会解析这张表。

口径：
* 07_str 不在套件里：Rua 的 `rua bench` 不装 std 的 string 方法，而且那条负载是
  分配瓶颈（CPython 引用计数为 1 时原地扩容），不是 codegen 能管的事。
* 05_arr 的求和按**下标**写，和 Rua 侧逐字对应。改成 `for v in a` 会快 35%
  （CPython 的列表迭代在 C 层），但那就不再是同一个负载了。
* 06_obj 用 `__slots__`：不走 `__slots__` 的 CPython 实例是 dict 支撑的，慢 3 倍以上，
  比出来的不是"字段读写"的差。
* 02_float 的返回值不参与比较，只防被优化掉。
"""

import sys
import time


def b01(n=2_000_000):
    s = 0
    i = 0
    while i < n:
        s += i
        i += 1
    return s


def b02(n=500_000):
    x = 1.0
    i = 0
    while i < n:
        x = x * 1.0000001 + 0.5
        i += 1
    return x


def _add(a, b):
    return a + b


def b03(n=200_000):
    s = 0
    i = 0
    while i < n:
        s = _add(s, i)
        i += 1
    return s


def _fib(n):
    if n < 2:
        return n
    return _fib(n - 1) + _fib(n - 2)


def b04(n=26):
    return _fib(n)


def b05(n=300_000):
    a = []
    i = 0
    while i < n:
        a.append(i)
        i += 1
    s = 0
    i = 0
    while i < n:
        s += a[i]
        i += 1
    return s


class P:
    __slots__ = ("x", "y")

    def __init__(self):
        self.x = 0
        self.y = 0


def b06(n=2_000_000):
    p = P()
    i = 0
    while i < n:
        p.x = p.x + 1
        p.y = p.y + 2
        i += 1
    return p.x + p.y


def b07(n=200_000):
    d = {}
    i = 0
    while i < n:
        d[i] = i * 2
        i += 1
    s = 0
    i = 0
    while i < n:
        s += d[i]
        i += 1
    return s


CASES = [
    ("01_int", b01),
    ("02_float", b02),
    ("03_call", b03),
    ("04_fib", b04),
    ("05_arr", b05),
    ("06_obj", b06),
    ("07_dict", b07),
]


def main():
    rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 7
    print(f"{'case':<10}{'ms':>10}")
    for name, fn in CASES:
        best = float("inf")
        for _ in range(rounds):
            t0 = time.perf_counter()
            fn()
            dt = (time.perf_counter() - t0) * 1000.0
            if dt < best:
                best = dt
        print(f"{name:<10}{best:>10.3f}")


if __name__ == "__main__":
    main()
