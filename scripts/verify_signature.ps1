param(
    [Parameter(Mandatory = $true)][string]$File
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$metaPath = Join-Path $root ".workbuddy\signing\cert.json"
if (-not (Test-Path $File)) { "VERIFY_FAIL missing_file"; exit 2 }
if (-not (Test-Path $metaPath)) { "VERIFY_FAIL missing_cert_meta"; exit 3 }
$meta = Get-Content $metaPath -Raw | ConvertFrom-Json

$sig = Get-AuthenticodeSignature -FilePath $File
if ($null -eq $sig.SignerCertificate) {
    "VERIFY_FAIL unsigned status=$($sig.Status)"
    exit 1
}
# 自签证书不在受信任根存储时 Status 为 UnknownError，但哈希有效；Valid 同样接受
if ($sig.Status -ne "Valid" -and $sig.Status -ne "UnknownError") {
    "VERIFY_FAIL signature_status=$($sig.Status)"
    exit 1
}
if ($sig.SignerCertificate.Subject -ne $meta.subject) {
    "VERIFY_FAIL subject_mismatch got=$($sig.SignerCertificate.Subject)"
    exit 1
}
if ($sig.SignerCertificate.Thumbprint.ToUpperInvariant() -ne $meta.thumbprint.ToUpperInvariant()) {
    "VERIFY_FAIL thumbprint_mismatch got=$($sig.SignerCertificate.Thumbprint)"
    exit 1
}

"VERIFY_OK subject=$($meta.subject) thumbprint=$($meta.thumbprint) status=$($sig.Status)"
exit 0
