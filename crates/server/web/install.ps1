# SwarmShare installer for Windows (PowerShell 5.1 or later).
#
#   irm https://swarmshare.onebusiness.ai/install.ps1 | iex
#
# Installs swarmshare.exe into %LOCALAPPDATA%\Programs\SwarmShare (no admin rights),
# adds a Start menu shortcut and that folder to your user PATH, and registers SwarmShare
# under Settings > Apps so it can be uninstalled from there. Run it again to update. The download is checked against the SHA-256
# published by the server before it is installed.
#
# Environment overrides:
#   SWARMSHARE_INSTALL_DIR  install folder
#   SWARMSHARE_BASE         server to install from (default: https://swarmshare.onebusiness.ai)
#   SWARMSHARE_NO_SHORTCUT  set to 1 to skip the Start menu shortcut
#
# Everything runs inside one script block, so a partially downloaded script never runs.

& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'

    $base = if ($env:SWARMSHARE_BASE) { $env:SWARMSHARE_BASE.TrimEnd('/') } else { 'https://swarmshare.onebusiness.ai' }
    $dir = if ($env:SWARMSHARE_INSTALL_DIR) { $env:SWARMSHARE_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\SwarmShare' }
    $uninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\SwarmShare'

    # Windows PowerShell 5.1 may default to old TLS versions.
    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    } catch {}

    $listing = Invoke-RestMethod -UseBasicParsing -Uri "$base/api/downloads"
    if (-not $listing.latest) { throw 'No SwarmShare release is published yet.' }
    $builds = @($listing.files | Where-Object { $_.version -eq $listing.latest -and $_.os -eq 'windows' })
    $arm = ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') -or ($env:PROCESSOR_ARCHITEW6432 -eq 'ARM64')
    $file = $null
    if ($arm) { $file = $builds | Where-Object { $_.arch -eq 'arm64' } | Select-Object -First 1 }
    # The x64 build also runs on Windows on ARM through emulation.
    if (-not $file) { $file = $builds | Where-Object { $_.arch -eq 'x64' } | Select-Object -First 1 }
    if (-not $file) { throw "No Windows build of SwarmShare $($listing.latest) is available." }
    if (-not $file.name.EndsWith('.exe')) { throw "Unexpected package type: $($file.name)" }
    if (-not $file.url.StartsWith('/downloads/')) { throw "Unexpected download location: $($file.url)" }

    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $exe = Join-Path $dir 'swarmshare.exe'
    $tmp = Join-Path $dir 'swarmshare.exe.download'

    Write-Host "Downloading SwarmShare $($listing.latest) ($($file.name))..."
    Invoke-WebRequest -UseBasicParsing -Uri ($base + $file.url) -OutFile $tmp
    $hash = (Get-FileHash -Algorithm SHA256 -Path $tmp).Hash.ToLowerInvariant()
    if ($hash -ne $file.sha256.ToLowerInvariant()) {
        Remove-Item -Force $tmp
        throw "Checksum mismatch for $($file.name) (expected $($file.sha256), got $hash). Nothing was installed."
    }
    $old = "$exe.old"
    Remove-Item -Force $old -ErrorAction SilentlyContinue
    try {
        Move-Item -Force -Path $tmp -Destination $exe
    } catch {
        # A running exe can't be overwritten, but it can be renamed: the open app keeps
        # working and the next start uses the new version.
        try {
            Rename-Item -Path $exe -NewName 'swarmshare.exe.old'
            Move-Item -Force -Path $tmp -Destination $exe
        } catch {
            Remove-Item -Force $tmp -ErrorAction SilentlyContinue
            throw 'Could not replace swarmshare.exe. Close SwarmShare and try again.'
        }
    }
    Unblock-File -Path $exe -ErrorAction SilentlyContinue
    Write-Host "Installed $exe"

    # Uninstaller, run from Settings > Apps. Keeps the device identity and contacts.
    $uninstaller = @'
$ErrorActionPreference = 'SilentlyContinue'
$dir = Split-Path -Parent $MyInvocation.MyCommand.Path
Get-Process -Name swarmshare | Where-Object { $_.Path -like "$dir\*" } | Stop-Process -Force
Remove-Item -Force (Join-Path ([Environment]::GetFolderPath('Programs')) 'SwarmShare.lnk')
$path = [Environment]::GetEnvironmentVariable('Path', 'User')
if ($path) {
    $kept = @($path -split ';' | Where-Object { $_ -and ($_.TrimEnd('\') -ne $dir.TrimEnd('\')) })
    [Environment]::SetEnvironmentVariable('Path', ($kept -join ';'), 'User')
}
Remove-Item -Recurse -Force 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\SwarmShare'
# This script lives in $dir, so delete the folder once it has exited.
Start-Process -WindowStyle Hidden -FilePath "$env:ComSpec" -ArgumentList "/c ping -n 3 127.0.0.1 >nul & rmdir /s /q `"$dir`""
'@
    $uninstallScript = Join-Path $dir 'uninstall.ps1'
    Set-Content -Path $uninstallScript -Value $uninstaller -Encoding UTF8

    # Settings > Apps entry (per user, no admin rights).
    New-Item -Path $uninstallKey -Force | Out-Null
    $entry = @{
        DisplayName     = 'SwarmShare'
        DisplayVersion  = [string]$listing.latest
        Publisher       = 'onebusiness.ai'
        DisplayIcon     = $exe
        InstallLocation = $dir
        URLInfoAbout    = $base
        UninstallString = "powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$uninstallScript`""
    }
    foreach ($name in $entry.Keys) {
        New-ItemProperty -Path $uninstallKey -Name $name -Value $entry[$name] -PropertyType String -Force | Out-Null
    }
    foreach ($name in 'NoModify', 'NoRepair') {
        New-ItemProperty -Path $uninstallKey -Name $name -Value 1 -PropertyType DWord -Force | Out-Null
    }
    $sizeKb = [int][Math]::Ceiling((Get-Item $exe).Length / 1KB)
    New-ItemProperty -Path $uninstallKey -Name 'EstimatedSize' -Value $sizeKb -PropertyType DWord -Force | Out-Null

    # Start menu shortcut. The exe carries its own icon.
    $shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'SwarmShare.lnk'
    if ($env:SWARMSHARE_NO_SHORTCUT -ne '1') {
        try {
            $link = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut)
            $link.TargetPath = $exe
            $link.WorkingDirectory = $dir
            $link.IconLocation = "$exe,0"
            $link.Description = 'Send big files straight to people you trust'
            $link.Save()
            Write-Host 'Added SwarmShare to the Start menu.'
        } catch {
            Write-Host "Could not create the Start menu shortcut: $($_.Exception.Message)"
        }
    }

    # User PATH, plus this session so the command works right away.
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $parts = @(if ($userPath) { $userPath -split ';' | Where-Object { $_ } })
    if (-not ($parts | Where-Object { $_.TrimEnd('\') -eq $dir.TrimEnd('\') })) {
        [Environment]::SetEnvironmentVariable('Path', (@($parts + $dir) -join ';'), 'User')
        Write-Host "Added $dir to your PATH."
    }
    if (-not (($env:Path -split ';') | Where-Object { $_.TrimEnd('\') -eq $dir.TrimEnd('\') })) {
        $env:Path = "$env:Path;$dir"
    }

    Write-Host ''
    Write-Host 'Open SwarmShare from the Start menu. From a terminal:'
    Write-Host '  swarmshare            opens the app'
    Write-Host '  swarmshare --help     command-line use'
    Write-Host 'Uninstall any time from Settings > Apps > SwarmShare.'
}
