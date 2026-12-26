#Requires -RunAsAdministrator
<#
.SYNOPSIS
Installs IrisHostService, with which paired clients can use the Windows lock screen and UAC prompts.

.DESCRIPTION
Read docs/WINDOWS_UNLOCK.md first: every paired client gets full control of this computer.

The script copies iris-host.exe to %ProgramFiles%\Iris, creates %ProgramData%\Iris for
administrators only, lets services send Ctrl+Alt+Del (SoftwareSASGeneration = 3), opens the port
in Windows Firewall, and starts the service as LocalSystem. Run it again to update or to change
the options.

.PARAMETER ExePath
The program to install. Defaults to the one from the release archive, or else to what
"cargo build --release -p iris-host" makes.

.PARAMETER Port
The TCP port that clients connect to.

.PARAMETER ImportPairingsFrom
A data folder, usually "$env:APPDATA\Iris", whose identity and paired clients the service takes
over. Without any, the service refuses every client. Replaces what the service had.

.EXAMPLE
.\install-service.ps1 -ImportPairingsFrom "$env:APPDATA\Iris"
#>
[CmdletBinding()]
param(
    [string]$ExePath = $(
        $released = "$PSScriptRoot\..\..\iris-host.exe"
        if (Test-Path -LiteralPath $released) { $released }
        else { "$PSScriptRoot\..\..\target\release\iris-host.exe" }
    ),
    [ValidateRange(1, 65535)][int]$Port = 7890,
    [string]$ImportPairingsFrom
)

$ErrorActionPreference = 'Stop'
$name = 'IrisHostService'
$installDir = "$env:ProgramFiles\Iris"
$dataDir = "$env:ProgramData\Iris"
$exe = "$installDir\iris-host.exe"
$system = [System.Security.Principal.SecurityIdentifier]'S-1-5-18'
$administrators = [System.Security.Principal.SecurityIdentifier]'S-1-5-32-544'

function Assert-ExitCode([string]$What) {
    if ($LASTEXITCODE -ne 0) { throw "$What failed with exit code $LASTEXITCODE" }
}

# Every user may create folders in ProgramData. One that somebody else prepared could hold
# pairings of theirs, so only a folder that this script made is used again.
function Initialize-DataDir {
    if (Test-Path -LiteralPath $dataDir) {
        $acl = Get-Acl -LiteralPath $dataDir
        $owner = $acl.GetOwner([System.Security.Principal.SecurityIdentifier])
        $isLink = (Get-Item -LiteralPath $dataDir -Force).Attributes -band [IO.FileAttributes]::ReparsePoint
        if ($isLink -or $owner -ne $administrators -or -not $acl.AreAccessRulesProtected) {
            throw "$dataDir was not made by this script. Check what is in it, remove it, and try again."
        }
        return
    }
    New-Item -ItemType Directory -Path $dataDir | Out-Null
    $acl = New-Object System.Security.AccessControl.DirectorySecurity
    $acl.SetOwner($administrators)
    $acl.SetAccessRuleProtection($true, $false)
    foreach ($sid in $system, $administrators) {
        $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule(
                    $sid, 'FullControl', 'ContainerInherit, ObjectInherit', 'None', 'Allow')))
    }
    Set-Acl -LiteralPath $dataDir -AclObject $acl
    if (Get-ChildItem -LiteralPath $dataDir -Force) {
        throw "Somebody put files in $dataDir while it was being made. Remove it and try again."
    }
}

function Import-Pairings {
    $clients = "$ImportPairingsFrom\trusted_clients.json"
    if (-not (Test-Path -LiteralPath $clients)) { throw "No paired clients in $ImportPairingsFrom" }
    # The identity and certificate too, so that clients recognize this computer.
    foreach ($file in 'identity.key', 'tls.pem', 'trusted_clients.json') {
        Copy-Item -LiteralPath "$ImportPairingsFrom\$file" -Destination $dataDir -Force
    }
    # Missing until a client is blocked.
    $blocked = "$ImportPairingsFrom\blocked_clients.json"
    if (Test-Path -LiteralPath $blocked) { Copy-Item -LiteralPath $blocked -Destination $dataDir -Force }
    elseif (Test-Path -LiteralPath "$dataDir\blocked_clients.json") { Remove-Item -LiteralPath "$dataDir\blocked_clients.json" }
    Write-Host 'These clients can now control this computer, also while it is locked:'
    foreach ($client in (Get-Content -LiteralPath $clients -Raw | ConvertFrom-Json)) {
        Write-Host "  $($client.label) ($($client.device_id))"
    }
}

if (-not (Test-Path -LiteralPath $ExePath -PathType Leaf)) {
    throw "$ExePath does not exist. Run: cargo build --release -p iris-host"
}
$service = Get-Service -Name $name -ErrorAction SilentlyContinue
if ($service) { Stop-Service -Name $name }

Initialize-DataDir
if ($ImportPairingsFrom) { Import-Pairings }

# Not run from where it was built: whoever can replace the file becomes LocalSystem.
New-Item -ItemType Directory -Path $installDir -Force | Out-Null
Copy-Item -LiteralPath $ExePath -Destination $exe -Force

Set-ItemProperty -Path 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System' `
    -Name SoftwareSASGeneration -Value 3 -Type DWord

$command = "`"$exe`" --service --port $Port --data-dir `"$dataDir`""
if ($service) {
    $changed = Get-CimInstance Win32_Service -Filter "Name='$name'" |
        Invoke-CimMethod -MethodName Change -Arguments @{ PathName = $command }
    if ($changed.ReturnValue -ne 0) { throw "Changing the service failed: $($changed.ReturnValue)" }
}
else {
    # Services run as LocalSystem unless told otherwise.
    New-Service -Name $name -BinaryPathName $command -DisplayName 'Iris Host' -StartupType Automatic `
        -Description 'Lets paired Iris clients control this computer, including the lock screen.' | Out-Null
}
sc.exe failure $name reset= 86400 actions= restart/5000/restart/5000/restart/60000 | Out-Null
Assert-ExitCode 'Setting the recovery actions'
sc.exe failureflag $name 1 | Out-Null
Assert-ExitCode 'Setting the recovery flag'

foreach ($rule in @{ Name = $name; Protocol = 'TCP' }, @{ Name = "$name-UDP"; Protocol = 'UDP' }) {
    Get-NetFirewallRule -Name $rule.Name -ErrorAction SilentlyContinue | Remove-NetFirewallRule
    New-NetFirewallRule @rule -DisplayName 'Iris Host' -Direction Inbound -Action Allow `
        -LocalPort $Port -Program $exe -Profile Domain, Private | Out-Null
}

if (Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue) {
    Write-Warning "Another program listens on port $Port. The service keeps retrying until it stops; if it is the Iris app, turn off sharing there."
}
Start-Service -Name $name
if (-not (Test-Path -LiteralPath "$dataDir\trusted_clients.json")) {
    Write-Warning 'No client is paired with the service, so it will refuse all of them. See -ImportPairingsFrom.'
}
Write-Host "$name is running. Its log is $dataDir\host.log"
