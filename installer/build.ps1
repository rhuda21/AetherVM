# Builds AetherVM and its installer, target\installer\AetherVM-<version>-setup.exe.
# Needs Inno Setup 6.7: winget install JRSoftware.InnoSetup
# The firmware, the BIOS and the TPM in images\firmware go into the installer, see the README.
# Also makes target\installer\update.txt. A release on GitHub needs both files, as AetherVM finds its
# updates through the text.
# While AetherVM runs, give another build folder: build.ps1 -BuildFolder target\test-build
param([string]$BuildFolder = 'target')
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot

$places = "$env:LOCALAPPDATA\Programs\Inno Setup 6", "${env:ProgramFiles(x86)}\Inno Setup 6", "$env:ProgramFiles\Inno Setup 6"
$compiler = $places | ForEach-Object { "$_\ISCC.exe" } | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $compiler) { throw 'Inno Setup is missing: winget install JRSoftware.InnoSetup' }

$version = (Select-String -Path "$root\apps\aethervm-player\Cargo.toml" -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
Push-Location $root
try {
    cargo build --release --target-dir $BuildFolder
    if ($LASTEXITCODE -ne 0) { throw 'The build failed.' }
    & $compiler /Qp "/DVersion=$version" "/DPrograms=$root\$BuildFolder\release" installer\AetherVM.iss
    if ($LASTEXITCODE -ne 0) { throw 'The installer could not be made.' }
} finally {
    Pop-Location
}
$installer = Get-Item "$root\target\installer\AetherVM-$version-setup.exe"
$hash = (Get-FileHash $installer -Algorithm SHA256).Hash.ToLower()
$about = Join-Path $installer.DirectoryName 'update.txt'
[IO.File]::WriteAllText($about, "version = $version`nsha256 = $hash`n")
$installer
Get-Item $about
