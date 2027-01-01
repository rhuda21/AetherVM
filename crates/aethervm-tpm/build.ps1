# Builds aethervm_tpm.dll, Microsoft's TPM 2.0 in software, and puts it beside the firmware.
# OpenSSL needs a Perl for Windows to be built, such as Strawberry Perl. Without -Perl, the one in
# PATH is used. This takes 10 to 15 minutes, but only once: the finished OpenSSL stays in
# target\openssl, and while it is there, no Perl is needed.
param([string]$Perl = 'perl')
$ErrorActionPreference = 'Stop'
$root = Split-Path (Split-Path $PSScriptRoot)
$openssl = "$root\target\openssl"
$settings = @{ OPENSSL_NO_VENDOR = '1'; OPENSSL_STATIC = '1'; OPENSSL_DIR = $openssl }
$is_built = Test-Path "$openssl\lib\libcrypto.lib"
if (-not $is_built) {
    $system = & $Perl -MIPC::Cmd -e 'print $^O'
    if ($system -ne 'MSWin32') { throw 'A Perl for Windows is missing. Give its perl.exe with -Perl.' }
    $settings = @{ OPENSSL_SRC_PERL = (Get-Command $Perl).Source }
}

Push-Location $PSScriptRoot
try {
    $settings.GetEnumerator() | ForEach-Object { Set-Item "Env:$($_.Key)" $_.Value }
    cargo build --release --locked --target-dir "$root\target\tpm"
    if ($LASTEXITCODE -ne 0) { throw 'The build failed.' }
} finally {
    $settings.Keys | ForEach-Object { Remove-Item "Env:$_" }
    Pop-Location
}
if (-not $is_built) {
    $library = Get-ChildItem "$root\target\tpm\release\build" -Recurse -Filter libcrypto.lib |
        Where-Object { Test-Path "$($_.Directory.Parent.FullName)\include\openssl" } | Select-Object -First 1
    if ($library) {
        New-Item -ItemType Directory -Force $openssl | Out-Null
        'include', 'lib' | ForEach-Object { Copy-Item "$($library.Directory.Parent.FullName)\$_" $openssl -Recurse -Force }
    }
}
$folder = "$root\images\firmware"
New-Item -ItemType Directory -Force $folder | Out-Null
Copy-Item "$root\target\tpm\release\aethervm_tpm.dll", "$PSScriptRoot\tpm copyright.txt" $folder
Get-Item "$folder\aethervm_tpm.dll"
