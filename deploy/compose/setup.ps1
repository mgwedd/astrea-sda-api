# Creates .env and secrets/ for compose.yaml, on Windows. Keeps what already exists.
# Needs PowerShell 7.3 or later, or an openssl.exe (Git for Windows brings one).
# Usage: ./setup.ps1 -AdminEmail admin@example.com [-HostName localhost]
param(
    [Parameter(Mandatory)][ValidatePattern('^[A-Za-z0-9._+-]+@[A-Za-z0-9.-]+$')][string]$AdminEmail,
    [ValidatePattern('^[A-Za-z0-9.-]+$')][string]$HostName = 'localhost'
)
$ErrorActionPreference = 'Stop'

$root = $PSScriptRoot
$secrets = Join-Path $root 'secrets'
New-Item -ItemType Directory -Force -Path $secrets, (Join-Path $secrets 'tls'), (Join-Path $root 'feeds') | Out-Null
if ($env:OS -eq 'Windows_NT') {
    # Only the current user may open the directory.
    $user = [Security.Principal.WindowsIdentity]::GetCurrent().Name
    icacls $secrets /inheritance:r /grant:r "${user}:(OI)(CI)F" | Out-Null
    if ($LASTEXITCODE) { throw "icacls failed for $secrets" }
}

# Plain UTF-8 without a byte order mark, and no line ending added.
function Write-Text([string]$Path, [string]$Text) {
    [IO.File]::WriteAllText($Path, $Text, (New-Object Text.UTF8Encoding $false))
}

$private = Join-Path $secrets 'rsa_private.pem'
$public = Join-Path $secrets 'rsa_public.pem'
if ((Test-Path $private) -ne (Test-Path $public)) {
    throw "Only one of the two key files exists in $secrets. Restore the other, or delete both to start over."
}
if (-not (Test-Path $private)) {
    if ($PSVersionTable.PSVersion -ge [version]'7.3') {
        $rsa = [Security.Cryptography.RSA]::Create(3072)
        Write-Text $private ($rsa.ExportPkcs8PrivateKeyPem() + "`n")
        Write-Text $public ($rsa.ExportSubjectPublicKeyInfoPem() + "`n")
        $rsa.Dispose()
    } else {
        $openssl = (Get-Command openssl -ErrorAction SilentlyContinue).Source
        if (-not $openssl) { $openssl = Join-Path $env:ProgramFiles 'Git\usr\bin\openssl.exe' }
        if (-not (Test-Path $openssl)) { throw 'Install PowerShell 7 or Git for Windows, then run this again.' }
        # Windows PowerShell turns a program's messages on stderr into errors.
        $ErrorActionPreference = 'Continue'
        & $openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:3072 -out $private 2>$null
        $failed = $LASTEXITCODE
        if (-not $failed) { & $openssl pkey -in $private -pubout -out $public 2>$null; $failed = $LASTEXITCODE }
        $ErrorActionPreference = 'Stop'
        if ($failed) {
            Remove-Item $private, $public -ErrorAction SilentlyContinue
            throw 'openssl could not create the key pair'
        }
    }
}

$random = [Security.Cryptography.RandomNumberGenerator]::Create()
foreach ($name in 'postgres_password', 'redis_password', 'admin_password') {
    $path = Join-Path $secrets $name
    if (-not (Test-Path $path)) {
        $bytes = New-Object byte[] 24
        $random.GetBytes($bytes)
        Write-Text $path ([BitConverter]::ToString($bytes).Replace('-', '').ToLowerInvariant())
    }
}

$envFile = Join-Path $root '.env'
if (Test-Path $envFile) {
    Write-Output '.env exists and was left as it is'
} else {
    $text = [IO.File]::ReadAllText((Join-Path $root '.env.example')).Replace("`r`n", "`n")
    $text = $text -replace '(?m)^ASTREA_HOSTNAME=.*$', "ASTREA_HOSTNAME=$HostName"
    $text = $text -replace '(?m)^BOOTSTRAP_ADMIN_EMAIL=.*$', "BOOTSTRAP_ADMIN_EMAIL=$AdminEmail"
    Write-Text $envFile $text
}
Write-Output 'Ready. Next: docker compose up -d --build --wait'
Write-Output "The administrator's password is in $(Join-Path $secrets 'admin_password')"
