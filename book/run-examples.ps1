# 跑遍 src/examples 下所有示例，逐字比对 <name>.expected。
# expected 格式：第一行 `exit:<退出码>`，其余为 stdout（忽略行尾空白与末尾空行）。
param([string]$Exe = '')

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
if (-not $Exe) { $Exe = Join-Path $root '..\Rua\target\release\rua.exe' }
if (-not (Test-Path $Exe)) { throw "找不到 $Exe，先在 Rua/ 下 cargo build -p rua-cli --release" }

$pass = 0; $fail = 0
foreach ($f in Get-ChildItem (Join-Path $root 'src\examples') -Filter *.rua) {
    $expPath = $f.FullName -replace '\.rua$', '.expected'
    if (-not (Test-Path $expPath)) { Write-Host "跳过（无基线）: $($f.Name)" -ForegroundColor Yellow; continue }

    $lines = [IO.File]::ReadAllLines($expPath)
    $wantExit = [int]($lines[0] -replace '^exit:', '')
    # 统一成 LF 再比，避免 Windows 的 CRLF 造成假失败
    $want = ((($lines[1..($lines.Count - 1)]) -join "`n") -replace "`r", '').TrimEnd()

    $got = ((& $Exe run $f.FullName 2>&1 | Out-String -Width 200) -replace "`r", '').TrimEnd()
    $gotExit = $LASTEXITCODE

    if ($gotExit -eq $wantExit -and $got -eq $want) {
        Write-Host "通过: $($f.Name)" -ForegroundColor Green; $pass++
    } else {
        Write-Host "失败: $($f.Name)" -ForegroundColor Red
        Write-Host "  期望 exit=$wantExit"; Write-Host "  实际 exit=$gotExit"
        if ($got -ne $want) { Write-Host "  期望输出:`n$want`n  实际输出:`n$got" }
        $fail++
    }
}
Write-Host "`n$pass 通过, $fail 失败"
if ($fail -gt 0) { exit 1 }