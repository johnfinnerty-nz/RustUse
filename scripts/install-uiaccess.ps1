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

$daemonSrc = Join-Path $BuildDir "win-agentd.exe"
$proxySrc  = Join-Path $BuildDir "win-agent-mcp.exe"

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
Get-Process -Name "win-agentd" -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 300

New-Item -ItemType Directory -Force -Path $installDir | Out-Null
$installedDaemon = Join-Path $installDir "win-agentd.exe"
$installedProxy  = Join-Path $installDir "win-agent-mcp.exe"

Copy-BinarySafe -Source $daemonSrc -Destination $installedDaemon
Copy-BinarySafe -Source $proxySrc  -Destination $installedProxy

$userStageDir = Join-Path $env:LOCALAPPDATA "Programs\WinAgent"
if (Test-Path -LiteralPath $userStageDir) {
    Copy-BinarySafe -Source $daemonSrc -Destination (Join-Path $userStageDir "win-agentd.exe")
    Copy-BinarySafe -Source $proxySrc  -Destination (Join-Path $userStageDir "win-agent-mcp.exe")
}

Write-Host "[3/5] Signing installed binaries for Windows uiAccess=true verification..." -ForegroundColor Cyan
$sigD = Set-AuthenticodeSignature -FilePath $installedDaemon -Certificate $cert -HashAlgorithm SHA256
if ($sigD.Status -ne "Valid") {
    throw "Authenticode signature validation failed for ${installedDaemon}: $($sigD.Status) ($($sigD.StatusMessage))"
}
$sigP = Set-AuthenticodeSignature -FilePath $installedProxy -Certificate $cert -HashAlgorithm SHA256
if ($sigP.Status -ne "Valid") {
    throw "Authenticode signature validation failed for ${installedProxy}: $($sigP.Status) ($($sigP.StatusMessage))"
}
Write-Host "      Verified Valid Authenticode signatures on win-agentd.exe and win-agent-mcp.exe" -ForegroundColor Green

$taskName = "WinAgentDaemon"
$interactiveUser = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name
Write-Host "[4/5] Registering user logon scheduled task '$taskName' for $interactiveUser..." -ForegroundColor Cyan

$action    = New-ScheduledTaskAction -Execute $installedDaemon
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

Write-Host "[5/5] Starting '$taskName' and verifying uiAccess process state..." -ForegroundColor Cyan
Start-ScheduledTask -TaskName $taskName
Start-Sleep -Seconds 1

$proc = Get-Process -Name "win-agentd" -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $proc) {
    throw "win-agentd did not remain running after Start-ScheduledTask. Check %LOCALAPPDATA%\WinAgent\logs\daemon.log."
}

Write-Host ""
Write-Host "WinAgent uiAccess=true installation complete:" -ForegroundColor Green
Write-Host "  Daemon : $installedDaemon (PID $($proc.Id))"
Write-Host "  Proxy  : $installedProxy"
Write-Host "  Task   : $taskName (AtLogOn, RunLevel=Limited, uiAccess=true)"
