# Installs or updates berth on Windows 10 and 11, for the current user and without admin rights.
#   irm https://raw.githubusercontent.com/vxnsin/berth/main/install/install.ps1 | iex
# With options:
#   & ([scriptblock]::Create((irm https://raw.githubusercontent.com/vxnsin/berth/main/install/install.ps1))) -Uninstall
param(
    [string]$Version = '',      # a release like v0.1.0 instead of the latest one
    [switch]$NoService,         # only copy the programs, do not start berthd
    [switch]$Uninstall,         # remove berth; keeps its data and your containers
    [switch]$Purge              # with -Uninstall: remove berth's data as well
)

& {
    $ErrorActionPreference = 'Stop'
    # Windows PowerShell draws a progress bar that makes downloads many times slower.
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $repo = 'vxnsin/berth'
    $archive = 'berth-x86_64-pc-windows-msvc.zip'
    $bin = Join-Path $env:LOCALAPPDATA 'Programs\berth'
    $data = Join-Path $env:LOCALAPPDATA 'berth'
    $daemon = Join-Path $bin 'berthd.exe'
    $runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'

    function Say($name, $text) { Write-Host ('  {0,-10} {1}' -f $name, $text) }

    function Stop-Berthd {
        $running = @(Get-Process berthd -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $daemon })
        foreach ($p in $running) {
            Stop-Process -Id $p.Id -Force
            $p.WaitForExit(10000) | Out-Null
        }
        # The cmd.exe around it holds the log open a moment longer.
        if ($running) { Start-Sleep -Milliseconds 500 }
    }

    # Get-ItemProperty would expand %VARIABLES% in the PATH and write them back expanded.
    function Edit-Path([scriptblock]$change) {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
        try {
            $old = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
            $parts = @($old -split ';' | Where-Object { $_ })
            $new = @(& $change $parts) -join ';'
            if ($new -eq ($parts -join ';')) { return }
            $key.SetValue('Path', $new, 'ExpandString')
        } finally { $key.Close() }
        # Tells Explorer, so that new terminals see the change.
        [Environment]::SetEnvironmentVariable('BERTH_INSTALL', $null, 'User')
    }

    if ($Purge -and -not $Uninstall) { throw '-Purge only works with -Uninstall' }
    if (-not [Environment]::Is64BitOperatingSystem) { throw 'berth needs 64-bit Windows' }
    Write-Host ''

    if ($Uninstall) {
        Stop-Berthd
        Remove-ItemProperty -Path $runKey -Name berthd -ErrorAction SilentlyContinue
        if (Test-Path $bin) { Remove-Item $bin -Recurse -Force }
        Edit-Path { param($parts) $parts | Where-Object { $_ -ne $bin } }
        Say 'removed' 'berth and berthd'
        if ($Purge -and (Test-Path $data)) {
            Remove-Item $data -Recurse -Force
            Say 'removed' $data
        } elseif (Test-Path $data) {
            Say 'kept' $data
        }
        Write-Host "`n  Containers berth started are still there: docker ps -a --filter label=berth.managed=true"
        return
    }

    if ($env:BERTH_DOWNLOAD) { $base = $env:BERTH_DOWNLOAD }
    elseif ($Version) { $base = "https://github.com/$repo/releases/download/v$($Version.TrimStart('v'))" }
    else { $base = "https://github.com/$repo/releases/latest/download" }

    $tmp = Join-Path ([IO.Path]::GetTempPath()) "berth-$([Guid]::NewGuid().ToString('N'))"
    New-Item -ItemType Directory $tmp | Out-Null
    try {
        $zip = Join-Path $tmp $archive
        $sums = Join-Path $tmp 'SHA256SUMS'
        Invoke-WebRequest "$base/$archive" -OutFile $zip -UseBasicParsing
        Invoke-WebRequest "$base/SHA256SUMS" -OutFile $sums -UseBasicParsing
        $line = Get-Content $sums | Where-Object { ($_ -split '\s+\*?', 2)[1] -eq $archive } | Select-Object -First 1
        if (-not $line) { throw "SHA256SUMS does not list $archive" }
        if ((Get-FileHash $zip -Algorithm SHA256).Hash -ne ($line -split '\s+')[0]) {
            throw "the checksum of $archive is wrong, nothing was installed"
        }
        Expand-Archive $zip -DestinationPath (Join-Path $tmp 'new')
        $new = & (Join-Path $tmp 'new\berthd.exe') --version
        if ($LASTEXITCODE -ne 0) { throw 'the downloaded berthd does not start on this system' }
        Say 'download' "$new, checksum ok"

        Stop-Berthd
        New-Item -ItemType Directory $bin -Force | Out-Null
        Copy-Item (Join-Path $tmp 'new\*.exe') $bin -Force
        Say 'programs' $bin
    } finally {
        Remove-Item $tmp -Recurse -Force
    }

    Edit-Path { param($parts) if ($parts -contains $bin) { $parts } else { $parts + $bin } }
    if (($env:Path -split ';') -notcontains $bin) { $env:Path = "$env:Path;$bin" }

    if (Get-Command docker -ErrorAction SilentlyContinue) { Say 'docker' (docker --version) }
    else { Say 'docker' 'missing; install Docker Desktop: winget install Docker.DockerDesktop' }

    if ($NoService) {
        Write-Host "`n  Start it with: berthd"
        return
    }
    New-Item -ItemType Directory $data -Force | Out-Null
    $log = Join-Path $data 'berthd.log'
    # conhost --headless runs a console program without a window, but loses nested quotes.
    $start = Join-Path $bin 'start-berthd.cmd'
    Set-Content $start -Encoding ascii -Value @(
        '@if not exist "%LOCALAPPDATA%\berth" mkdir "%LOCALAPPDATA%\berth"'
        '@"%~dp0berthd.exe" > "%LOCALAPPDATA%\berth\berthd.log" 2>&1'
    )
    $arguments = "--headless `"$start`""
    $conhost = Join-Path $env:SystemRoot 'System32\conhost.exe'
    if (-not (Test-Path $runKey)) { New-Item $runKey | Out-Null }
    Set-ItemProperty -Path $runKey -Name berthd -Value "`"$conhost`" $arguments"
    Start-Process $conhost -ArgumentList $arguments -WindowStyle Hidden

    $berth = Join-Path $bin 'berth.exe'
    $url = if ($env:BERTH_LISTEN) { "http://$env:BERTH_LISTEN" } else { 'http://127.0.0.1:7070' }
    for ($i = 0; $i -lt 40; $i++) {
        # A native program that writes to stderr stops the script in Windows PowerShell otherwise.
        $up = & { $ErrorActionPreference = 'Continue'; & $berth --url $url status 2>$null | Out-Null; $LASTEXITCODE -eq 0 }
        if ($up) { break }
        Start-Sleep -Milliseconds 500
    }
    if (-not $up) { throw "berthd did not come up; look at $log" }
    Say 'berthd' 'running, and starts when you sign in'
    Write-Host "`n  Next: berth init --local   creates your account"
}
