#Requires -Version 5.1
<#
.SYNOPSIS
    Build the ferrite firmware for the Galaxy S4 (GT-I9500, Exynos 5410) and
    optionally send it to the phone's uart_boot.

.DESCRIPTION
    Compiles bsp/exynos5410 from its own directory (its .cargo/config.toml
    selects the custom target armv7a-ferrite-eabihf.json, with build-std),
    with the app given by -App (a package directory; build.rs compiles it and
    lib/ into the image), converts the ELF to the raw image uart_boot loads
    (rust-objcopy) and writes the version into it (as exynos4412.ps1 does,
    the count in the ignored bsp/exynos5410/version.txt).

    The proprietary firmware files the image builds in (the SGX's, the
    ES325's, the WiFi chip's and network.txt: a USERDATA not formatted yet
    stands in with them, and a format writes them into system/) are copied
    by -Firmware from the HAL's repository next to this one
    (..\exynos-5410-rs\firmware) into the ignored bsp/exynos5410/firmware/.
    The image then holds the network's passphrase: don't publish it.

    Upload (the HAL's tools, vendor/exynos_5410_rs/tools), run from RAM:
      uart - uartboot.py over the console UART (115200, ~11 KB/s), waiting
             -Wait seconds for uart_boot (restart the phone meanwhile), then
             the phone's output printed for -Seconds
      http - httpboot.py over WiFi (uart_boot's POST /boot)
    The firmware restarts the phone 15 s after its apps end, so SBOOT boots
    uart_boot from BOOT again.

.PARAMETER Action
    'build' (default), 'uart' or 'http'.

.PARAMETER App
    Package directory of the app (default: examples\hello).

.PARAMETER Libs
    Directories with the <id>.frx of libraries the app requires.

.PARAMETER Prof
    Build with the VM's opcode profile (cycles per opcode, printed after the run).

.PARAMETER Firmware
    Copy the firmware files from ..\exynos-5410-rs\firmware first.

.PARAMETER Port
    Serial port for 'uart' (e.g. COM12). Default: $env:EXYNOS_PORT.

.PARAMETER PhoneHost
    The phone's address for 'http'. Default: $env:EXYNOS_HOST.

.PARAMETER Wait
    Seconds to wait for uart_boot (default 30).

.PARAMETER Seconds
    'uart': how long to print the phone's output (default 40).

.EXAMPLE
    .\exynos5410.ps1 build -Firmware
    .\exynos5410.ps1 uart -Port COM12
    .\exynos5410.ps1 http -PhoneHost 192.168.88.160
#>
param(
    [ValidateSet('build', 'uart', 'http')]
    [string] $Action = 'build',
    [string] $App = 'examples\hello',
    [string[]] $Libs = @(),
    [switch] $Prof,
    [switch] $Firmware,
    [string] $Port = $env:EXYNOS_PORT,
    [string] $PhoneHost = $env:EXYNOS_HOST,
    [int] $Wait = 30,
    [int] $Seconds = 40
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$Root   = $PSScriptRoot
$BspDir = Join-Path $Root 'bsp\exynos5410'
$Out    = Join-Path $BspDir 'target\armv7a-ferrite-eabihf\release'
$Elf    = Join-Path $Out 'ferrite'
$Bin    = Join-Path $Out 'ferrite.bin'
$Tools  = Join-Path $Root 'vendor\exynos_5410_rs\tools'

if (-not (Test-Path (Join-Path $Root 'vendor\exynos_5410_rs\exynos_5410_rs\Cargo.toml'))) {
    Write-Error "HAL submodule missing. Run: git submodule update --init vendor/exynos_5410_rs"
}
if (-not (Get-Command rust-objcopy -ErrorAction SilentlyContinue)) {
    Write-Error "rust-objcopy not found. Run: cargo install cargo-binutils; rustup component add llvm-tools"
}
if ($Action -eq 'uart' -and -not $Port) {
    Write-Error "'uart' needs -Port COMx (or `$env:EXYNOS_PORT)."
}

if ($Firmware) {
    $From = Join-Path (Split-Path $Root -Parent) 'exynos-5410-rs\firmware'
    if (-not (Test-Path $From)) { Write-Error "No $From." }
    $To = Join-Path $BspDir 'firmware'
    New-Item -ItemType Directory -Force $To | Out-Null
    foreach ($d in 'sgx', 'audio', 'wifi') {
        Copy-Item -Recurse -Force (Join-Path $From $d) $To
    }
    Write-Host "[firmware] $From -> $To" -ForegroundColor Cyan
}

Write-Host "[build] app: $App" -ForegroundColor Cyan
$env:FERRITE_APP = (Resolve-Path (Join-Path $Root $App)).Path
$env:FERRITE_LIBS = ($Libs | ForEach-Object { (Resolve-Path (Join-Path $Root $_)).Path }) -join ';'
$Features = if ($Prof) { @('--features', 'prof') } else { @() }
Push-Location $BspDir
try {
    cargo build --release @Features
    if ($LASTEXITCODE -ne 0) { Write-Error "Build failed." }
}
finally {
    Pop-Location
    Remove-Item Env:FERRITE_APP, Env:FERRITE_LIBS -ErrorAction SilentlyContinue
}
rust-objcopy -O binary $Elf $Bin
if ($LASTEXITCODE -ne 0) { Write-Error "objcopy failed." }

# The version, yyyy.mm.dd.n (bsp/common/version.rs): the n-th image of the
# day that differs from the one before, written over the marker's spaces.
# version.txt keeps "<yyyy.mm.dd> <n> <SHA-256 of the image without it>".
$VersionFile = Join-Path $BspDir 'version.txt'
$Marker = 'FERRITE-VERSION:'
$Bytes = [IO.File]::ReadAllBytes($Bin)
# (Latin-1: a character a byte, at the same index)
$At = [Text.Encoding]::GetEncoding(28591).GetString($Bytes).IndexOf($Marker, [StringComparison]::Ordinal)
if ($At -lt 0) { Write-Error "No version marker in $Bin." }
$At += $Marker.Length
$Hash = (Get-FileHash -Algorithm SHA256 $Bin).Hash
$Today = Get-Date -Format 'yyyy.MM.dd'
$Day, $Count, $Last = if (Test-Path $VersionFile) { [IO.File]::ReadAllText($VersionFile).Trim() -split ' ' } else { '', '0', '' }
if ($Last -ne $Hash) {
    $Count = if ($Day -eq $Today) { [int]$Count + 1 } else { 1 }
    $Day = $Today
    [IO.File]::WriteAllText($VersionFile, "$Day $Count $Hash")
}
$Version = "$Day.$Count"
$Text = [Text.Encoding]::ASCII.GetBytes($Version.PadRight(24))
[Array]::Copy($Text, 0, $Bytes, $At, 24)
[IO.File]::WriteAllBytes($Bin, $Bytes)
Write-Host "  $Bin ($($Bytes.Length) bytes), version $Version" -ForegroundColor Green
if ($Action -eq 'build') { return }

if ($Action -eq 'uart') {
    $ToolArgs = @((Join-Path $Tools 'uartboot.py'), '--port', $Port, '--wait', $Wait, '--monitor', $Bin)
}
else {
    $ToolArgs = @((Join-Path $Tools 'httpboot.py'))
    if ($PhoneHost) { $ToolArgs += @('--host', $PhoneHost) }
    $ToolArgs += @('--wait', $Wait, $Bin)
}

Write-Host "[$Action] $(Split-Path -Leaf $ToolArgs[0])" -ForegroundColor Cyan
if ($Action -eq 'uart') {
    # --monitor prints until interrupted: stop it after -Seconds
    $p = Start-Process python -ArgumentList $ToolArgs -NoNewWindow -PassThru
    if (-not $p.WaitForExit(($Wait + $Seconds) * 1000)) { Stop-Process -Id $p.Id }
}
else {
    & python @ToolArgs
    if ($LASTEXITCODE -ne 0) { Write-Error "Upload failed." }
}
