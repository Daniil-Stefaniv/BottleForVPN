# Сборка MSI Pogrebok (Windows + WiX v4/v5 CLI; CI: windows-раннер).
#
# Формирует artifacts/Pogrebok-<version>-win-x64.msi + SHA256.
# Версия — из [workspace.package].version (cargo metadata); требует
# собранных release-бинарников (cargo build --release -p daemon -p cli
# -p svc), основного rootfs-артефакта appliance-build и отдельного NGate rootfs.
# В MSI встраивается подписанный Microsoft WebView2 Bootstrapper: скачивается
# автоматически либо принимается через -WebView2BootstrapperPath.
#
# WiX ставится при отсутствии: dotnet tool (глобально) либо choco
# wixtoolset — что доступно на раннере.

param(
    [Parameter(Mandatory = $true)]
    [string]$RootfsPath,

    # GUI (M4): путь к pogrebok-gui.exe (артефакт джобы gui-build).
    [Parameter(Mandatory = $true)]
    [string]$GuiExePath,

    # Обязательный rootfs NGate; по умолчанию ищется рядом с основным.
    [string]$NGateRootfsPath = "",

    # Готовый официальный Evergreen Bootstrapper для офлайн-сборки MSI.
    # По умолчанию скачивается с постоянной ссылки Microsoft и проверяется
    # по Authenticode перед включением в Binary-таблицу установщика.
    [string]$WebView2BootstrapperPath = "",

    [string]$OutDir = "artifacts"
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path $RootfsPath)) {
    throw "rootfs не найден: $RootfsPath (артефакт appliance-build обязателен)"
}
if (-not (Test-Path $GuiExePath)) {
    throw "pogrebok-gui.exe не найден: $GuiExePath (артефакт gui-build обязателен)"
}
if ([string]::IsNullOrWhiteSpace($NGateRootfsPath)) {
    $rootfsFullPath = (Resolve-Path -LiteralPath $RootfsPath).Path
    $NGateRootfsPath = Join-Path (Split-Path -Parent $rootfsFullPath) "pogrebok-ngate-rootfs.tar.gz"
}
if (-not (Test-Path $NGateRootfsPath -PathType Leaf)) {
    throw "NGate rootfs не найден: $NGateRootfsPath. Полный MSI обязан включать pogrebok-ngate-rootfs.tar.gz"
}

if ([string]::IsNullOrWhiteSpace($WebView2BootstrapperPath)) {
    $prerequisitesDir = Join-Path $OutDir "prerequisites"
    New-Item -ItemType Directory -Force $prerequisitesDir | Out-Null
    $WebView2BootstrapperPath = Join-Path $prerequisitesDir "MicrosoftEdgeWebview2Setup.exe"
    $webView2Url = "https://go.microsoft.com/fwlink/p/?LinkId=2124703"
    $downloadError = $null
    for ($attempt = 1; $attempt -le 3; $attempt++) {
        try {
            Write-Host "Скачивание WebView2 Bootstrapper (попытка $attempt из 3)..."
            Invoke-WebRequest -UseBasicParsing -Uri $webView2Url -OutFile $WebView2BootstrapperPath
            $downloadError = $null
            break
        } catch {
            $downloadError = $_
            if ($attempt -lt 3) { Start-Sleep -Seconds (2 * $attempt) }
        }
    }
    if ($null -ne $downloadError) {
        throw "не удалось скачать WebView2 Bootstrapper: $downloadError"
    }
}

$webView2FullPath = (Resolve-Path $WebView2BootstrapperPath).Path
$webView2File = Get-Item $webView2FullPath
if ($webView2File.Length -lt 100000) {
    throw "WebView2 Bootstrapper повреждён или слишком мал: $($webView2File.Length) байт"
}
$webView2Signature = Get-AuthenticodeSignature $webView2FullPath
if ($webView2Signature.Status -ne "Valid" -or
    $null -eq $webView2Signature.SignerCertificate -or
    $webView2Signature.SignerCertificate.Subject -notlike "CN=Microsoft Corporation,*") {
    throw "WebView2 Bootstrapper должен иметь действительную подпись Microsoft Corporation"
}
Write-Host "WebView2 Bootstrapper: $($webView2File.Length) байт, подпись Microsoft действительна"

# WiX CLI: PATH → dotnet tool (пин 6.0.*: WiX 7 требует приёма OSMF EULA,
# wix build без него падает WIX7015) → choco.
if (-not (Get-Command wix -ErrorAction SilentlyContinue)) {
    Write-Host "WiX не найден — устанавливаю dotnet tool (6.0.*)..."
    dotnet tool install --global wix --version "6.0.*"
    if ($LASTEXITCODE -ne 0) {
        Write-Host "dotnet tool не удался — пробую choco wixtoolset..."
        choco install wixtoolset -y
        if ($LASTEXITCODE -ne 0) { throw "не удалось установить WiX" }
    }
}

$metadata = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
$version = ($metadata.packages | Where-Object { $_.name -eq "daemon" }).version
if (-not $version) {
    throw "не удалось определить версию workspace (пакет daemon)"
}
Write-Host "Версия: $version"

if (-not (Test-Path "target/release/pogrebok.exe")) {
    cargo build --release -p daemon -p cli -p svc
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release не удался" }
}

$buildDir = (Resolve-Path "target/release/").Path + [System.IO.Path]::DirectorySeparatorChar
$rootfs = (Resolve-Path $RootfsPath).Path
$ngateRootfs = (Resolve-Path $NGateRootfsPath).Path
$guiExe = (Resolve-Path $GuiExePath).Path

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$msi = "$OutDir/Pogrebok-$version-win-x64.msi"
if (Test-Path $msi) { Remove-Item -Force $msi }

# wix build сам валидирует ICE; -arch x64 обязателен для ProgramFiles64Folder.
wix build `
    -arch x64 `
    -d "ProductVersion=$version" `
    -d "BuildDir=$buildDir" `
    -d "RootfsPath=$rootfs" `
    -d "NGateRootfsPath=$ngateRootfs" `
    -d "GuiExePath=$guiExe" `
    -d "WebView2BootstrapperPath=$webView2FullPath" `
    -o $msi `
    installer/msi/Pogrebok.wxs
if ($LASTEXITCODE -ne 0) { throw "wix build не удался" }

$hash = (Get-FileHash $msi -Algorithm SHA256).Hash
"$hash  $(Split-Path $msi -Leaf)" | Set-Content -Encoding ascii "$msi.sha256"

Write-Host "Готово: $msi"
Write-Host "SHA256: $hash"
