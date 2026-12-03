# S0: is the image's platform certificate AOSP's public test certificate?
# Compares the certificate that signs /system/framework/framework-res.apk (the platform key by
# definition) and the "platform" signer in plat_mac_permissions.xml with AOSP's platform.x509.pem.
param([Parameter(Mandatory)] [string] $Dir)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem
Add-Type -AssemblyName System.Security

$sha = [System.Security.Cryptography.SHA256]::Create()
function Get-Hex([byte[]] $b) { ($b | ForEach-Object { $_.ToString('x2') }) -join '' }
function Describe([string] $what, [byte[]] $der) {
    $c = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2(, $der)
    "{0}`n  subject {1}`n  serial  {2}`n  valid   {3:yyyy-MM-dd} .. {4:yyyy-MM-dd}`n  sha256  {5}" -f $what, $c.Subject, $c.SerialNumber.ToLower(), $c.NotBefore, $c.NotAfter, (Get-Hex $sha.ComputeHash($der))
}
function U32([byte[]] $b, [int] $o) { [BitConverter]::ToUInt32($b, $o) }

# The first certificate of the first v2/v3 signer, from the APK Signing Block before the central directory.
function Get-SigningBlockCert([byte[]] $apk) {
    $eocd = -1
    for ($i = $apk.Length - 22; $i -ge [Math]::Max(0, $apk.Length - 65557); $i--) {
        if ((U32 $apk $i) -eq 0x06054b50) { $eocd = $i; break }
    }
    if ($eocd -lt 0) { return $null }
    $cd = [int](U32 $apk ($eocd + 16))
    if ([Text.Encoding]::ASCII.GetString($apk, $cd - 16, 16) -ne 'APK Sig Block 42') { return $null }
    $size = [BitConverter]::ToUInt64($apk, $cd - 24)
    $p = [int]($cd - $size - 8) + 8
    while ($p -lt $cd - 24) {
        $len = [int][BitConverter]::ToUInt64($apk, $p); $id = U32 $apk ($p + 8); $v = $p + 12
        if ($id -eq 0x7109871a -or $id -eq 0xf05368c0) {
            # signers seq -> signer -> signed data -> digests seq (skip) -> certificates seq -> cert
            $signer = $v + 4; $signed = $signer + 4; $digests = $signed + 4
            $certs = $digests + 4 + (U32 $apk $digests)
            $cert = $certs + 4; $certLen = [int](U32 $apk $cert)
            return , ($apk[($cert + 4)..($cert + 3 + $certLen)])
        }
        $p += 8 + $len
    }
    return $null
}

$apkPath = Join-Path $Dir 'framework-res.apk'
$zip = [System.IO.Compression.ZipFile]::OpenRead($apkPath)
$sigFile = $zip.Entries | Where-Object { $_.FullName -match '^META-INF/[^/]+\.(RSA|DSA|EC)$' } | Select-Object -First 1
$v1 = $null
if ($sigFile) {
    $ms = New-Object System.IO.MemoryStream; $s = $sigFile.Open(); $s.CopyTo($ms); $s.Dispose()
    $cms = New-Object System.Security.Cryptography.Pkcs.SignedCms; $cms.Decode($ms.ToArray())
    $v1 = $cms.Certificates[0].RawData
}
$zip.Dispose()
$v2 = Get-SigningBlockCert ([IO.File]::ReadAllBytes($apkPath))

$pem = Get-Content (Join-Path $Dir 'aosp-platform.x509.pem') -Raw
$aosp = [Convert]::FromBase64String(($pem -replace '-----[A-Z ]+-----', '' -replace '\s', ''))

$macPath = Join-Path $Dir 'plat_mac_permissions.xml'
$platformSigner = $null
if (Test-Path $macPath) {
    $mac = [xml](Get-Content $macPath -Raw)
    $platformSigner = $mac.policy.signer | Where-Object { $_.seinfo.value -eq 'platform' } | Select-Object -First 1
}
$macDer = $null
if ($platformSigner) {
    $h = $platformSigner.signature
    $macDer = [byte[]](0..($h.Length / 2 - 1) | ForEach-Object { [Convert]::ToByte($h.Substring($_ * 2, 2), 16) })
}

Describe 'AOSP build/make/target/product/security/platform.x509.pem' $aosp
if ($v1) { Describe 'framework-res.apk, v1 signature (META-INF)' $v1 } else { 'framework-res.apk has no v1 signature' }
if ($v2) { Describe 'framework-res.apk, v2/v3 signing block' $v2 } else { 'framework-res.apk has no v2/v3 signing block' }
if ($macDer) { Describe 'plat_mac_permissions.xml, seinfo "platform"' $macDer } else { 'no platform signer in plat_mac_permissions.xml' }
$want = Get-Hex $sha.ComputeHash($aosp)
foreach ($pair in @(@('v1', $v1), @('v2/v3', $v2), @('mac_permissions', $macDer))) {
    if ($pair[1]) { '{0} identical to AOSP test platform cert: {1}' -f $pair[0], ((Get-Hex $sha.ComputeHash([byte[]]$pair[1])) -eq $want) }
}
