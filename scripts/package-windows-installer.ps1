param(
    [switch]$SkipBuild,
    [switch]$SkipFetch,
    [switch]$SkipInstaller
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

function Get-WorkspaceVersion {
    $cargoToml = Get-Content (Join-Path $root 'Cargo.toml') -Raw -Encoding UTF8
    if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') {
        return $Matches[1]
    }
    throw 'Cargo.toml からバージョンを読み取れませんでした。'
}

function Find-Iscc {
    $cmd = Get-Command 'ISCC.exe' -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $candidates = @(
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "$env:ProgramFiles\Inno Setup 6\ISCC.exe",
        "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe"
    )
    foreach ($candidate in $candidates) {
        if (Test-Path $candidate) { return $candidate }
    }
    return $null
}

$version = Get-WorkspaceVersion

if (-not $SkipFetch) {
    $vendorTools = Join-Path $root 'vendor-tools'
    if (-not (Test-Path (Join-Path $vendorTools 'ffmpeg\bin\ffmpeg.exe')) -or -not (Test-Path (Join-Path $vendorTools 'fonts\NotoSansJP-Black.ttf'))) {
        & (Join-Path $PSScriptRoot 'fetch-tools.ps1')
        if ($LASTEXITCODE -ne 0) { throw "fetch-tools.ps1 failed ($LASTEXITCODE)" }
    }
}

if (-not $SkipBuild) {
    cargo build --release -p aov-app
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release -p aov-app failed ($LASTEXITCODE)" }
}

$exePath = Join-Path $root 'target\release\artoffice-video-maker.exe'
if (-not (Test-Path $exePath)) {
    throw "ビルド済み実行ファイルが見つかりません: $exePath"
}

$distDir = Join-Path $root 'dist'
$stageDir = Join-Path $distDir 'stage'
if (Test-Path $stageDir) {
    Remove-Item -Recurse -Force $stageDir
}
New-Item -ItemType Directory -Force -Path $stageDir | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $stageDir 'tools') | Out-Null

Copy-Item $exePath -Destination (Join-Path $stageDir 'artoffice-video-maker.exe') -Force
Copy-Item (Join-Path $root 'THIRD_PARTY_NOTICES.md') -Destination (Join-Path $stageDir 'THIRD_PARTY_NOTICES.md') -Force

$vendorDir = Join-Path $root 'vendor-tools'
if (-not (Test-Path $vendorDir)) {
    throw "vendor-tools フォルダーが見つかりません: $vendorDir"
}
Copy-Item (Join-Path $vendorDir '*') -Destination (Join-Path $stageDir 'tools') -Recurse -Force

# ステージング構成のみで全ランタイム依存が動作することを自己検証する
$verifyTemp = Join-Path ([System.IO.Path]::GetTempPath()) ("aov-verify-" + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $verifyTemp | Out-Null
$prevBundled = $env:AOV_BUNDLED_ONLY
try {
    $env:AOV_BUNDLED_ONLY = '1'
    $verifyExe = Join-Path $stageDir 'artoffice-video-maker.exe'
    $proc = Start-Process -FilePath $verifyExe -ArgumentList '--verify-runtime', "`"$verifyTemp`"" -Wait -PassThru -NoNewWindow
    if ($proc.ExitCode -ne 0) {
        throw "ステージング済みバイナリの --verify-runtime が失敗しました ($($proc.ExitCode))"
    }
} finally {
    if ($null -eq $prevBundled) {
        Remove-Item Env:AOV_BUNDLED_ONLY -ErrorAction SilentlyContinue
    } else {
        $env:AOV_BUNDLED_ONLY = $prevBundled
    }
    Remove-Item -Recurse -Force $verifyTemp -ErrorAction SilentlyContinue
}

Write-Host "ステージング検証完了: $stageDir"

if ($SkipInstaller) {
    exit 0
}

$iscc = Find-Iscc
if (-not $iscc) {
    throw 'Inno Setup 6 (ISCC.exe) が見つかりません。Inno Setup 6 をインストールしてから再実行してください。'
}

$artifactsDir = Join-Path $root 'artifacts'
New-Item -ItemType Directory -Force -Path $artifactsDir | Out-Null

$issPath = Join-Path $root 'installer\windows\artoffice-video-maker.iss'
& $iscc "/DMyAppVersion=$version" "/DStageDir=$stageDir" "/DOutputDir=$artifactsDir" $issPath
if ($LASTEXITCODE -ne 0) {
    throw "ISCC.exe failed ($LASTEXITCODE)"
}

$installerName = "ARTOFFICE-video-maker-v$version-windows-x64-setup.exe"
$installerPath = Join-Path $artifactsDir $installerName
if (-not (Test-Path $installerPath)) {
    throw "インストーラーが見つかりません: $installerPath"
}
$hash = (Get-FileHash -Algorithm SHA256 -Path $installerPath).Hash.ToLowerInvariant()
$shaPath = "$installerPath.sha256"
[System.IO.File]::WriteAllText($shaPath, "$hash  $installerName`n", [System.Text.Encoding]::ASCII)

Write-Host "Windows インストーラー生成完了: $installerPath"
Write-Host "SHA-256 出力完了: $shaPath"
