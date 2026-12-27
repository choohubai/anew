param([Parameter(Mandatory = $true)][string]$Settings)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$exe = (Resolve-Path -LiteralPath $Settings).Path
$fixture = Join-Path ([IO.Path]::GetTempPath()) ('anew-window-test-' + [guid]::NewGuid().ToString('N'))
$oldConfig = $env:XDG_CONFIG_HOME
$proc = $null
try {
    New-Item -ItemType Directory -Path $fixture | Out-Null
    $env:XDG_CONFIG_HOME = $fixture
    $proc = Start-Process -FilePath $exe -PassThru
    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    $ready = $false
    do {
        $proc.Refresh()
        if ($proc.HasExited) { throw "Settings exited before loading the page: $($proc.ExitCode)" }
        if ($proc.MainWindowHandle -ne [IntPtr]::Zero) {
            try {
                $window = [Windows.Automation.AutomationElement]::FromHandle($proc.MainWindowHandle)
                $claude = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty, 'Claude Desktop')
                $chatgpt = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty, 'ChatGPT')
                $descendants = [Windows.Automation.TreeScope]::Descendants
                $ready = ($null -ne $window.FindFirst($descendants, $claude)) -and ($null -ne $window.FindFirst($descendants, $chatgpt))
            } catch [Windows.Automation.ElementNotAvailableException] {
                # The window can be recreated while WebView2 is starting.
            }
        }
        if (-not $ready) { Start-Sleep -Milliseconds 200 }
    } until ($ready -or [DateTime]::UtcNow -ge $deadline)
    if (-not $ready) { throw 'Settings did not render the Agent page in its Windows window.' }
    if (-not $proc.CloseMainWindow() -or -not $proc.WaitForExit(10000) -or $proc.ExitCode -ne 0) {
        throw 'Closing the settings window did not stop the app cleanly.'
    }
    Write-Output 'The installed settings window rendered both Agents and closed cleanly.'
} finally {
    $env:XDG_CONFIG_HOME = $oldConfig
    if ($proc) {
        if (-not $proc.HasExited) { $proc.Kill(); $proc.WaitForExit() }
        $proc.Dispose()
    }
    if (Test-Path -LiteralPath $fixture) { Remove-Item -LiteralPath $fixture -Recurse -Force }
}
