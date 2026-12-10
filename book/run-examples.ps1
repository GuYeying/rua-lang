# 跑遍 examples 下所有示例，逐字比对 <name>.expected。
# expected 格式：第一行 `exit:<退出码>`，其余为 stdout（忽略行尾空白与末尾空行）。
param([string]$Exe = '')

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
if (-not $Exe) { $Exe = Join-Path $root '..\Rua\target\release\rua.exe' }
if (-not (Test-Path $Exe)) { throw "找不到 $Exe，先在 Rua/ 下 cargo build -p rua-cli --release" }

$pass = 0; $fail = 0
foreach ($f in Get-ChildItem (Join-Path $root 'examples') -Filter *.rua) {
    $expPath = $f.FullName -replace '\.rua$', '.expected'
    if (-not (Test-Path $expPath)) { Write-Host "跳过（无基线）: $($f.Name)" -ForegroundColor Yellow; continue }

    $lines = [IO.File]::ReadAllLines($expPath)
    $wantExit = [int]($lines[0] -replace '^exit:', '')
    if ($lines.Count -gt 1) {
        $want = ((($lines[1..($lines.Count - 1)]) -join "`n") -replace "`r", '').TrimEnd()
    } else {
        $want = ''
    }

    # 用 System.Diagnostics.Process 而不是 `2>&1`：Windows PowerShell 5.1 会把原生
    # 命令的 stderr 包成 ErrorRecord，既污染比对文本，遇到非零退出码还会直接抛出去。
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $Exe
    $psi.Arguments = 'run "' + $f.FullName + '"'
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $proc = [System.Diagnostics.Process]::Start($psi)
    $soTask = $proc.StandardOutput.ReadToEndAsync()
    $seTask = $proc.StandardError.ReadToEndAsync()
    $proc.WaitForExit()
    $got = (($soTask.Result + $seTask.Result) -replace "`r", '').TrimEnd()
    $gotExit = $proc.ExitCode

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
