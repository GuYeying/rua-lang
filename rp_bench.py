"""与 `Rua/bench/rp/*.rua` 等价的 CPython 九项基准。

口径与 `Rua/bench/rp/README.md` 一致：

* 07 不算 `join`（Rua 没有对应物），两边都只比"构造 + 追加"；
* 09 返回 `i` 而不是 `len(s)`（Rua 的 string 没有 len）；
* 04 的规模参数是 22（递归次数，不是迭代次数）。

跑法：`python rp_bench.py [轮数]`，默认 7 轮取最好。
"""

import sys
import time


def b01(n=1_000_000):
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


def b04(n=22):
    return _fib(n)


def b05(n=100_000):
    a = []
    i = 0
    while i < n:
        a.append(i)
        i += 1
    s = 0
    for v in a:
        s += v
    return s


def b06(n=100_000):
    d = {}
    i = 0
    while i < n:
        d[i] = i * 2
        i += 1
    s = 0
    for k in d.keys():
        s += d[k]
    return s


def b07(n=20_000):
    parts = []
    i = 0
    while i < n:
        parts.append("item_" + str(i))
        i += 1
    return len(parts)


class P:
    def __init__(self, x):
        self.x = x

    def double(self):
        return self.x * 2


def b08(n=100_000):
    s = 0
    i = 0
    while i < n:
        p = P(i)
        s += p.double()
        i += 1
    return s


def b09(n=50_000):
    s = ""
    i = 0
    while i < n:
        if i % 10 == 0:
            s = f"{i}:{s}"
        else:
            s = f"{i}"
        i += 1
    return i


CASES = [
    ("01 整数循环累加", b01),
    ("02 浮点乘加", b02),
    ("03 函数调用", b03),
    ("04 递归 fib", b04),
    ("05 列表建", b05),
    ("06 字典写", b06),
    ("07 字符串拼接", b07),
    ("08 类实例", b08),
    ("09 f-string", b09),
]


def main():
    rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 7
    total = 0.0
    results = []
    for name, fn in CASES:
        best = float("inf")
        for _ in range(rounds):
            t0 = time.perf_counter()
            fn()
            dt = (time.perf_counter() - t0) * 1000.0
            if dt < best:
                best = dt
        results.append((name, best))
        total += best
    print(f"{'项目':<16}{'best ms':>10}")
    print("-" * 28)
    for name, ms in results:
        print(f"{name:<16}{ms:>10.2f}")
    print("-" * 28)
    print(f"{'合计':<16}{total:>10.2f}")


if __name__ == "__main__":
    main()
