# 构建中英双语手册。
#
#   .\build-book.ps1
#
# 英文版是默认站点，输出到 book\site\；中文版输出到 book\site\zh\。
# 两版页面里的语言切换链接（./zh/xxx.html 与 ../xxx.html）与输出根无关，
# 只依赖 zh 是根下的子目录。
# 顺序不能颠倒：英文构建会清空 book\site\，所以英文必须先建、中文后建。
#
# 只预览某一版：mdbook serve en -d site               （英文，默认 3000 端口）
#               mdbook serve zh -d site/zh --port 3001 （中文）

$ErrorActionPreference = 'Stop'

$root = $PSScriptRoot
$mdbook = 'D:\Rust\.cargo\bin\mdbook.exe'
if (-not (Test-Path $mdbook)) {
    $cmd = Get-Command mdbook -ErrorAction SilentlyContinue
    if (-not $cmd) { throw '找不到 mdbook：请把它加进 PATH，或修改本脚本里的 $mdbook 路径' }
    $mdbook = $cmd.Source
}

Push-Location $root
try {
    & $mdbook build en -d site
    if ($LASTEXITCODE -ne 0) { throw "英文版构建失败（exit $LASTEXITCODE）。若浏览器或资源管理器正开着 book\site，先关掉再重试：mdbook 需要清空输出目录。" }

    & $mdbook build zh -d site/zh
    if ($LASTEXITCODE -ne 0) { throw "中文版构建失败（exit $LASTEXITCODE）" }
}
finally {
    Pop-Location
}

Write-Host ''
Write-Host "英文版（默认）：$root\site\index.html"
Write-Host "中文版：        $root\site\zh\index.html"
