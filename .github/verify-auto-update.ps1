param([Parameter(Mandatory)][ValidateSet('mouse', 'invoke')][string]$Mode)

$ErrorActionPreference = 'Stop'
# This test removes preinstalled WebView2 and enables Windows auditing. Never run it on a user's PC.
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or
    $env:GITHUB_REPOSITORY -cne 'FoxyDevStudio/FoxyLauncher' -or $env:RUNNER_OS -ne 'Windows') {
    throw 'Requires a disposable GitHub-hosted Windows runner'
}
$previous = $env:PREVIOUS
$target = $env:TARGET
if ($previous -notmatch '^\d+\.\d+\.\d+$' -or $target -notmatch '^\d+\.\d+\.\d+$' -or
    [version]$previous -ge [version]$target -or $env:PREVIOUS_SHA256 -notmatch '^[a-f0-9]{64}$' -or
    $env:TARGET_SHA256 -notmatch '^[a-f0-9]{64}$') { throw 'Invalid release pair' }

$app = "$env:LOCALAPPDATA\FoxyLauncher\foxy-launcher.exe"
$installer = "$env:RUNNER_TEMP\FoxyTestSetup.exe"
$guid = '{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}'
function Get-Runtime {
    $machine = Get-ItemPropertyValue "HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\$guid" pv -ErrorAction SilentlyContinue
    $user = Get-ItemPropertyValue "HKCU:\Software\Microsoft\EdgeUpdate\Clients\$guid" pv -ErrorAction SilentlyContinue
    $files = @(foreach ($root in [Environment]::GetFolderPath('ProgramFilesX86'), $env:LOCALAPPDATA, $env:ProgramFiles) {
        Get-Item "$root\Microsoft\EdgeWebView\Application\*\msedgewebview2.exe" -ErrorAction SilentlyContinue
    })
    Write-Host "WebView2 HKLM=[$machine] HKCU=[$user] files=$($files.Count)"
    [pscustomobject]@{ Version = ($machine ?? $user); Files = $files }
}

function Get-AppVersion {
    Get-ItemPropertyValue 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\FoxyLauncher' DisplayVersion -ErrorAction SilentlyContinue
}

function Initialize-TestMachine {
    if ((Test-Path $app) -or (Get-AppVersion)) { throw 'FoxyLauncher already present' }
    $before = Get-Runtime
    foreach ($exe in $before.Files) {
        $setup = Join-Path $exe.DirectoryName 'Installer\setup.exe'
        $sig = Get-AuthenticodeSignature $setup
        if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.Subject -notmatch 'Microsoft Corporation') {
            throw 'Unexpected Microsoft installer'
        }
        $flags = '--uninstall --msedgewebview --force-uninstall'
        if (!$setup.StartsWith($env:LOCALAPPDATA, [StringComparison]::OrdinalIgnoreCase)) { $flags += ' --system-level' }
        $proc = Start-Process -FilePath $setup -ArgumentList $flags -WindowStyle Hidden -Wait -PassThru
        Write-Host "Removed preloaded WebView2 using Microsoft setup, exit=$($proc.ExitCode)"
    }
    if ($before.Files.Count) { Start-Sleep -Seconds 5 }
    $clean = Get-Runtime
    if ($clean.Version -or $clean.Files.Count) { throw 'WebView2 still present' }

    auditpol /set /subcategory:"Process Creation" /success:enable
    if ($LASTEXITCODE) { throw 'Process audit failed' }
    auditpol /set /subcategory:"Filtering Platform Connection" /success:enable /failure:enable
    if ($LASTEXITCODE) { throw 'Connection audit failed' }
}

function Start-Phase([string]$name) {
    $env:TEMP = $env:TMP = (New-Item -ItemType Directory -Path "$env:RUNNER_TEMP\wv-$name").FullName
    Write-Host "Phase $name"
    return Get-Date
}

function Test-Installation([datetime]$since, [string]$expected, [int]$setupId, $baseline) {
    Start-Sleep -Seconds 3
    $runtime = Get-Runtime
    $installed = Get-AppVersion
    $binary = (Get-Item $app).VersionInfo.ProductVersion
    Write-Host "Installed version=$installed EXE=$binary"
    if ($installed -ne $expected -or $binary -ne $expected) { throw "Expected FoxyLauncher $expected" }
    if (!$runtime.Version -or $runtime.Version -eq '0.0.0.0' -or !$runtime.Files.Count) { throw 'WebView2 missing' }
    $hash = (Get-FileHash $runtime.Files[0].FullName).Hash

    # 4688 records process creation. 5156 and 5157 include allowed and blocked connections.
    $events = Get-WinEvent -FilterHashtable @{LogName='Security'; Id=4688,5156,5157; StartTime=$since} | ForEach-Object {
        $row = @{Event = $_.Id}
        foreach ($e in ([xml]$_.ToXml()).Event.EventData.Data) { $row[$e.Name] = $e.'#text' }
        [pscustomobject]$row
    }
    $processes = @($events | Where-Object Event -eq 4688)
    if ($baseline) {
        # Event 4688 can use an NT device path instead of a drive letter. Match the
        # unique updater folder and file, then hash the actual file under this phase's TEMP.
        $packages = @(Get-ChildItem -LiteralPath $env:TEMP -Filter "FoxyLauncher-$target-installer.exe" -File -Recurse)
        if ($packages.Count -ne 1 -or (Get-FileHash -LiteralPath $packages[0].FullName).Hash -ne $env:TARGET_SHA256) {
            throw 'Downloaded installer missing or different from the release asset'
        }
        $suffix = $packages[0].FullName.Substring($env:TEMP.Length)
        $updates = @($processes | Where-Object {
            $_.ParentProcessName -eq $app -and $_.NewProcessName.EndsWith($suffix, [StringComparison]::OrdinalIgnoreCase)
        })
        if ($updates.Count -ne 1) { throw 'Expected one verified installer launched by FoxyLauncher' }
        $setupId = [int]$updates[0].NewProcessId
        Write-Host "Matched official v$target installer SHA256=$env:TARGET_SHA256"
    }
    if (!($processes | Where-Object { [int]$_.NewProcessId -eq $setupId })) { throw 'Missing NSIS process evidence' }
    # %%14593 is outbound. Count NSIS connections only, excluding the launcher's update download.
    $connections = @($events | Where-Object {
        $_.Event -in 5156,5157 -and [long]$_.ProcessID -eq $setupId -and $_.Direction -eq '%%14593'
    })
    $boots = @($processes | Where-Object NewProcessName -like '*\MicrosoftEdgeWebview2Setup.exe')
    $files = @(Get-ChildItem $env:TEMP -Filter MicrosoftEdgeWebview2Setup.exe -Recurse -File)
    Write-Host "NSIS pid=$setupId outgoing=$($connections.Count) bootstrapperStarts=$($boots.Count) bootstrapperFiles=$($files.Count)"
    Write-Host "WebView2 SHA256=$hash"
    if (!$baseline) {
        if (!$boots.Count -or !$connections.Count) { throw 'No evidence of WebView2 download on first install' }
        if ((Get-AuthenticodeSignature $runtime.Files[0].FullName).Status -ne 'Valid') { throw 'Invalid WebView2 signature' }
    } elseif ($boots.Count -or $files.Count -or $connections.Count -or
              $runtime.Version -ne $baseline.Version -or $hash -ne $baseline.Hash) {
        throw 'Unexpected download or WebView2 change during update'
    }
    return [pscustomobject]@{ Version = $runtime.Version; Hash = $hash }
}

function Confirm-Update($launcher) {
    Add-Type -AssemblyName UIAutomationClient,UIAutomationTypes
    Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public class TestMouse {
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint x, uint y, uint data, UIntPtr extra);
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
}
"@
    [void][TestMouse]::SetProcessDPIAware()
    $scope = [Windows.Automation.TreeScope]::Descendants
    $buttons = [Windows.Automation.PropertyCondition]::new(
        [Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::Button)
    $accept = $null
    $deadline = (Get-Date).AddSeconds(60)
    while ((Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 500
        $launcher.Refresh()
        if ($launcher.HasExited) { throw 'Launcher exited before update' }
        if (!$launcher.MainWindowHandle) { continue }
        $win = [Windows.Automation.AutomationElement]::FromHandle($launcher.MainWindowHandle)
        $accept = $win.FindAll($scope, $buttons) | Where-Object {
            $_.Current.Name -in 'Скачать и установить','Download and install'
        } | Select-Object -First 1
        if ($accept -and $accept.Current.IsEnabled) { break }
    }
    if (!$accept -or !$accept.Current.IsEnabled) { throw 'No update dialog' }
    Start-Sleep -Milliseconds 500
    Write-Host "UI action=$Mode button=$($accept.Current.Name) initialFocus=$($accept.Current.HasKeyboardFocus)"
    if ($Mode -eq 'mouse') {
        $box = $accept.Current.BoundingRectangle
        $x = [int]($box.X + $box.Width / 2)
        $y = [int]($box.Y + $box.Height / 2)
        if ($box.IsEmpty -or ![TestMouse]::SetCursorPos($x,$y)) { throw 'No clickable surface' }
        Start-Sleep -Milliseconds 100
        $hit = [Windows.Automation.AutomationElement]::FromPoint([Windows.Point]::new($x,$y))
        if ($hit.Current.Name -ne $accept.Current.Name -and $hit.Current.AutomationId -ne 'update-install') {
            throw 'Wrong click target'
        }
        [TestMouse]::mouse_event(2,0,0,0,[UIntPtr]::Zero)
        Start-Sleep -Milliseconds 65
        [TestMouse]::mouse_event(4,0,0,0,[UIntPtr]::Zero)
    } else {
        $accept.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    }

    # Never retry the click or move focus to the button first.
    $deadline = (Get-Date).AddSeconds(150)
    while ((Get-AppVersion) -ne $target -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 250
        if ($launcher.HasExited) { continue }
        try {
            $notice = $win.FindAll($scope, [Windows.Automation.Condition]::TrueCondition) | Where-Object {
                $_.Current.Name -match 'Релиз изменился|release has changed|Не удалось установить обновление|Update failed'
            } | Select-Object -First 1
        } catch {
            if ($launcher.HasExited) { continue }
            throw
        }
        if ($notice) { throw "UI error after single action $($notice.Current.Name)" }
    }
    if ((Get-AppVersion) -ne $target) { throw "Timed out updating to $target" }
}

Write-Host "Testing $previous -> $target ($Mode)"
$url = "https://github.com/FoxyDevStudio/FoxyLauncher/releases/download/v$previous/FoxyLauncher_$($previous)_x64-setup.exe"
Invoke-WebRequest $url -OutFile $installer -TimeoutSec 120
if ((Get-FileHash $installer).Hash -ne $env:PREVIOUS_SHA256) { throw 'Previous installer digest mismatch' }
Initialize-TestMachine
$first = Start-Phase 'first'
$setup = Start-Process -FilePath $installer -ArgumentList '/S' -WindowStyle Hidden -PassThru
if (!$setup.WaitForExit(300000) -or $setup.ExitCode) { throw 'Initial installation failed' }
$baseline = Test-Installation $first $previous $setup.Id $null

$auto = Start-Phase 'auto'
$launcher = Start-Process -FilePath $app -WindowStyle Hidden -PassThru
Confirm-Update $launcher
$deadline = (Get-Date).AddSeconds(30)
do {
    Start-Sleep -Seconds 1
    $restarted = Get-Process -Name foxy-launcher -ErrorAction SilentlyContinue | Where-Object {
        $_.Path -eq $app -and $_.Id -ne $launcher.Id
    }
} until ($restarted -or (Get-Date) -ge $deadline)
if (!$restarted -or !$launcher.HasExited) { throw 'Launcher did not restart after update' }
$after = Test-Installation $auto $target 0 $baseline
"PASS $previous -> $target ($Mode). WebView2 $($after.Version) unchanged, no repeated download." |
    Tee-Object -FilePath $env:GITHUB_STEP_SUMMARY -Append
