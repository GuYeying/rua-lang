# 七组 AOT 基准：解释器 / AOT exe / CPython 三栏对照。
#
#   .\bench\aot\run.ps1                 # 重建 Rust 二进制 + 重建 exe + 跑 7 轮
#   .\bench\aot\run.ps1 -Rounds 11      # 多跑几轮
#   .\bench\aot\run.ps1 -NoBuild        # 不动 cargo（只重出 exe）
#   .\bench\aot\run.ps1 -NoPython       # 机器上没有 python
#
# **每次都会重新 export + build 出 exe。** 这一步不能省：codegen 改了而 exe 是旧的，
# 量出来的就是上一版的数据（ADR-048 §5 第 1 条就是这么来的）。
param(
    [int]$Rounds = 7,
    [switch]$NoBuild,
    [switch]$NoPython
)

$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
$repo = (Resolve-Path (Join-Path $here '..\..')).Path
$rua = Join-Path $repo 'target\release\rua.exe'
$aot = Join-Path $repo 'target\release\rua-aot.exe'
$out = Join-Path $here 'out'

# name / n / 期望的整型返回值（float 项写 $null，不比）
$cases = @(
    @{ name = '01_int';   n = 2000000; want = '1999999000000' },
    @{ name = '02_float'; n = 500000;  want = $null },
    @{ name = '03_call';  n = 200000;  want = '19999900000' },
    @{ name = '04_fib';   n = 26;      want = '121393' },
    @{ name = '05_arr';   n = 300000;  want = '44999850000' },
    @{ name = '06_obj';   n = 2000000; want = '6000000' },
    @{ name = '07_dict';  n = 200000;  want = '39999800000' }
)

if (-not $NoBuild) {
    Write-Host '构建 release（rua-cli / rua-aot）…' -ForegroundColor Cyan
    & cargo build -q --release -p rua-cli -p rua-aot --manifest-path (Join-Path $repo 'Cargo.toml')
    if ($LASTEXITCODE -ne 0) { throw 'cargo build 失败' }
}
foreach ($p in @($rua, $aot)) {
    if (-not (Test-Path $p)) { throw "找不到 $p，先去掉 -NoBuild 跑一次" }
}

New-Item -ItemType Directory -Force -Path $out | Out-Null
$env:RUA_AOT_TIME = '1'

$rows = @()
foreach ($c in $cases) {
    $name = $c.name
    $n = $c.n
    Write-Host ("[{0}] export + build …" -f $name) -ForegroundColor DarkGray
    $ruab = Join-Path $out "$name.ruab"
    $exe = Join-Path $out "$name.exe"
    & $rua export (Join-Path $here "$($name)_aot.rua") -o $ruab | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "$name export 失败" }
    & $aot build $ruab -o $exe | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "$name build 失败" }

    # 解释器侧
    $bench = & $rua bench (Join-Path $here "$name.rua") --n $n --iters $Rounds 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0) { throw "$name bench 失败：$bench" }
    if ($bench -notmatch '(?m)^\s*best\s+([\d.]+)\s+ms') { throw "$name 没解析出 best：`n$bench" }
    $interp = [double]$matches[1]

    # AOT 侧：跑 $Rounds 次取 min，顺带核对返回值
    $aotMs = [double]::MaxValue
    $seen = $null
    for ($k = 0; $k -lt $Rounds; $k++) {
        $run = & $exe 2>&1 | Out-String
        if ($run -match 'time:\s*([\d.]+)ms') {
            $ms = [double]$matches[1]
            if ($ms -lt $aotMs) { $aotMs = $ms }
        }
        foreach ($line in ($run -split "`n")) {
            $t = $line.Trim()
            if ($t -match '^-?[\d.]+$') { $seen = $t; break }
        }
    }

    $ok = '—'
    if ($c.want) { $ok = if ($seen -eq $c.want) { 'ok' } else { "期望 $($c.want) 得到 $seen" } }

    $rows += [pscustomobject]@{
        用例     = $name
        n        = $n
        解释器ms = [math]::Round($interp, 2)
        AOTms    = [math]::Round($aotMs, 2)
        CPython  = $null
        比解释器 = [math]::Round($interp / $aotMs, 2)
        值       = $ok
    }
}

# CPython 侧
$py = @{}
if (-not $NoPython) {
    try {
        $script = Join-Path $here 'aot_bench.py'
        $raw = & python $script $Rounds 2>&1 | Out-String
        foreach ($line in ($raw -split "`n")) {
            if ($line -match '^(\d\d_\w+)\s+([\d.]+)\s*$') { $py[$matches[1]] = [double]$matches[2] }
        }
        if ($py.Count -eq 0) { Write-Host "python 输出没解析出来：`n$raw" -ForegroundColor Yellow }
    }
    catch {
        Write-Host '没有可用的 python，CPython 一栏留空' -ForegroundColor Yellow
    }
}

Write-Host ''
Write-Host ("{0,-9}{1,10}{2,11}{3,11}{4,11}{5,9}{6,9}  {7}" -f '用例', 'n', '解释器ms', 'AOT ms', 'CPython', 'vs 解释', 'vs CPy', '值') -ForegroundColor Cyan
Write-Host ('-' * 88)
foreach ($r in $rows) {
    if ($py.ContainsKey($r.用例)) { $r.CPython = $py[$r.用例] }
    $vsPy = if ($r.CPython) { [math]::Round($r.CPython / $r.AOTms, 2).ToString() } else { '—' }
    Write-Host ("{0,-9}{1,10}{2,11:N2}{3,11:N2}{4,11}{5,9:N2}{6,9}  {7}" -f `
            $r.用例, $r.n, $r.解释器ms, $r.AOTms, $(if ($r.CPython) { '{0:N2}' -f $r.CPython } else { '—' }), `
        $r.比解释器, $vsPy, $r.值)
}
Write-Host ''
Write-Host '比解释器 / vs CPy 都 >1 表示 Rua 更快。' -ForegroundColor DarkGray
