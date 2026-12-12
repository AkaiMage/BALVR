# Rebuild the BALVR streamer and headset client, then install the APK.
# Stops the dashboard, the desktop streamer, and SteamVR when they are running so those
# binaries can be replaced.
# Keeps session.json and the streamer's platform-tools. Does not relaunch the dashboard,
# SteamVR, or the headset app.
#
#   powershell -ExecutionPolicy Bypass -File .\rebuild.ps1
#   powershell -ExecutionPolicy Bypass -File .\rebuild.ps1 -Serial <adb-serial>

[CmdletBinding()]
param(
    [string]$Serial
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Root = $PSScriptRoot
Set-Location $Root

$StreamerDir = Join-Path $Root 'build\balvr_streamer_windows'
$PlatformTools = Join-Path $StreamerDir 'platform-tools'
$PlatformToolsStash = Join-Path $env:TEMP 'balvr-rebuild-platform-tools'
$DriverDll = Join-Path $StreamerDir 'bin\win64\driver_balvr_server.dll'
$DashboardExe = Join-Path $StreamerDir 'BALVR Dashboard.exe'
$DesktopExe = Join-Path $StreamerDir 'balvr_desktop_streamer.exe'
$Apk = Join-Path $Root 'build\balvr_client_android\balvr_client_android.apk'
$ClientCargo = Join-Path $Root 'balvr\client_openxr\Cargo.toml'

function Set-EnvDefault([string]$Name, [string[]]$Candidates) {
    $current = [Environment]::GetEnvironmentVariable($Name)
    if ($current -and (Test-Path -LiteralPath $current)) {
        Write-Host "$Name=$current"
        return
    }
    foreach ($candidate in $Candidates) {
        if ($candidate -and (Test-Path -LiteralPath $candidate)) {
            Set-Item -Path "Env:$Name" -Value $candidate
            Write-Host "$Name=$candidate"
            return
        }
    }
    throw "$Name is not set, and none of the usual locations exist: $($Candidates -join ', ')"
}

function Stop-Image([string]$ImageName) {
    $procName = [IO.Path]::GetFileNameWithoutExtension($ImageName)
    $running = @(Get-Process -Name $procName -ErrorAction SilentlyContinue)
    if ($running.Count -eq 0) {
        Write-Host "Not running: $ImageName"
        return
    }
    Write-Host "Stopping $ImageName"
    & taskkill.exe /F /T /IM $ImageName | Out-Host
    if ($LASTEXITCODE -ne 0 -and $LASTEXITCODE -ne 128) {
        # SteamVR helpers can exit with their parent while taskkill runs. Only a survivor is an error.
        Start-Sleep -Milliseconds 500
        if (@(Get-Process -Name $procName -ErrorAction SilentlyContinue).Count -ne 0) {
            throw "taskkill $ImageName failed with exit code $LASTEXITCODE"
        }
    }
}

function Wait-FileUnlocked([string]$Path, [int]$Seconds) {
    if (-not (Test-Path -LiteralPath $Path)) {
        return
    }
    $deadline = (Get-Date).AddSeconds($Seconds)
    do {
        try {
            $stream = [IO.File]::Open($Path, 'Open', 'ReadWrite', 'None')
            $stream.Close()
            return
        } catch {
            Start-Sleep -Seconds 1
        }
    } while ((Get-Date) -lt $deadline)
    throw "Still locked after ${Seconds}s: $Path"
}

function Invoke-Checked([scriptblock]$Command, [string]$What) {
    & $Command
    if ($LASTEXITCODE -ne 0) {
        throw "$What failed with exit code $LASTEXITCODE"
    }
}

function Restore-PlatformTools {
    if (Test-Path -LiteralPath (Join-Path $PlatformTools 'adb.exe')) {
        return
    }
    if (-not (Test-Path -LiteralPath $PlatformToolsStash)) {
        $sdkAdb = Join-Path $env:ANDROID_HOME 'platform-tools\adb.exe'
        if (-not (Test-Path -LiteralPath $sdkAdb)) {
            throw "platform-tools was removed and there is no stash or SDK adb to restore it"
        }
        Write-Host "Restoring platform-tools from the Android SDK"
        New-Item -ItemType Directory -Force -Path $PlatformTools | Out-Null
        Copy-Item -Path (Join-Path $env:ANDROID_HOME 'platform-tools\*') -Destination $PlatformTools -Recurse -Force
        return
    }
    Write-Host "Restoring platform-tools"
    New-Item -ItemType Directory -Force -Path $PlatformTools | Out-Null
    Copy-Item -Path (Join-Path $PlatformToolsStash '*') -Destination $PlatformTools -Recurse -Force
}

# The adb server outlives this script. Started by a plain `& $Adb ...` call it inherits this
# script's stdout and stderr, so anything reading the script's output through a pipe never sees
# the end. Starting it through the shell keeps those handles out of it; later adb calls reuse it.
function Start-AdbServer {
    $process = Start-Process -FilePath $Adb -ArgumentList 'start-server' -WindowStyle Hidden -PassThru
    # ExitCode stays empty unless the handle is opened before the process exits.
    $null = $process.Handle
    $process.WaitForExit()
    if ($process.ExitCode -ne 0) {
        throw "adb start-server failed with exit code $($process.ExitCode)"
    }
}

$ndkCandidates = @(
    (Join-Path $env:LOCALAPPDATA 'Android\Sdk\ndk\26.1.10909125')
)
$sdk = [Environment]::GetEnvironmentVariable('ANDROID_HOME')
if (-not $sdk) { $sdk = [Environment]::GetEnvironmentVariable('ANDROID_SDK_ROOT') }
if (-not $sdk) { $sdk = Join-Path $env:LOCALAPPDATA 'Android\Sdk' }
if (Test-Path -LiteralPath (Join-Path $sdk 'ndk')) {
    $newestNdk = Get-ChildItem -LiteralPath (Join-Path $sdk 'ndk') -Directory | Sort-Object Name -Descending | Select-Object -First 1
    if ($newestNdk) { $ndkCandidates += $newestNdk.FullName }
}

Write-Host '=== toolchain ==='
$clangOnPath = Get-Command clang -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty Source
$clangDir = if ($clangOnPath) { Split-Path -Parent $clangOnPath }
Set-EnvDefault 'LIBCLANG_PATH' @(
    # This external toolchain directory was not renamed with the BALVR source tree.
    (Join-Path $env:LOCALAPPDATA 'alvr-build\llvm\bin'),
    'C:\Program Files\LLVM\bin',
    $(if ($clangDir -and (Test-Path -LiteralPath (Join-Path $clangDir 'libclang.dll'))) { $clangDir })
)
Set-EnvDefault 'JAVA_HOME' @(
    'C:\Program Files (x86)\openjdk-22.0.2_windows-x64_bin\jdk-22.0.2',
    'C:\Program Files\Android\Android Studio\jbr'
)
Set-EnvDefault 'ANDROID_HOME' @($sdk)
if (-not $env:ANDROID_SDK_ROOT) { $env:ANDROID_SDK_ROOT = $env:ANDROID_HOME }
Set-EnvDefault 'ANDROID_NDK_HOME' $ndkCandidates

$packageLine = Select-String -LiteralPath $ClientCargo -Pattern '^\s*package\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $packageLine) {
    throw "No Android package id in $ClientCargo"
}
$PackageName = $packageLine.Matches[0].Groups[1].Value
Write-Host "Package: $PackageName"

$Adb = Join-Path $PlatformTools 'adb.exe'
if (-not (Test-Path -LiteralPath $Adb)) {
    $Adb = Join-Path $env:ANDROID_HOME 'platform-tools\adb.exe'
}
if (-not (Test-Path -LiteralPath $Adb)) {
    throw "adb.exe was not found in the streamer platform-tools or the Android SDK"
}

Write-Host '=== headset ==='
Start-AdbServer
$deviceLines = @(& $Adb devices)
$serials = @()
foreach ($line in $deviceLines) {
    if ($line -match '^(\S+)\s+device$') {
        $serials += $Matches[1]
    }
}
if ($Serial) {
    if ($serials -notcontains $Serial) {
        throw "ADB serial $Serial is not connected.`n$($deviceLines -join [Environment]::NewLine)"
    }
} elseif ($serials.Count -eq 1) {
    $Serial = $serials[0]
} elseif ($serials.Count -eq 0) {
    throw "No authorized headset is connected.`n$($deviceLines -join [Environment]::NewLine)"
} else {
    throw "More than one headset is connected. Pass -Serial.`n$($deviceLines -join [Environment]::NewLine)"
}
Write-Host "Headset: $Serial"

# The dashboard shells out to adb and keeps adb.exe mapped. Stop it before kill-server,
# or platform-tools stays locked and the streamer build cannot replace the directory.
Write-Host '=== stop dashboard and SteamVR ==='
foreach ($image in @(
        'BALVR Dashboard.exe',
        'balvr_desktop_streamer.exe',
        'vrmonitor.exe',
        'vrserver.exe',
        'vrcompositor.exe',
        'vrwebhelper.exe',
        'vrdashboard.exe',
        'vrstartup.exe'
    )) {
    Stop-Image $image
}
Write-Host 'Stopping the adb server so platform-tools can be replaced'
& $Adb kill-server | Out-Host
Start-Sleep -Milliseconds 500
Stop-Image 'adb.exe'
Wait-FileUnlocked $Adb 15
Wait-FileUnlocked $DashboardExe 30
Wait-FileUnlocked $DesktopExe 30
Wait-FileUnlocked $DriverDll 30

if (Test-Path -LiteralPath $PlatformTools) {
    Write-Host "Stashing platform-tools"
    if (Test-Path -LiteralPath $PlatformToolsStash) {
        Remove-Item -LiteralPath $PlatformToolsStash -Recurse -Force
    }
    Copy-Item -LiteralPath $PlatformTools -Destination $PlatformToolsStash -Recurse
}

Write-Host '=== build streamer ==='
$streamerError = $null
try {
    & cargo xtask build-streamer --release --keep-config
    if ($LASTEXITCODE -ne 0) {
        throw "streamer build failed with exit code $LASTEXITCODE"
    }
} catch {
    $streamerError = $_
} finally {
    try {
        Restore-PlatformTools
    } catch {
        if ($streamerError) {
            Write-Warning $_.Exception.Message
        } else {
            $streamerError = $_
        }
    }
}
if ($streamerError) {
    throw $streamerError
}
if (Test-Path -LiteralPath $PlatformToolsStash) {
    Remove-Item -LiteralPath $PlatformToolsStash -Recurse -Force
}

$Adb = Join-Path $PlatformTools 'adb.exe'
if (-not (Test-Path -LiteralPath $Adb)) {
    throw "adb.exe is missing after restoring platform-tools"
}
foreach ($required in @($DashboardExe, $DriverDll)) {
    if (-not (Test-Path -LiteralPath $required)) {
        throw "Streamer build did not produce $required"
    }
}

Write-Host '=== build client ==='
Invoke-Checked { cargo xtask build-client --release } 'client build'
if (-not (Test-Path -LiteralPath $Apk)) {
    throw "Client build did not produce $Apk"
}

Write-Host '=== install APK ==='
Start-AdbServer
& $Adb -s $Serial shell am force-stop $PackageName | Out-Host
& $Adb -s $Serial install -r -d $Apk
if ($LASTEXITCODE -ne 0) {
    throw "adb install failed with exit code $LASTEXITCODE"
}

Write-Host "Installed $PackageName from $Apk"
& $Adb -s $Serial shell pm grant $PackageName android.permission.WRITE_SECURE_SETTINGS
if ($LASTEXITCODE -ne 0) {
    Write-Warning "Could not grant WRITE_SECURE_SETTINGS. The Pico capture button will still take screenshots."
}
Write-Host "Streamer is in $StreamerDir"
Write-Host "Dashboard and SteamVR were left stopped."
