# PVNC installer for Windows 10/11 (64-bit). In PowerShell:
#
#   irm https://seppel4201.github.io/pvnc/install.ps1 | iex
#
# To also share this computer automatically after every login, so it can be
# controlled from your other devices:
#
#   $env:PVNC_SHARE=1; irm https://seppel4201.github.io/pvnc/install.ps1 | iex
#
# Run it again at any time to update. Installs for the current user, no admin needed.

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'  # downloads are much faster without the progress bar
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$share = $env:PVNC_SHARE -eq '1'
$url = 'https://github.com/Seppel4201/pvnc/releases/latest/download/pvnc-windows-x64.exe'
$dir = Join-Path $env:LOCALAPPDATA 'Programs\PVNC'
$exe = Join-Path $dir 'pvnc.exe'

Write-Host '==> Installing PVNC to' $dir -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path $dir | Out-Null
Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile "$exe.download"
# A running PVNC keeps its file open; moving it aside works anyway.
if (Test-Path $exe) {
    Remove-Item -Force "$exe.old" -ErrorAction SilentlyContinue
    Move-Item -Force $exe "$exe.old"
}
Move-Item -Force "$exe.download" $exe
Unblock-File $exe

$shell = New-Object -ComObject WScript.Shell
function New-Shortcut([string]$Path, [string]$Arguments, [int]$Style = 1) {
    $s = $shell.CreateShortcut($Path)
    $s.TargetPath = $exe
    $s.Arguments = $Arguments
    $s.WorkingDirectory = $dir
    $s.WindowStyle = $Style
    $s.Description = 'PVNC remote desktop'
    $s.Save()
}
New-Shortcut (Join-Path ([Environment]::GetFolderPath('Programs')) 'PVNC.lnk') ''
New-Shortcut (Join-Path ([Environment]::GetFolderPath('Desktop')) 'PVNC.lnk') ''

$startup = Join-Path ([Environment]::GetFolderPath('Startup')) 'PVNC sharing.lnk'
if ($share) {
    Write-Host '==> Sharing this computer automatically after login' -ForegroundColor Cyan
    New-Shortcut $startup 'host' 7  # 7 = minimized
}

# With admin rights, open the firewall for PVNC right away (otherwise Windows asks
# the first time sharing starts).
$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if ($admin) {
    Get-NetFirewallRule -DisplayName 'PVNC' -ErrorAction SilentlyContinue | Remove-NetFirewallRule
    New-NetFirewallRule -DisplayName 'PVNC' -Direction Inbound -Program $exe -Action Allow -Profile Private,Domain | Out-Null
}

Write-Host '==> Done. Starting PVNC ...' -ForegroundColor Cyan
if ($share) {
    Start-Process -FilePath $exe -ArgumentList 'host' -WindowStyle Minimized
} else {
    Start-Process -FilePath $exe
}
