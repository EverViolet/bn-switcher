param(
    [switch]$Locked
)

# Builds a self-contained Windows Release binary with static CRT (+crt-static)
# and remapped compiler source paths (no local machine username/paths embedded).
$ErrorActionPreference = "Stop"

$proj = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location $proj

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $fallbackBin = Join-Path $env:USERPROFILE ".rustup\toolchains\stable-x86_64-pc-windows-msvc\bin"
    if (Test-Path $fallbackBin) {
        $env:PATH = "$fallbackBin;$env:PATH"
    }
}

$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
$rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE ".rustup" }
$userProfile = $env:USERPROFILE

# Order from broadest prefix to most specific because rustc applies the last matching prefix.
$sep = [char]0x1f
$flags = @(
    "-C", "target-feature=+crt-static",
    "--remap-path-prefix=$userProfile=/user",
    "--remap-path-prefix=$cargoHome=/cargo",
    "--remap-path-prefix=$rustupHome=/rustup",
    "--remap-path-prefix=$proj=."
)
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join $sep

$cargoArgs = @("build", "--release")
if ($Locked) { $cargoArgs += "--locked" }
& cargo @cargoArgs
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$exe = Join-Path $proj "target\release\bnet-account-switcher.exe"
Write-Output "Built: $exe ($([math]::Round((Get-Item $exe).Length / 1MB, 2)) MB)"
