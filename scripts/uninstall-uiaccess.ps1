[CmdletBinding()]
param(
    [switch]$RemoveCertificate
)

$ErrorActionPreference = "Stop"

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw "Run uninstall-uiaccess.ps1 in an elevated (Administrator) PowerShell session."
}

$taskName = "WinAgentDaemon"
if (Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue) {
    Stop-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue
    Unregister-ScheduledTask -TaskName $taskName -Confirm:$false
    Write-Host "Removed scheduled task '$taskName'." -ForegroundColor Green
}

Get-Process -Name "win-agentd*" -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 300

$installDir = "C:\Program Files\WinAgent"
if (Test-Path -LiteralPath $installDir) {
    Remove-Item -LiteralPath $installDir -Recurse -Force
    Write-Host "Removed directory '$installDir'." -ForegroundColor Green
}

if ($RemoveCertificate) {
    $subject = "CN=WinAgent Local uiAccess"
    foreach ($store in @("My", "TrustedPublisher", "Root")) {
        Get-ChildItem "Cert:\LocalMachine\$store" |
            Where-Object { $_.Subject -eq $subject } |
            ForEach-Object {
                Remove-Item -LiteralPath $_.PSPath -Force
                Write-Host "Removed certificate $($_.Thumbprint) from LocalMachine\$store." -ForegroundColor Green
            }
    }
}
