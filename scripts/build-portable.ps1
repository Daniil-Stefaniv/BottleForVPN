# Сборка portable-дистрибутива Погребка (Windows, CI или локально).
#
# Формирует dist/portable/Pogrebok/: pogrebok-gui.exe, pogrebok.exe,
# pogrebok-daemon.exe, pogrebok-svc.exe (для --install по желанию
# админа), оба appliance/pogrebok*-rootfs.tar.gz и INSTALL.txt; упаковывает в
# artifacts/Pogrebok-portable-<version>-win-x64.zip + SHA256.
#
# Параметры:
#   -RootfsPath  путь к собранному pogrebok-rootfs.tar.gz
#                (артефакт джобы appliance-build; обязателен)
#   -NGateRootfsPath  путь к обязательному rootfs NGate; по умолчанию
#                     ищется рядом с основным rootfs
#   -OutDir      каталог для артефактов (по умолчанию artifacts)
#
# Версия читается из [workspace.package].version через cargo metadata —
# единственный источник правды (рулинг плана M3).

param(
    [Parameter(Mandatory = $true)]
    [string]$RootfsPath,

    # GUI (M4): путь к pogrebok-gui.exe (артефакт джобы gui-build).
    [Parameter(Mandatory = $true)]
    [string]$GuiExePath,

    # Обязательный отдельный rootfs NGate из официальных пакетов КриптоПро.
    # По умолчанию ищется рядом с основным rootfs.
    [string]$NGateRootfsPath = "",

    [string]$OutDir = "artifacts",

    # Каталог раскладки; отдельный путь позволяет проверять сборку, не
    # останавливая GUI и демон из основного portable.
    [string]$LayoutDir = "dist/portable/Pogrebok",

    # Локальная разработка: оставить только раскладку LayoutDir без ZIP.
    [switch]$NoArchive
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path $RootfsPath)) {
    throw "rootfs не найден: $RootfsPath (артефакт appliance-build обязателен)"
}
if (-not (Test-Path $GuiExePath)) {
    throw "pogrebok-gui.exe не найден: $GuiExePath (артефакт gui-build обязателен)"
}

# Проверяем оба rootfs ДО сборки и очистки прежнего portable: неполный
# комплект не должен ни публиковаться, ни заменять рабочую локальную папку.
if ([string]::IsNullOrWhiteSpace($NGateRootfsPath)) {
    # Resolve-Path нужен для CI: при RootfsPath="pogrebok-rootfs.tar.gz"
    # Split-Path -Parent возвращает пустую строку, запрещённую для Join-Path.
    $rootfsFullPath = (Resolve-Path -LiteralPath $RootfsPath).Path
    $NGateRootfsPath = Join-Path (Split-Path -Parent $rootfsFullPath) "pogrebok-ngate-rootfs.tar.gz"
}
if (-not (Test-Path $NGateRootfsPath -PathType Leaf)) {
    throw "NGate rootfs не найден: $NGateRootfsPath. Полный portable обязан включать pogrebok-ngate-rootfs.tar.gz"
}
$NGateRootfsPath = (Resolve-Path -LiteralPath $NGateRootfsPath).Path

# Версия workspace из cargo metadata.
$metadata = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
$version = ($metadata.packages | Where-Object { $_.name -eq "daemon" }).version
if (-not $version) {
    throw "не удалось определить версию workspace (пакет daemon)"
}
Write-Host "Версия: $version"

# Release-сборка трёх бинарников (msvc host).
cargo build --release -p daemon -p cli -p svc
if ($LASTEXITCODE -ne 0) { throw "cargo build --release не удался" }

# Раскладка portable.
$layout = $LayoutDir
if (Test-Path $layout) {
    # Папка может быть текущим каталогом другого процесса: Windows запрещает
    # удалить сам корень, но позволяет безопасно заменить всё его содержимое.
    Get-ChildItem -LiteralPath $layout -Force | Remove-Item -Recurse -Force
}
New-Item -ItemType Directory -Force -Path "$layout/appliance" | Out-Null

Copy-Item "target/release/pogrebok.exe"        $layout
Copy-Item "target/release/pogrebok-daemon.exe" $layout
Copy-Item "target/release/pogrebok-svc.exe"    $layout
Copy-Item $RootfsPath "$layout/appliance/pogrebok-rootfs.tar.gz"
Copy-Item $NGateRootfsPath "$layout/appliance/pogrebok-ngate-rootfs.tar.gz"
Copy-Item $GuiExePath "$layout/pogrebok-gui.exe"
Write-Host "NGate appliance включён: $NGateRootfsPath"

# INSTALL.txt: русский, portable = env-only (спека §11).
@(
    "Погребок $version — portable-вариант (без прав администратора)."
    ""
    "Что здесь лежит:"
    "  pogrebok-gui.exe    — приложение «Погребок» (бутылки, демон, диагностика)"
    "  pogrebok-daemon.exe — демон (запускается из приложения кнопкой «Запустить демона»)"
    "  pogrebok.exe        — служебный CLI (doctor / logs export / upgrade / routes cleanup)"
    "  pogrebok-svc.exe    — служба маршрутов для host-бутылок (НЕ обязательна)"
    "  appliance/          — rootfs аплаенса WSL (используется демоном отсюда)"
    ""
    "Требования:"
    "  - WSL включён в системе ЗАРАНЕЕ (wsl --install --no-distribution + перезагрузка);"
    "  - Microsoft Edge WebView2 Runtime установлен ЗАРАНЕЕ;"
    "    portable-вариант сам WSL и WebView2 не устанавливает."
    ""
    "Ограничения portable:"
    "  - Env: WireGuard, OpenVPN, OpenConnect, openfortivpn и snx-rs в WSL."
    "  - NGate: отдельный appliance/pogrebok-ngate-rootfs.tar.gz включён."
    "  - Host-бутылки — legacy: создание скрыто, существующие профили доступны."
    "    Для них нужна служба маршрутов: pogrebok-svc.exe --install (от администратора)."
    ""
    "Начало работы:"
    "  1) pogrebok-gui.exe   (приложение; при первом запуске — мастер-пароль)"
    "  2) кнопка «Запустить демона» в окне приложения"
    "  3) вкладка «Диагностика» → Doctor (проверка окружения)"
    ""
    "Диагностика: pogrebok doctor, pogrebok logs export."
) | Set-Content -Encoding UTF8 "$layout/INSTALL.txt"

if ($NoArchive) {
    Write-Host "Готово: $layout (portable-папка, без ZIP)"
    exit 0
}

# ZIP + SHA256 для релизного CI; локально используется -NoArchive.
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$zip = "$OutDir/Pogrebok-portable-$version-win-x64.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path "$layout/*" -DestinationPath $zip

$hash = (Get-FileHash $zip -Algorithm SHA256).Hash
"$hash  $(Split-Path $zip -Leaf)" | Set-Content -Encoding ascii "$zip.sha256"

Write-Host "Готово: $zip"
Write-Host "SHA256: $hash"
