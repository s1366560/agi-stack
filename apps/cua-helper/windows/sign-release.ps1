param([Parameter(Mandatory=$true)][string]$Path)
$ErrorActionPreference = 'Stop'
if (-not $env:WINDOWS_CERT_B64 -and -not $env:WINDOWS_CERT_PASSWORD) {
    # Match the desktop release policy when Authenticode is not configured.
    Write-Warning 'No Authenticode certificate configured. The package publisher signature remains mandatory.'
    exit 0
}
if (-not $env:WINDOWS_CERT_B64 -or -not $env:WINDOWS_CERT_PASSWORD) {
    throw 'Incomplete Authenticode credentials.'
}
$certificate = [Security.Cryptography.X509Certificates.X509Certificate2]::new(
    [Convert]::FromBase64String($env:WINDOWS_CERT_B64), $env:WINDOWS_CERT_PASSWORD,
    [Security.Cryptography.X509Certificates.X509KeyStorageFlags]::EphemeralKeySet)
try {
    $env:WINDOWS_CERT_B64 = $null
    $env:WINDOWS_CERT_PASSWORD = $null
    $signed = Set-AuthenticodeSignature -LiteralPath $Path -Certificate $certificate -HashAlgorithm SHA256 -TimestampServer 'http://timestamp.digicert.com'
    if ($signed.Status -ne 'Valid') { throw "Failed to sign Computer Use helper ($($signed.Status))." }
    $verified = Get-AuthenticodeSignature -LiteralPath $Path
    if ($verified.Status -ne 'Valid' -or $verified.SignerCertificate.Thumbprint -ne $certificate.Thumbprint -or -not $verified.TimeStamperCertificate) {
        throw 'Computer Use helper Authenticode verification failed.'
    }
} finally {
    $certificate.Dispose()
}
