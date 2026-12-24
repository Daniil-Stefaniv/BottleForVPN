# Проверяет фактические таблицы собранного MSI, а не только исходный WXS.
# Запуск из корня репозитория: & installer/msi/test-msi-prerequisites.ps1 -MsiPath artifacts/Pogrebok-<version>-win-x64.msi

param(
    [Parameter(Mandatory = $true)]
    [string]$MsiPath
)

$ErrorActionPreference = "Stop"

function Assert-True {
    param(
        [bool]$Condition,
        [string]$Message
    )
    if (-not $Condition) { throw $Message }
}

function Get-MsiRows {
    param(
        $Database,
        [string]$Query,
        [string[]]$Fields
    )

    $view = $Database.OpenView($Query)
    try {
        $null = $view.Execute()
        while ($true) {
            $record = $view.Fetch()
            if ($null -eq $record) { break }
            $row = [ordered]@{}
            for ($index = 0; $index -lt $Fields.Count; $index++) {
                $row[$Fields[$index]] = $record.StringData($index + 1)
            }
            [pscustomobject]$row
        }
    } finally {
        $null = $view.Close()
    }
}

$msiFullPath = (Resolve-Path $MsiPath).Path
$windowsInstaller = New-Object -ComObject WindowsInstaller.Installer
$database = $windowsInstaller.OpenDatabase($msiFullPath, 0)

$tables = Get-MsiRows -Database $database -Query 'SELECT `Name` FROM `_Tables`' -Fields "Name"
foreach ($table in "Binary", "CustomAction", "AppSearch", "RegLocator", "InstallExecuteSequence") {
    Assert-True ($tables.Name -contains $table) "В MSI отсутствует обязательная таблица $table"
}

$binary = Get-MsiRows -Database $database -Query 'SELECT `Name` FROM `Binary`' -Fields "Name"
Assert-True ($binary.Name -contains "WebView2Bootstrapper") "В MSI отсутствует встроенный WebView2 Bootstrapper"

$files = Get-MsiRows -Database $database -Query 'SELECT `FileName` FROM `File`' -Fields "FileName"
$installedNames = @($files.FileName | ForEach-Object { ($_ -split '\|')[-1] })
foreach ($rootfsName in "pogrebok-rootfs.tar.gz", "pogrebok-ngate-rootfs.tar.gz") {
    Assert-True ($installedNames -contains $rootfsName) "В MSI отсутствует обязательный файл $rootfsName"
}

$actions = Get-MsiRows -Database $database -Query 'SELECT `Action`, `Type`, `Source`, `Target` FROM `CustomAction`' -Fields ("Action", "Type", "Source", "Target")
$webViewAction = @($actions | Where-Object { $_.Action -eq "InstallWebView2" })
Assert-True ($webViewAction.Count -eq 1) "CustomAction InstallWebView2 отсутствует или продублирован"
$webViewAction = $webViewAction[0]
$actionType = [int]$webViewAction.Type
Assert-True (($actionType -band 63) -eq 2) "InstallWebView2 должен запускать executable из Binary-таблицы"
Assert-True (($actionType -band 1024) -ne 0) "InstallWebView2 должен быть deferred"
Assert-True (($actionType -band 2048) -ne 0) "InstallWebView2 должен работать с повышенными правами"
Assert-True ($webViewAction.Source -eq "WebView2Bootstrapper") "InstallWebView2 ссылается на неверный Binary"
Assert-True ($webViewAction.Target.Trim() -eq "/silent /install") "WebView2 Bootstrapper должен запускаться как /silent /install"

$appSearch = Get-MsiRows -Database $database -Query 'SELECT `Property` FROM `AppSearch`' -Fields "Property"
foreach ($property in "WEBVIEW2_RUNTIME_MACHINE", "WEBVIEW2_RUNTIME_USER") {
    Assert-True ($appSearch.Property -contains $property) "В AppSearch отсутствует $property"
}

$registrySearches = Get-MsiRows -Database $database -Query 'SELECT `Root`, `Key`, `Name` FROM `RegLocator`' -Fields ("Root", "Key", "Name")
$webViewSearches = @($registrySearches | Where-Object {
    $_.Name -eq "pv" -and $_.Key -like "*{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"
})
Assert-True ($webViewSearches.Count -eq 2) "Должны быть ровно два поиска WebView2: machine и user"
Assert-True (@($webViewSearches | Where-Object { $_.Key -like "*WOW6432Node*" }).Count -eq 1) "Неверный machine-wide путь WebView2"
Assert-True (@($webViewSearches | Where-Object { $_.Key -eq "Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" }).Count -eq 1) "Неверный per-user путь WebView2"

$sequence = Get-MsiRows -Database $database -Query 'SELECT `Action`, `Condition`, `Sequence` FROM `InstallExecuteSequence`' -Fields ("Action", "Condition", "Sequence")
$webViewSequence = @($sequence | Where-Object { $_.Action -eq "InstallWebView2" })
Assert-True ($webViewSequence.Count -eq 1) "InstallWebView2 не включён в InstallExecuteSequence"
$condition = $webViewSequence[0].Condition
foreach ($fragment in "NOT REMOVE", "WEBVIEW2_RUNTIME_MACHINE", "WEBVIEW2_RUNTIME_USER", '0.0.0.0') {
    Assert-True ($condition.Contains($fragment)) "Условие InstallWebView2 не содержит: $fragment"
}

$sequenceByAction = @{}
foreach ($row in $sequence) { $sequenceByAction[$row.Action] = [int]$row.Sequence }
Assert-True ($sequenceByAction["EnableWsl"] -gt $webViewSequence[0].Sequence) "WSL должен настраиваться после WebView2"
Assert-True ($sequenceByAction["InstallSvc"] -gt $sequenceByAction["EnableWsl"]) "Служба должна ставиться после настройки зависимостей"

Write-Host "MSI prerequisites: оба rootfs, встроенный WebView2, условия поиска и порядок установки — OK"
