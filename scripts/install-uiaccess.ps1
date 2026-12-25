[CmdletBinding()]
param(
    [string]$BuildDir = ""
)

$ErrorActionPreference = "Stop"
$scriptDir = if ($PSScriptRoot) { $PSScriptRoot } else { Split-Path -Parent $MyInvocation.MyCommand.Path }
$repoRoot = Split-Path -Parent $scriptDir
if ([string]::IsNullOrWhiteSpace($BuildDir)) {
    $candidateSub = Join-Path $repoRoot "target\release-uiaccess\release"
    if (Test-Path -LiteralPath (Join-Path $candidateSub "win-agentd.exe")) {
        $BuildDir = $candidateSub
    } else {
        $BuildDir = Join-Path $repoRoot "target\release-uiaccess"
    }
}

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw "This script must be run in an elevated (Administrator) PowerShell session to trust the local uiAccess certificate, copy binaries into C:\Program Files\WinAgent, and register the logon scheduled task."
}

$daemonSrc   = Join-Path $BuildDir "win-agentd.exe"
$proxySrc    = Join-Path $BuildDir "win-agent-mcp.exe"
$launcherSrc = Join-Path $BuildDir "win-agent-launcher.exe"

if (-not (Test-Path -LiteralPath $daemonSrc)) {
    throw "Missing uiAccess build at '$daemonSrc'. Build first with: cargo build --release --features uiaccess --target-dir target/release-uiaccess"
}
if (-not (Test-Path -LiteralPath $proxySrc)) {
    $fallbackProxy = Join-Path $repoRoot "target\release\win-agent-mcp.exe"
    if (Test-Path -LiteralPath $fallbackProxy) {
        $proxySrc = $fallbackProxy
    } else {
        throw "Missing MCP proxy binary at '$proxySrc'."
    }
}
if (-not (Test-Path -LiteralPath $launcherSrc)) {
    $fallbackLauncher = Join-Path $repoRoot "target\release\win-agent-launcher.exe"
    if (Test-Path -LiteralPath $fallbackLauncher) {
        $launcherSrc = $fallbackLauncher
    } else {
        throw "Missing GUI launcher binary at '$launcherSrc'. Build first with: cargo build --release --workspace"
    }
}

$subject = "CN=WinAgent Local uiAccess"
Write-Host "[1/5] Checking or creating local Authenticode certificate ($subject)..." -ForegroundColor Cyan
$cert = Get-ChildItem Cert:\LocalMachine\My |
    Where-Object { $_.Subject -eq $subject -and $_.NotAfter -gt (Get-Date).AddDays(30) } |
    Sort-Object NotAfter -Descending |
    Select-Object -First 1

if (-not $cert) {
    $cert = New-SelfSignedCertificate `
        -Type CodeSigningCert `
        -Subject $subject `
        -KeyAlgorithm RSA `
        -KeyLength 3072 `
        -HashAlgorithm SHA256 `
        -CertStoreLocation "Cert:\LocalMachine\My" `
        -NotAfter (Get-Date).AddYears(5)
    Write-Host "      Created new code-signing certificate: $($cert.Thumbprint)" -ForegroundColor Green
} else {
    Write-Host "      Reusing existing certificate: $($cert.Thumbprint)" -ForegroundColor Green
}

$tempCer = Join-Path $env:TEMP "winagent-uiaccess-$($cert.Thumbprint).cer"
try {
    Export-Certificate -Cert $cert -FilePath $tempCer -Force | Out-Null
    foreach ($storeName in @("Root", "TrustedPublisher")) {
        $existing = Get-ChildItem "Cert:\LocalMachine\$storeName" | Where-Object { $_.Thumbprint -eq $cert.Thumbprint }
        if (-not $existing) {
            Import-Certificate -FilePath $tempCer -CertStoreLocation "Cert:\LocalMachine\$storeName" | Out-Null
            Write-Host "      Trusted certificate in LocalMachine\$storeName" -ForegroundColor Green
        }
    }
} finally {
    if (Test-Path -LiteralPath $tempCer) {
        Remove-Item -LiteralPath $tempCer -Force -ErrorAction SilentlyContinue
    }
}

function Copy-BinarySafe {
    param(
        [Parameter(Mandatory = $true)][string]$Source,
        [Parameter(Mandatory = $true)][string]$Destination
    )
    $oldPath = "$Destination.old"
    if (Test-Path -LiteralPath $oldPath) {
        Remove-Item -LiteralPath $oldPath -Force -ErrorAction SilentlyContinue
    }
    try {
        Copy-Item -LiteralPath $Source -Destination $Destination -Force -ErrorAction Stop
    } catch {
        if (Test-Path -LiteralPath $Destination) {
            Move-Item -LiteralPath $Destination -Destination $oldPath -Force -ErrorAction Stop
        }
        Copy-Item -LiteralPath $Source -Destination $Destination -Force -ErrorAction Stop
    }
}

$installDir = "C:\Program Files\WinAgent"
Write-Host "[2/5] Stopping any running win-agentd process and copying binaries to $installDir..." -ForegroundColor Cyan
Get-Process -Name "win-agentd*" -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 300

New-Item -ItemType Directory -Force -Path $installDir | Out-Null
$installedDaemon   = Join-Path $installDir "win-agentd.exe"
$installedProxy    = Join-Path $installDir "win-agent-mcp.exe"
$installedLauncher = Join-Path $installDir "win-agent-launcher.exe"

Copy-BinarySafe -Source $daemonSrc   -Destination $installedDaemon
Copy-BinarySafe -Source $proxySrc    -Destination $installedProxy
Copy-BinarySafe -Source $launcherSrc -Destination $installedLauncher

$userStageDir = Join-Path $env:LOCALAPPDATA "Programs\WinAgent"
if (Test-Path -LiteralPath $userStageDir) {
    Copy-BinarySafe -Source $proxySrc -Destination (Join-Path $userStageDir "win-agent-mcp.exe")
    $devDaemon = Join-Path $repoRoot "target\release\win-agentd.exe"
    if (Test-Path -LiteralPath $devDaemon) {
        Copy-BinarySafe -Source $devDaemon -Destination (Join-Path $userStageDir "win-agentd.exe")
    }
}

Write-Host "[3/5] Signing installed binaries for Windows uiAccess=true verification..." -ForegroundColor Cyan
foreach ($bin in @($installedDaemon, $installedProxy, $installedLauncher)) {
    $sig = Set-AuthenticodeSignature -FilePath $bin -Certificate $cert -HashAlgorithm SHA256
    if ($sig.Status -ne "Valid") {
        throw "Authenticode signature validation failed for ${bin}: $($sig.Status) ($($sig.StatusMessage))"
    }
}
Write-Host "      Verified Valid Authenticode signatures on win-agentd.exe, win-agent-mcp.exe, and win-agent-launcher.exe" -ForegroundColor Green

$taskName = "WinAgentDaemon"
$interactiveUser = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name
Write-Host "[4/5] Registering user logon scheduled task '$taskName' for $interactiveUser..." -ForegroundColor Cyan

# Task Scheduler starts Action.Execute via CreateProcessAsUserW, which returns 0x800702E4
# (ERROR_ELEVATION_REQUIRED) when pointed directly at a uiAccess=true manifest. Launching
# win-agent-launcher.exe (a zero-console Windows GUI stub) delegates through ShellExecuteExW
# and Windows Appinfo so win-agentd.exe receives a non-Admin uiAccess=true token cleanly.
$action    = New-ScheduledTaskAction -Execute $installedLauncher
$trigger   = New-ScheduledTaskTrigger -AtLogOn -User $interactiveUser
$principalTask = New-ScheduledTaskPrincipal -UserId $interactiveUser -LogonType Interactive -RunLevel Limited
$settings  = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -MultipleInstances IgnoreNew `
    -RestartCount 3 `
    -RestartInterval (New-TimeSpan -Minutes 1)

Register-ScheduledTask `
    -TaskName $taskName `
    -Action $action `
    -Trigger $trigger `
    -Principal $principalTask `
    -Settings $settings `
    -Description "WinAgent high-speed Windows computer-use daemon (signed uiAccess=true, non-Admin)" `
    -Force | Out-Null

Write-Host "[5/5] Starting '$taskName' and verifying uiAccess=true daemon state..." -ForegroundColor Cyan
Start-ScheduledTask -TaskName $taskName

$deadline = (Get-Date).AddSeconds(6)
$proc = $null
while ((Get-Date) -lt $deadline) {
    $proc = Get-Process -Name "win-agentd" -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($proc) { break }
    Start-Sleep -Milliseconds 250
}
if (-not $proc) {
    $tInfo = Get-ScheduledTaskInfo -TaskName $taskName -ErrorAction SilentlyContinue
    $codeHex = if ($tInfo) { "0x{0:X8}" -f ($tInfo.LastTaskResult -band 0xFFFFFFFF) } else { "unknown" }
    throw "win-agentd did not start after Start-ScheduledTask (LastTaskResult=$codeHex). Check %LOCALAPPDATA%\WinAgent\logs\daemon.log."
}

$logPath = Join-Path $env:LOCALAPPDATA "WinAgent\logs\daemon.log"
$statusLine = ""
if (Test-Path -LiteralPath $logPath) {
    $statusLine = (Get-Content -LiteralPath $logPath -Tail 10 | Where-Object { $_ -match "WinAgent Named Pipe server listening" } | Select-Object -Last 1)
}

Write-Host ""
Write-Host "WinAgent uiAccess=true installation complete:" -ForegroundColor Green
Write-Host "  Daemon   : $installedDaemon (PID $($proc.Id))"
Write-Host "  Launcher : $installedLauncher"
Write-Host "  Proxy    : $installedProxy"
Write-Host "  Task     : $taskName (AtLogOn, RunLevel=Limited, uiAccess=true)"
if ($statusLine) {
    Write-Host "  Log      : $statusLine"
}
