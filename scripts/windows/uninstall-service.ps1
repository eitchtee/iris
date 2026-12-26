#Requires -RunAsAdministrator
<#
.SYNOPSIS
Stops and removes IrisHostService, its program and its firewall rules.

.DESCRIPTION
%ProgramData%\Iris, with the service's pairings and shared files, is kept, and so is the
SoftwareSASGeneration policy, which other programs may rely on. The script says how to remove them.
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$name = 'IrisHostService'

if (Get-Service -Name $name -ErrorAction SilentlyContinue) {
    Stop-Service -Name $name
    # Remove-Service needs PowerShell 6.
    sc.exe delete $name | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Removing the service failed with exit code $LASTEXITCODE" }
}
Get-NetFirewallRule -Name $name, "$name-UDP" -ErrorAction SilentlyContinue | Remove-NetFirewallRule
$exe = "$env:ProgramFiles\Iris\iris-host.exe"
if (Test-Path -LiteralPath $exe) { Remove-Item -LiteralPath $exe }

Write-Host "$name is gone. Still there, if you want to remove them too:"
Write-Host "  Pairings and shared files: $env:ProgramData\Iris"
Write-Host '  Policy: Remove-ItemProperty HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System SoftwareSASGeneration'
