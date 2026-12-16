<#
.SYNOPSIS
    猛人输入法：一条命令编译安卓 APK 和 / 或 Windows 安装包，成品拷到 mengren\安装包\（不进仓库）。

.DESCRIPTION
    把本机编译要的特殊设置都包在这里（原因见 mengren\开发笔记.md）：
      - 从纯英文路径 D:\mengren-dev\shurufa 进入（安卓构建工具不接受中文项目路径）；
      - 安卓的 Rust 中间文件放 D:\mengren-dev\target（NDK 链接器打不开中文真实路径）；
      - 下载走本机 Clash 代理 127.0.0.1:7897；
      - 安卓关掉 Kotlin 增量编译（中英两条路径会让增量缓存记混，报「找不到」官方函数）；
      - Windows 不签名打包（官方 build.ps1 不加 -Sign 时自动 QINGJIAN_UIACCESS=0）。

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File D:\mengren-dev\shurufa\mengren\build.ps1            # 两个都编
    powershell -ExecutionPolicy Bypass -File D:\mengren-dev\shurufa\mengren\build.ps1 -Android   # 只编安卓
    powershell -ExecutionPolicy Bypass -File D:\mengren-dev\shurufa\mengren\build.ps1 -Windows   # 只编 Windows
#>
param([switch]$Android, [switch]$Windows)
$ErrorActionPreference = 'Stop'
if (-not $Android -and -not $Windows) { $Android = $true; $Windows = $true }

$Repo = 'D:\mengren-dev\shurufa'
# 按约定从英文联接 D:\mengren-dev\shurufa 调用时，先解析成真实仓库目录；否则下面清旧包时会因路径含联接而拒绝。
$ProductItem = (Get-Item -LiteralPath $PSScriptRoot).Parent
$ProductRoot = if ($ProductItem.Attributes -band [IO.FileAttributes]::ReparsePoint) {
    [string](@($ProductItem.Target)[0])
} else {
    $ProductItem.FullName
}
if (-not (Test-Path -LiteralPath (Join-Path $ProductRoot 'mengren\build.ps1'))) {
    throw "无法确定仓库目录：$ProductRoot"
}
$Out = Join-Path $ProductRoot 'mengren\安装包'
$Proxy = 'http://127.0.0.1:7897'
New-Item -ItemType Directory -Force $Out | Out-Null
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:LOCALAPPDATA\Programs\Inno Setup 7;" + $env:Path
$env:HTTPS_PROXY = $Proxy
$env:HTTP_PROXY = $Proxy

# 新包校验通过后，每个平台只保留最新包，旧包送入垃圾箱。
function Prune([string]$Pattern, [string]$Keep, [string]$Dir = $Out, [string]$Match = '') {
    Add-Type -AssemblyName Microsoft.VisualBasic
    $outputPath = [IO.Path]::GetFullPath($Dir).TrimEnd('\')
    $currentDirectory = Get-Item -LiteralPath $outputPath -Force
    while ($null -ne $currentDirectory) {
        if ($currentDirectory.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw "不处理链接目录：$($currentDirectory.FullName)"
        }
        $currentDirectory = $currentDirectory.Parent
    }
    foreach ($package in Get-ChildItem -LiteralPath $Dir -File -Filter $Pattern) {
        if ($Match -and $package.Name -notmatch $Match) { continue }
        if ([IO.Path]::GetFullPath($package.DirectoryName).TrimEnd('\') -ne $outputPath) {
            throw "安装包路径越界：$($package.FullName)"
        }
        if ($package.FullName -eq $Keep) { continue }
        if ($package.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "不处理链接文件：$($package.FullName)" }
        [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteFile(
            $package.FullName,
            [Microsoft.VisualBasic.FileIO.UIOption]::OnlyErrorDialogs,
            [Microsoft.VisualBasic.FileIO.RecycleOption]::SendToRecycleBin)
        Write-Host "已移到垃圾箱：$($package.Name)"
    }
}

function Verify-Package([string]$Source, [string]$Destination) {
    if ((Get-FileHash -LiteralPath $Source).Hash -ne (Get-FileHash -LiteralPath $Destination).Hash) {
        throw "安装包复制校验失败：$Destination"
    }
}

$stamp = Get-Date -Format 'yyyyMMdd-HHmm'

if ($Android) {
    $env:CARGO_TARGET_DIR = 'D:\mengren-dev\target'
    Push-Location (Join-Path $Repo 'apps\android')
    try {
        & .\gradlew.bat assembleRelease --console=plain '-Pkotlin.incremental=false' `
            '-Dhttp.proxyHost=127.0.0.1' '-Dhttp.proxyPort=7897' '-Dhttps.proxyHost=127.0.0.1' '-Dhttps.proxyPort=7897'
        if ($LASTEXITCODE -ne 0) { throw "安卓编译失败（退出码 $LASTEXITCODE）" }
    } finally {
        # Gradle / Kotlin 常驻进程会占着调用方的输出管道，后台调用本脚本时会一直等不到结束；编完就停掉
        & .\gradlew.bat --stop | Out-Null
        Get-CimInstance Win32_Process -Filter "Name='java.exe'" |
            Where-Object { $_.CommandLine -match 'KotlinCompileDaemon' } |
            ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
        Pop-Location
    }
    Remove-Item Env:CARGO_TARGET_DIR
    $apk = Join-Path $Out "猛人输入法-安卓-$stamp.apk"
    Copy-Item (Join-Path $Repo 'apps\android\app\build\outputs\apk\release\app-release.apk') $apk
    Verify-Package (Join-Path $Repo 'apps\android\app\build\outputs\apk\release\app-release.apk') $apk
    Prune '猛人输入法-安卓-*.apk' $apk
    Write-Host "安卓：$apk" -ForegroundColor Green
}

if ($Windows) {
    Push-Location $Repo
    try {
        powershell -NoProfile -ExecutionPolicy Bypass -File apps\windows\installer\build.ps1
        if ($LASTEXITCODE -ne 0) { throw "Windows 打包失败（退出码 $LASTEXITCODE）" }
    } finally { Pop-Location }
    $setup = Get-ChildItem (Join-Path $ProductRoot 'target\installer') -Filter '*-setup.exe' | Sort-Object LastWriteTime -Descending | Select-Object -First 1
    $dest = Join-Path $Out "猛人输入法-Windows-$stamp-setup.exe"
    Copy-Item $setup.FullName $dest
    Verify-Package $setup.FullName $dest
    Prune '猛人输入法-Windows-*-setup.exe' $dest
    # 编译目录里的旧安装包也只留这一版（旧版 GitHub 上都有）；剪贴板的独立安装包不在此列
    Prune 'qingjian-*-setup.exe' $setup.FullName (Join-Path $ProductRoot 'target\installer') '^qingjian-\d[^-]*(-dev-[0-9a-f+]+)?-windows-x86_64-setup\.exe$'
    Write-Host "Windows：$dest" -ForegroundColor Green
}

$CacheCleanup = 'D:\mengren-dev\cleanup-cache.ps1'
if (Test-Path -LiteralPath $CacheCleanup) {
    try {
        & $CacheCleanup
    } catch {
        Write-Warning "自动检查编译缓存失败（不影响本次安装包）：$_"
    }
}
