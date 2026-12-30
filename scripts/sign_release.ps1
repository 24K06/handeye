$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$signDir = Join-Path $root ".workbuddy\signing"
$metaPath = Join-Path $signDir "cert.json"
if (-not (Test-Path $metaPath)) {
    "SIGN_FAIL missing_cert_meta run setup_signing.ps1 first"
    exit 2
}
$meta = Get-Content $metaPath -Raw | ConvertFrom-Json
$pfxPath = Join-Path $signDir $meta.pfx
$passwordPath = Join-Path $signDir "password.txt"
$password = "HandEye-SelfSigned-2026"
if (Test-Path $passwordPath) {
    $fromFile = (Get-Content $passwordPath -Raw).Trim()
    if ($fromFile.Length -gt 0) { $password = $fromFile }
}

$cargo = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
if (-not (Test-Path $cargo)) { $cargo = "cargo" }
Push-Location $root
try {
    & $cargo build --release
    if ($LASTEXITCODE -ne 0) { "BUILD_FAIL exit=$LASTEXITCODE"; exit $LASTEXITCODE }
} finally {
    Pop-Location
}

$ver = Get-Content (Join-Path $root "version.json") -Raw | ConvertFrom-Json
$dist = Join-Path $root "dist"
New-Item -ItemType Directory -Force -Path $dist | Out-Null
$out = Join-Path $dist ("handeye-v{0}.exe" -f $ver.display)
Copy-Item (Join-Path $root "target\release\handeye.exe") $out -Force

$pf86 = ${env:ProgramFiles(x86)}
$signtool = Get-ChildItem "$pf86\Windows Kits\10\bin\*\x64\signtool.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName | Select-Object -Last 1
if (-not $signtool) { "SIGN_FAIL signtool_missing"; exit 3 }

& $signtool.FullName sign /f $pfxPath /p $password /fd sha256 $out | Out-Null
if ($LASTEXITCODE -ne 0) { "SIGN_FAIL exit=$LASTEXITCODE"; exit 4 }

$hash = (Get-FileHash $out -Algorithm SHA256).Hash
$size = (Get-Item $out).Length
"RELEASE_READY path=$out sha256=$hash bytes=$size display=$($ver.display) build=$($ver.build)"
