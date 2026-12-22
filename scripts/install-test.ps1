# Installs, updates and removes berth on this machine. For CI: it touches the real system.
$ErrorActionPreference = 'Stop'
# User names may hold spaces and signs that cmd.exe treats specially.
$env:LOCALAPPDATA = Join-Path $env:RUNNER_TEMP 'Ada & Co'
$data = "$env:LOCALAPPDATA\berth"
$bin = "$env:LOCALAPPDATA\Programs\berth"
function Fail($m) { throw "FAIL: $m" }
function Up { try { (Invoke-WebRequest http://127.0.0.1:7070/api/health -UseBasicParsing -TimeoutSec 3).StatusCode -eq 200 } catch { $false } }
function User-Path { (Get-Item HKCU:\Environment).GetValue('Path', '', 'DoNotExpandEnvironmentNames') }

$web = Start-Process python -ArgumentList '-m http.server 8765 --bind 127.0.0.1 --directory dist' -PassThru -WindowStyle Hidden
Start-Sleep 2
try {
    $env:BERTH_DOWNLOAD = 'http://127.0.0.1:8765'
    $before = User-Path
    $others = (Get-Item HKCU:\Software\Microsoft\Windows\CurrentVersion\Run -ErrorAction SilentlyContinue).Property

    '== install, piped into iex as in the README'
    Get-Content install/install.ps1 -Raw | Invoke-Expression
    if (-not (Up)) { Fail 'berthd does not answer' }
    if ((User-Path) -notlike "*$bin*") { Fail 'berth is not in the PATH' }
    $env:BERTH_PASSWORD = 'install-test-password'
    $ErrorActionPreference = 'Continue'
    berth init --local --email owner@install.test 2>&1 | Out-Host
    $ErrorActionPreference = 'Stop'
    if ((berth whoami | Out-String) -notmatch 'owner') { Fail 'no account after init' }

    '== again, as an update'
    ./install/install.ps1
    if ((berth whoami | Out-String) -notmatch 'owner') { Fail 'the account is gone after an update' }
    if (@(Get-Process berthd).Count -ne 1) { Fail 'more than one berthd runs' }

    '== the autostart entry starts it'
    Get-Process berthd | Stop-Process -Force
    Start-Sleep 1
    $run = (Get-ItemProperty HKCU:\Software\Microsoft\Windows\CurrentVersion\Run).berthd
    $run
    cmd.exe /d /c "start `"`" $run"
    Start-Sleep 5
    if (-not (Up)) { Fail 'the autostart entry does not start berthd' }

    '== uninstall'
    ./install/install.ps1 -Uninstall
    if (Up) { Fail 'berthd still runs' }
    if (Test-Path $bin) { Fail 'the programs are still there' }
    if (-not (Test-Path "$data\berth.db")) { Fail 'the data is gone' }
    if ((User-Path) -ne $before.TrimEnd(';')) { Fail "the PATH changed: $(User-Path)" }
    foreach ($p in $others) {
        if ((Get-Item HKCU:\Software\Microsoft\Windows\CurrentVersion\Run).Property -notcontains $p) { Fail "autostart entry $p is gone" }
    }
    ./install/install.ps1 -Uninstall -Purge
    if (Test-Path $data) { Fail 'the data is still there after -Purge' }
    '== ok'
} finally {
    Stop-Process -Id $web.Id -Force
}
exit 0
