param(
    [Parameter(Mandatory = $true)][string]$MakeNsis,
    [Parameter(Mandatory = $true)][string]$Binary,
    [Parameter(Mandatory = $true)][string]$SettingsBinary,
    [string]$WebViewLoader
)

$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') { throw 'Build the Windows setup executable on Windows.' }
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$exe = (Resolve-Path -LiteralPath $Binary).Path
$settings = (Resolve-Path -LiteralPath $SettingsBinary).Path
$compiler = (Resolve-Path -LiteralPath $MakeNsis).Path

# Check the architecture of both payloads and the native app's GUI subsystem.
function Get-PeSubsystem([string]$file) {
    $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($file))
    try {
        if ($reader.ReadUInt16() -ne 0x5a4d) { throw "Expected a Windows PE executable: $file" }
        $reader.BaseStream.Position = 0x3c
        $header = $reader.ReadUInt32()
        $reader.BaseStream.Position = $header
        if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) {
            throw "Expected an x64 Windows binary: $file"
        }
        $reader.BaseStream.Position = $header + 24 + 68
        $reader.ReadUInt16()
    } finally { $reader.Dispose() }
}
if ((Get-PeSubsystem $exe) -ne 3 -or (Get-PeSubsystem $settings) -ne 2) {
    throw 'Expected the anew console binary and the anew-settings GUI binary.'
}

# Read the normal PE import table: GNU links WebView2Loader.dll dynamically,
# whereas the Windows MSVC build links the loader statically.
function Import-ModuleNames([string]$file) {
    $r = [IO.BinaryReader]::new([IO.File]::OpenRead($file))
    try {
        $r.BaseStream.Position = 0x3c
        $optional = $r.ReadUInt32() + 24
        $r.BaseStream.Position = $optional - 18
        $count = $r.ReadUInt16()
        $r.BaseStream.Position = $optional - 4
        $optionalSize = $r.ReadUInt16()
        $r.BaseStream.Position = $optional + 120
        $table = $r.ReadUInt32()
        $size = $r.ReadUInt32()
        if ($table -eq 0) { return }
        $sections = for ($i = 0; $i -lt $count; $i++) {
            $r.BaseStream.Position = $optional + $optionalSize + ($i * 40) + 12
            @{ VA = $r.ReadUInt32(); Size = $r.ReadUInt32(); Offset = $r.ReadUInt32() }
        }
        function Get-PeOffset([uint32]$rva) {
            foreach ($s in $sections) {
                if ($rva -ge $s.VA -and $rva -lt ([long]$s.VA + $s.Size)) {
                    return [long]$s.Offset + ($rva - $s.VA)
                }
            }
            throw "Invalid PE import table in $file"
        }
        $start = Get-PeOffset $table
        for ($i = 0; $i + 20 -le $size; $i += 20) {
            $r.BaseStream.Position = $start + $i + 12
            $name = $r.ReadUInt32()
            if ($name -eq 0) { return }
            $r.BaseStream.Position = Get-PeOffset $name
            $bytes = [Collections.Generic.List[byte]]::new()
            while (($char = $r.ReadByte()) -ne 0) { $bytes.Add($char) }
            [Text.Encoding]::ASCII.GetString($bytes.ToArray())
        }
    } finally { $r.Dispose() }
}
$needsLoader = (Import-ModuleNames $settings) -contains 'WebView2Loader.dll'
if ($needsLoader -ne [bool]$WebViewLoader) {
    throw 'Supply -WebViewLoader only when the settings executable imports WebView2Loader.dll.'
}
$loader = $null
if ($needsLoader) {
    $loader = (Resolve-Path -LiteralPath $WebViewLoader).Path
    $null = Get-PeSubsystem $loader
    if ([IO.Path]::GetFileName($loader) -ine 'WebView2Loader.dll') { throw 'Expected WebView2Loader.dll.' }
}

$versionLine = & $exe
if ($LASTEXITCODE -ne 0 -or "$versionLine" -cnotmatch '^anew (\d{1,5})\.(\d{1,5})\.(\d{1,5})$') {
    throw 'Expected anew and a three-part version from the release binary.'
}
if ([int]$Matches[1] -gt 65535 -or [int]$Matches[2] -gt 65535 -or [int]$Matches[3] -gt 65535) {
    throw 'Windows file version components must fit 65535.65535.65535.'
}
$version = "$($Matches[1]).$($Matches[2]).$($Matches[3])"
$dist = Join-Path $root 'dist'
[IO.Directory]::CreateDirectory($dist) | Out-Null
$name = "anew-$version-windows-x64-setup.exe"
$out = Join-Path $dist $name
if (Test-Path -LiteralPath $out) { throw "Output already exists: $out" }
$work = Join-Path $dist ('.windows-' + [guid]::NewGuid().ToString('N'))
[IO.Directory]::CreateDirectory($work) | Out-Null
try {
    $gui = Join-Path $work 'anew-settings.exe'
    [IO.File]::Copy($settings, $gui)
    if ($loader) {
        $dll = Join-Path $work 'WebView2Loader.dll'
        [IO.File]::Copy($loader, $dll)
    }
    # Probe the exact files that will be installed together, not a DLL that
    # happens to be next to the original binary or elsewhere in PATH.
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.FileName = $gui
    $info.WorkingDirectory = $work
    $info.Arguments = '--version'
    $info.UseShellExecute = $false
    $info.RedirectStandardOutput = $true
    $process = [Diagnostics.Process]::Start($info)
    try {
        if (-not $process.WaitForExit(5000)) {
            $process.Kill()
            $process.WaitForExit()
            throw 'Settings executable did not report its version.'
        }
        if ($process.ExitCode -ne 0 -or $process.StandardOutput.ReadToEnd().Trim() -cne "anew-settings $version") {
            throw "Expected settings executable version $version with its matching loader. Exit: $($process.ExitCode)."
        }
    } finally { $process.Dispose() }
    $setup = Join-Path $work $name
    $license = Join-Path $root 'LICENSE'
    $source = Join-Path $PSScriptRoot 'windows.nsi'
    $defines = @("-DVERSION=$version", "-DBINARY=$exe", "-DSETTINGS=$gui", "-DLICENSE=$license", "-DSETUP=$setup")
    if ($loader) { $defines += "-DWEBVIEW_LOADER=$dll" }
    & $compiler /V2 /WX /INPUTCHARSET UTF8 @defines $source
    if ($LASTEXITCODE -ne 0) { throw 'NSIS installer compilation failed.' }
    [IO.File]::Move($setup, $out)
    Write-Output $out
} finally { Remove-Item -LiteralPath $work -Recurse -Force }
