param(
    [Parameter(Mandatory = $true)][string]$WixBin,
    [Parameter(Mandatory = $true)][string]$Binary
)

$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') { throw 'Build the Windows MSI on Windows.' }
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$exe = (Resolve-Path -LiteralPath $Binary).Path
$wix = (Resolve-Path -LiteralPath $WixBin).Path
$candle = Join-Path $wix 'candle.exe'
$light = Join-Path $wix 'light.exe'
foreach ($tool in @($candle, $light)) {
    if (-not (Test-Path -LiteralPath $tool -PathType Leaf)) { throw "WiX 3 tool not found: $tool" }
}

# Check the PE header before labeling the payload x64 or executing it.
$reader = [IO.BinaryReader]::new([IO.File]::OpenRead($exe))
try {
    if ($reader.ReadUInt16() -ne 0x5a4d) { throw 'Expected a Windows PE executable.' }
    $reader.BaseStream.Position = 0x3c
    $reader.BaseStream.Position = $reader.ReadUInt32()
    if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) {
        throw 'Expected an x64 Windows binary.'
    }
} finally { $reader.Dispose() }

$versionLine = & $exe
if ($LASTEXITCODE -ne 0 -or "$versionLine" -cnotmatch '^anew (\d{1,3})\.(\d{1,3})\.(\d{1,5})$') {
    throw 'Expected anew and a three-part MSI product version from the release binary.'
}
if ([int]$Matches[1] -gt 255 -or [int]$Matches[2] -gt 255 -or [int]$Matches[3] -gt 65535) {
    throw 'MSI version components must fit 255.255.65535.'
}
$version = "$($Matches[1]).$($Matches[2]).$($Matches[3])"
$dist = Join-Path $root 'dist'
[IO.Directory]::CreateDirectory($dist) | Out-Null
$name = "anew-$version-windows-x64.msi"
$out = Join-Path $dist $name
if (Test-Path -LiteralPath $out) { throw "Output already exists: $out" }
$work = Join-Path $dist ('.windows-' + [guid]::NewGuid().ToString('N'))
[IO.Directory]::CreateDirectory($work) | Out-Null
try {
    $source = Join-Path $PSScriptRoot 'windows.wxs'
    $license = Join-Path $root 'LICENSE'
    $obj = Join-Path $work 'anew.wixobj'
    $msi = Join-Path $work $name
    & $candle -nologo -arch x64 "-dVersion=$version" "-dBinary=$exe" "-dLicense=$license" -out $obj $source
    if ($LASTEXITCODE -ne 0) { throw 'WiX compilation failed.' }
    & $light -nologo -out $msi $obj
    if ($LASTEXITCODE -ne 0) { throw 'WiX linking or MSI validation failed.' }
    [IO.File]::Move($msi, $out)
    Write-Output $out
} finally { Remove-Item -LiteralPath $work -Recurse -Force }
