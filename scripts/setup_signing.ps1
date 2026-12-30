$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$signDir = Join-Path $root ".workbuddy\signing"
New-Item -ItemType Directory -Force -Path $signDir | Out-Null

$subject = "CN=HandEye Self-Signed, O=HandEye"
$pfxName = "handeye-selfsigned.pfx"
$pfxPath = Join-Path $signDir $pfxName
$passwordPath = Join-Path $signDir "password.txt"
$fallbackPassword = "HandEye-SelfSigned-2026"

$cert = Get-ChildItem "Cert:\CurrentUser\My" -CodeSigningCert |
    Where-Object { $_.Subject -eq $subject } |
    Sort-Object NotAfter -Descending |
    Select-Object -First 1

if (-not $cert) {
    $cert = New-SelfSignedCertificate `
        -Type CodeSigningCert `
        -Subject $subject `
        -CertStoreLocation "Cert:\CurrentUser\My" `
        -HashAlgorithm SHA256 `
        -KeyLength 2048 `
        -KeyExportPolicy Exportable `
        -NotAfter (Get-Date).AddYears(2)
}

$password = $fallbackPassword
if (Test-Path $passwordPath) {
    $fromFile = (Get-Content $passwordPath -Raw).Trim()
    if ($fromFile.Length -gt 0) { $password = $fromFile }
} else {
    Set-Content -Path $passwordPath -Value $fallbackPassword -Encoding ASCII
}

$secure = ConvertTo-SecureString -String $password -Force -AsPlainText
Export-PfxCertificate -Cert $cert -FilePath $pfxPath -Password $secure -Force | Out-Null

$thumb = $cert.Thumbprint.ToUpperInvariant()
$meta = [ordered]@{
    subject    = $cert.Subject
    thumbprint = $thumb
    pfx        = $pfxName
    not_after  = $cert.NotAfter.ToString("yyyy-MM-dd")
    password_source = if (Test-Path $passwordPath) { "password.txt or fallback" } else { "fallback" }
}
$meta | ConvertTo-Json | Set-Content -Path (Join-Path $signDir "cert.json") -Encoding UTF8

"SIGNING_CERT_READY subject=$($cert.Subject) thumbprint=$thumb pfx=$pfxName"
