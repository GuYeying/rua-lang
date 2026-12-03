# rp_bench 对照：同一批九项基准，CPython 与 Rua 各跑一遍，打印总耗时对比。
#
# 跑法（任选其一）：
#   1) 双击 compare.cmd
#   2) 在本目录执行： .\compare.cmd
#   3) powershell -NoProfile -ExecutionPolicy Bypass -File .\compare.ps1
#
# 兼容 Windows PowerShell 5.1（不需要 PowerShell 7、不需要 pwsh）。
# 找不到可用的 Python 时，用文件里内置的参考值，脚本仍然能跑完。
#
# 口径说明：
#   * 两边都只统计"被测代码"的时间。Rua 侧 `rua bench` 的计时不含编译，
#     且每轮新建 VM、预热一轮后才开始计。
#   * 07_str 两边都只算"构造 + 追加"，不算 join（Python 的 join 是 C 内建，
#     Rua 没有对应物，纳入对比等于拿 C 比解释器）。
#   * 04_fib 的规模参数是 fib(22)；Python 那行的 ops/s 按调用次数算，
#     与 Rua 的 ns/次 不同口径，所以对比只看 ms。

param(
    [int]$Iters = 7,
    [switch]$NoPython
)

$ErrorActionPreference = 'Stop'

$here = $PSScriptRoot
$repo = (Resolve-Path (Join-Path $here '..\..')).Path
$proj = (Resolve-Path (Join-Path $here '..\..\..')).Path
$exe  = Join-Path $repo 'target\release\rua.exe'
$py   = Join-Path $proj 'rp_bench.py'

if (-not (Test-Path -LiteralPath $exe)) {
    Write-Host "找不到 $exe" -ForegroundColor Red
    Write-Host "先构建（在工作区根目录执行）：cargo build --release -p rua-cli" -ForegroundColor Yellow
    exit 1
}

# 九项：Rua 文件 / 规模 / 与 Python 输出里对应的名字前缀
$cases = @(
    @{ file = '01_int.rua';   n = 1000000; key = '整数循环累加' }
    @{ file = '02_float.rua'; n =  500000; key = '浮点乘加' }
    @{ file = '03_call.rua';  n =  200000; key = '函数调用' }
    @{ file = '04_fib.rua';   n =      22; key = '递归 fib' }
    @{ file = '05_list.rua';  n =  100000; key = '列表建' }
    @{ file = '06_dict.rua';  n =  100000; key = '字典写' }
    @{ file = '07_str.rua';   n =   20000; key = '字符串拼接' }
    @{ file = '08_class.rua'; n =  100000; key = '类实例' }
    @{ file = '09_fmt.rua';   n =   50000; key = 'f-string' }
)

# Python 侧的参考值（ms）：CPython 3.13.18 / Windows / 一台普通台式机。
# 只在找不到可用 Python 时使用，表里会标注。
$pyRef = @{
    '整数循环累加' = 53.0
    '浮点乘加'     = 27.0
    '函数调用'     = 16.0
    '递归 fib'     = 3.1
    '列表建'       = 9.5
    '字典写'       = 20.0
    '字符串拼接'   = 3.6
    '类实例'       = 19.0
    'f-string'     = 5.8
}

function Find-Python {
    foreach ($name in @('python', 'python3', 'py')) {
        $cmd = Get-Command $name -ErrorAction SilentlyContinue
        if (-not $cmd) { continue }
        # WindowsApps 里那个是商店存根，执行会弹商店，不是真解释器
        if ($cmd.Source -and $cmd.Source -like '*\WindowsApps\*') { continue }
        try {
            $v = & $cmd.Source --version 2>&1
        } catch {
            continue
        }
        if ("$v" -match 'Python 3\.\d+') { return $cmd.Source }
    }
    return $null
}

# ---------------------------------------------------------------- Python
$pyMs = @{}
$pySource = '参考值（未找到可用 Python）'

if (-not $NoPython -and (Test-Path -LiteralPath $py)) {
    $pyExe = Find-Python
    if ($pyExe) {
        $pySource = (Split-Path $pyExe -Leaf)
        Write-Host "跑 Python（$pyExe），跑 3 遍取最好 …" -ForegroundColor DarkGray
        for ($round = 1; $round -le 3; $round++) {
            $out = & $pyExe $py 2>&1
            foreach ($line in $out) {
                if ($line -match '^(?<name>\S.*?)\s{2,}(?<ms>[\d.]+) ms') {
                    $name = $Matches['name']
                    $ms = [double]$Matches['ms']
                    foreach ($c in $cases) {
                        if ($name.StartsWith($c.key)) {
                            if (-not $pyMs.ContainsKey($c.key) -or $ms -lt $pyMs[$c.key]) {
                                $pyMs[$c.key] = $ms
                            }
                        }
                    }
                }
            }
        }
    } else {
        Write-Host "没找到可用的 Python 3，改用内置参考值。" -ForegroundColor Yellow
    }
}

foreach ($c in $cases) {
    if (-not $pyMs.ContainsKey($c.key) -and $pyRef.ContainsKey($c.key)) {
        $pyMs[$c.key] = $pyRef[$c.key]
    }
}

# ---------------------------------------------------------------- Rua
Write-Host "跑 Rua（$Iters 轮取最好）…" -ForegroundColor DarkGray
$rows = @()
foreach ($c in $cases) {
    $out = & $exe bench (Join-Path $here $c.file) --n $c.n --iters $Iters 2>&1
    if ($LASTEXITCODE -ne 0) {
        Write-Host "Rua 失败（$($c.file)）：" -ForegroundColor Red
        $out | ForEach-Object { Write-Host "  $_" }
        exit 1
    }
    $best = $out | Select-String '^best\s+(?<ms>[\d.]+) ms'
    if (-not $best) {
        Write-Host "解析不出 best（$($c.file)）" -ForegroundColor Red
        $out | ForEach-Object { Write-Host "  $_" }
        exit 1
    }
    $ruaMs = [double]$best.Matches[0].Groups['ms'].Value
    $pyValue = $pyMs[$c.key]
    $ratio = $null
    if ($pyValue -and $pyValue -gt 0) { $ratio = $pyValue / $ruaMs }
    $rows = $rows + (New-Object PSObject -Property @{
        Item   = $c.key
        Python = $pyValue
        Rua    = $ruaMs
        Ratio  = $ratio
    })
}

# ---------------------------------------------------------------- 输出
Write-Host ''
Write-Host ('{0,-16} {1,12} {2,12} {3,10}' -f '项目', 'Python ms', 'Rua ms', 'Python/Rua')
Write-Host ('-' * 56)
foreach ($r in $rows) {
    $p = '-'
    if ($r.Python) { $p = '{0:N2}' -f $r.Python }
    $x = '-'
    if ($r.Ratio) { $x = '{0:N2}x' -f $r.Ratio }
    Write-Host ('{0,-16} {1,12} {2,12} {3,10}' -f $r.Item, $p, ('{0:N2}' -f $r.Rua), $x)
}
Write-Host ('-' * 56)

$pyTotal = 0
$ruaTotal = 0
foreach ($r in $rows) {
    if ($r.Python) { $pyTotal = $pyTotal + $r.Python }
    $ruaTotal = $ruaTotal + $r.Rua
}
if ($pyTotal -gt 0) {
    Write-Host ('{0,-16} {1,12} {2,12} {3,10}' -f '合计', ('{0:N2}' -f $pyTotal), ('{0:N2}' -f $ruaTotal), ('{0:N2}x' -f ($pyTotal / $ruaTotal)))
}

Write-Host ''
Write-Host "Python 数据来源：$pySource" -ForegroundColor DarkGray
Write-Host 'Python/Rua > 1 表示 Rua 更快。单项波动可达 ±20%，看合计量级。' -ForegroundColor DarkGray
