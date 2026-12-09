# Godot 4.4 GDScript 侧对照基准：七组，逐条对应 `bench/aot/0N_*.rua`。
#
#   .\bench\godot\run.ps1                       # 用 PATH 里的 godot
#   .\bench\godot\run.ps1 -Godot "C:\godot\Godot_v4.4.1-stable_win64_console.exe"
#   .\bench\godot\run.ps1 -Rounds 5             # 多跑几轮取最小值
#
# 用的是 **console 版**（`..._console.exe`）：普通版不往 stdout 写东西，
# 拿不到结果。headless 只是为了不起窗口，脚本本身不需要任何节点。
param(
    [string]$Godot = 'godot',
    [int]$Rounds = 3
)

$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot

# 和 run.ps1（Rua 侧）同一组 n，改一边就要改另一边，否则比的是不同负载。
$cases = @(
    @{ name = '01_int';   n = 2000000 },
    @{ name = '02_float'; n = 500000 },
    @{ name = '03_call';  n = 200000 },
    @{ name = '04_fib';   n = 26 },
    @{ name = '05_arr';   n = 300000 },
    @{ name = '06_obj';   n = 2000000 },
    @{ name = '07_dict';  n = 200000 }
)

foreach ($c in $cases) {
    $best = [double]::MaxValue
    $value = ''
    for ($k = 0; $k -lt $Rounds; $k++) {
        $out = & $Godot --headless --path $here -s "$($c.name).gd" -- $c.n 2>&1 | Out-String
        if ($out -match '(?m)^best\s+([\d.]+)\s+ms\s+value\s+(\S+)') {
            $ms = [double]$matches[1]
            $value = $matches[2]
            if ($ms -lt $best) { $best = $ms }
        }
    }
    if ($best -eq [double]::MaxValue) { throw "$($c.name) 没跑出结果" }
    Write-Host ("{0,-9} n={1,-9} {2,9:N2} ms   value {3}" -f $c.name, $c.n, $best, $value)
}
