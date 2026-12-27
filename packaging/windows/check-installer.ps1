# Installs, starts, updates and removes open-emulator the way a user would, and fails if any of it
# goes wrong. The release workflow runs it on a clean Windows before anything is published:
#
#   ./packaging/windows/check-installer.ps1 target/dist/open-emulator-Setup-<version>.exe

param([Parameter(Mandatory)] [string] $Installer)
$ErrorActionPreference = 'Stop'

$name = 'open-emulator'
$folder = "$env:LOCALAPPDATA\Programs\$name"
$entry = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$name"
$shortcuts = 'Programs', 'Desktop' | ForEach-Object { "$([Environment]::GetFolderPath($_))\$name.lnk" }
$version = (Get-Item $Installer).BaseName -replace "^$name-Setup-"

# The check ends with the app removed, so it is not for a PC somebody uses it on.
if ((Test-Path $entry) -or (Test-Path $folder)) { throw "$name is installed on this PC, and this check would remove it" }

function Invoke-Installer([string] $arguments) {
    # Not -Wait: that waits for the app as well, which an update starts again.
    $run = Start-Process $Installer $arguments -PassThru
    $null = $run.Handle # without this, ExitCode stays empty
    if (-not $run.WaitForExit(120000)) { throw "the installer is still running after two minutes ($arguments)" }
    if ($run.ExitCode -ne 0) { throw "the installer ended with code $($run.ExitCode) ($arguments)" }
}

# The app with its window open, other than the copy `$before`. It has to stay open for a while, too.
function Wait-App([int] $before) {
    foreach ($second in 1..60) {
        # By its title: from its first moment the app has another window, which has none and shows nothing.
        $app = Get-Process $name -ErrorAction SilentlyContinue | Where-Object { $_.Id -ne $before -and $_.MainWindowTitle -eq $name }
        if ($app) {
            if ($app.WaitForExit(5000)) { throw "the app closed by itself with code $($app.ExitCode)" }
            return $app
        }
        Start-Sleep 1
    }
    throw 'the app did not open its window within a minute'
}

Invoke-Installer '/S'
foreach ($path in @("$folder\$name.exe", "$folder\open-vmm.exe", "$folder\uninstall.exe", "$folder\android\config\avd_config.ini", "$folder\LICENSING.md", "$folder\THIRD-PARTY-LICENSES.txt") + $shortcuts) {
    if (-not (Test-Path $path)) { throw "$path is missing after installing" }
}
$listed = (Get-ItemProperty $entry).DisplayVersion
if ($listed -ne $version) { throw "Apps & features lists version $listed, not $version" }
Write-Host "installed $version"

Start-Process "$folder\$name.exe"
$first = Wait-App 0
Write-Host 'started, and opened its window'

# Android may still be running on the virtual PC while the app is updated. Another program does here, under the
# same name: this PC has no hypervisor. It has to go on, and the new file has to be in place.
$vmm = "$folder\open-vmm.exe"
$new = (Get-FileHash $vmm).Hash
Copy-Item "$env:SystemRoot\System32\ping.exe" $vmm -Force
$phone = Start-Process $vmm '-t 127.0.0.1' -PassThru -WindowStyle Hidden
Invoke-Installer '--updated /S --force-run'
if ($phone.HasExited) { throw 'the update ended the virtual PC' }
if ((Get-FileHash $vmm).Hash -ne $new) { throw 'the update did not replace the running virtual PC' }
if (-not $first.HasExited) { throw 'the copy that was running is still running after the update' }
$null = Wait-App $first.Id
Write-Host 'updated while it was running, and started again'

# The uninstaller goes on in a copy of itself, which -Wait waits for as well.
Start-Process "$folder\uninstall.exe" '/S' -Wait
foreach ($path in @($folder, $entry) + $shortcuts) {
    if (Test-Path $path) { throw "$path is still there after uninstalling" }
}
if (-not $phone.WaitForExit(5000)) { throw 'the virtual PC is still running after uninstalling' }
if (Get-Process $name -ErrorAction SilentlyContinue) { throw 'the app is still running after uninstalling' }
Write-Host 'removed'
