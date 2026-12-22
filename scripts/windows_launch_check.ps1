# Starts the installed Windows app and checks that its window works.
#
#   pwsh scripts/windows_launch_check.ps1 -Exe <path to the installed .exe>
#
# Passes when the window shows something it can only show after a successful call into the
# app, and the app is still up and showing it a little later. Fails when the app ends, or
# when that never appears.
#
# Then it closes the window, which only hides it, and starts the app again as a click on its
# icon does. The copy already running has to bring its window back, and the new one has to
# end.
#
# What it looks for is the "Connect this computer" button. The page starts with it hidden
# (`connect-row` in desktop/src/index.html), and main.js shows it once `get_agent_status`
# has answered that this computer is not paired, which a fresh install never is.
#
# The app is started exactly as shipped. The window is read through UI Automation, the
# interface screen readers use, so the app needs no test hook and no debugging port.
#
# Used by .github/workflows/windows-launch.yml.

param([Parameter(Mandatory)][string]$Exe)

$ErrorActionPreference = 'Stop'
$ElementId = 'connect-row-btn' # the button's id in index.html
$StartTimeout = 90             # seconds; first launch on a cold runner, WebView2 included
$StayUp = 20                   # seconds; two rounds of the window's own 10-second refresh

Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$Descendants = [Windows.Automation.TreeScope]::Descendants
Add-Type -Namespace LaunchCheck -Name User32 -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr window);
'@

# HOME is set in some CI shells but not for an app opened from the Start menu.
Remove-Item Env:HOME -ErrorAction SilentlyContinue

$log = New-Item -ItemType Directory -Force (Join-Path ([IO.Path]::GetTempPath()) "launch-check-$PID")
$start = @{
  FilePath               = $Exe
  PassThru               = $true
  RedirectStandardOutput = "$log\out.txt"
  RedirectStandardError  = "$log\err.txt"
}
Write-Host "Starting $Exe"
$app = Start-Process @start
$null = $app.Handle # keeps the exit code readable after the app ends

function Get-Window {
  $app.Refresh()
  if ($app.HasExited -or $app.MainWindowHandle -eq 0) { return $null }
  [Windows.Automation.AutomationElement]::FromHandle($app.MainWindowHandle)
}

function Test-Evidence {
  try {
    $window = Get-Window
    if (-not $window) { return $false }
    $byId = [Windows.Automation.PropertyCondition]::new(
      [Windows.Automation.AutomationElement]::AutomationIdProperty, $ElementId)
    return $null -ne $window.FindFirst($Descendants, $byId)
  } catch {
    return $false # the window changed while it was being read; the caller tries again
  }
}

function Complete-Check([string]$Problem) {
  if ($Problem) {
    try {
      $window = Get-Window
      if ($window) {
        Write-Host '--- what the window shows ---'
        $window.FindAll($Descendants, [Windows.Automation.Condition]::TrueCondition) |
          ForEach-Object { $_.Current.Name } | Where-Object { $_ } | Select-Object -First 60 | Write-Host
      }
    } catch { Write-Host "The window could not be read: $_" }
  }
  if (-not $app.HasExited) { taskkill /pid $app.Id /t /f | Out-Null }
  Write-Host '--- app output ---'
  Get-Content "$log\out.txt", "$log\err.txt" -ErrorAction SilentlyContinue | Write-Host
  Write-Host '------------------'
  if ($Problem) {
    Write-Host "::error::Windows launch check failed: $Problem"
    exit 1
  }
  Write-Host 'Passed: the app started, its window called the app, it stayed up, and starting it again brought the window back.'
  exit 0
}

function Get-Ending {
  # Windows reports a crash as an NTSTATUS in the exit code: 0xc00000fd is a stack overflow.
  'the app ended on its own with exit code {0} (0x{0:x8})' -f $app.ExitCode
}

$clock = [Diagnostics.Stopwatch]::StartNew()
while (-not (Test-Evidence)) {
  if ($app.HasExited) { Complete-Check (Get-Ending) }
  if ($clock.Elapsed.TotalSeconds -gt $StartTimeout) {
    Complete-Check "the window did not show #$ElementId within $StartTimeout seconds, so no command is known to have succeeded"
  }
  Start-Sleep 1
}
Write-Host ('The window showed #{0} after {1:n0} seconds.' -f $ElementId, $clock.Elapsed.TotalSeconds)

$clock.Restart()
while ($clock.Elapsed.TotalSeconds -lt $StayUp -and -not $app.HasExited) { Start-Sleep 1 }
if ($app.HasExited) { Complete-Check (Get-Ending) }
if (-not (Test-Evidence)) {
  Start-Sleep 2 # once more, in case the first read met a refresh
  if (-not (Test-Evidence)) { Complete-Check "the window stopped showing #$ElementId within $StayUp seconds" }
}

function Wait-For([scriptblock]$Condition, [int]$Seconds) {
  $wait = [Diagnostics.Stopwatch]::StartNew()
  while (-not (& $Condition)) {
    if ($wait.Elapsed.TotalSeconds -gt $Seconds) { return $false }
    Start-Sleep -Milliseconds 250
  }
  $true
}

# Held on to, because once this window is hidden the process reports another one as its main
# window: an empty one the app uses internally.
$handle = $app.MainWindowHandle
function Test-Visible { [LaunchCheck.User32]::IsWindowVisible($handle) }

(Get-Window).GetCurrentPattern([Windows.Automation.WindowPattern]::Pattern).Close()
if (-not (Wait-For { -not (Test-Visible) } 15)) { Complete-Check 'the window did not close' }
if ($app.HasExited) { Complete-Check "closing the window ended the app: $(Get-Ending)" }
Write-Host 'The window closed and the app kept running.'

$second = Start-Process $Exe -PassThru
$null = $second.Handle
if (-not $second.WaitForExit(30000)) {
  taskkill /pid $second.Id /t /f | Out-Null
  Complete-Check 'starting the app again left a second copy running'
}
if ($second.ExitCode -ne 0) { Complete-Check "starting the app again ended with exit code $($second.ExitCode)" }
if (-not (Wait-For { Test-Visible } 15)) { Complete-Check 'starting the app again did not bring the window back' }
Write-Host 'Starting the app again brought its window back.'
Complete-Check ''
