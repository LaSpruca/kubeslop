<#
.SYNOPSIS
Builds target\packages\kubeslop-<version>-windows-<arch>.zip. Run it on Windows.

.DESCRIPTION
Needs Rust, Zig 0.17, and Visual Studio or its Build Tools with "Desktop development with C++",
which brings the compiler for GPUI's shaders. To start it without changing any settings:

  powershell -ExecutionPolicy Bypass -File script\build-windows.ps1
#>
[CmdletBinding()]
param(
    [ValidateSet("x86_64", "aarch64")]
    [string]$Arch = $(if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "aarch64" } else { "x86_64" })
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
Set-Location (Join-Path $PSScriptRoot "..")

# Programs report failure through their exit code, which PowerShell ignores.
function Invoke-Checked([string]$Program, [string[]]$Arguments) {
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Program failed with exit code $LASTEXITCODE" }
}

if ([Environment]::OSVersion.Platform -ne "Win32NT") { throw "This has to run on Windows" }
foreach ($tool in "cargo", "rustup", "zig") {
    if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) { throw "$tool was not found" }
}
$vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
if (-not (Test-Path $vswhere)) { throw "Visual Studio or its Build Tools were not found" }
$visualStudio = & $vswhere -latest -products * -property installationPath
if (-not $visualStudio) { throw "Visual Studio or its Build Tools were not found" }

$target = "$Arch-pc-windows-msvc"
Invoke-Checked rustup @("target", "add", $target)
Invoke-Checked cargo @("build", "--locked", "--release", "-p", "app-desktop", "--target", $target)

$version = [regex]::Match((Get-Content -Raw Cargo.toml), '(?m)^version = "(.+?)"').Groups[1].Value
$name = "kubeslop-$version-windows-$Arch"
$packages = Join-Path (Get-Location) "target\packages"
$folder = Join-Path $packages $name
$zip = "$folder.zip"
Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $folder, $zip
New-Item -ItemType Directory -Force $folder | Out-Null
$program = Join-Path $folder "kubeslop.exe"
Copy-Item "target\$target\release\kubeslop.exe" $program

# The C++ runtime isn't part of Windows, and a zip can't install it. It may be shipped beside the
# program instead, so take along whichever of its libraries this build really uses.
$runtimeArch = if ($Arch -eq "aarch64") { "arm64" } else { "x64" }
$pattern = Join-Path $visualStudio "VC\Redist\MSVC\*\$runtimeArch\Microsoft.VC*.CRT\*.dll"
$runtime = @(Get-ChildItem $pattern | Sort-Object { [version]$_.VersionInfo.FileVersionRaw })
$dumpbin = Get-ChildItem (Join-Path $visualStudio "VC\Tools\MSVC\*\bin\Host*\*\dumpbin.exe") |
    Select-Object -Last 1
if (-not $dumpbin) { throw "dumpbin.exe was not found in $visualStudio" }
$pending = New-Object System.Collections.Queue
$pending.Enqueue($program)
while ($pending.Count -gt 0) {
    $imports = Invoke-Checked $dumpbin.FullName @("/nologo", "/dependents", $pending.Dequeue())
    foreach ($line in $imports) {
        $library = $line.Trim()
        if ($library -notmatch '^(vcruntime|msvcp|concrt|vccorlib)\w*\.dll$') { continue }
        $copy = Join-Path $folder $library
        if (Test-Path $copy) { continue }
        $source = $runtime | Where-Object { $_.Name -eq $library } | Select-Object -Last 1
        if (-not $source) { throw "$library is needed, but not in $pattern" }
        Copy-Item $source.FullName $copy
        $pending.Enqueue($copy)
    }
}

Compress-Archive -Path $folder -DestinationPath $zip
Remove-Item -Recurse -Force $folder
Write-Host "Built $zip"
