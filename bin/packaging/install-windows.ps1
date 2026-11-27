[CmdletBinding()]
param(
  [Parameter(Mandatory = $true)][string]$Archive,
  [ValidateSet('development', 'test', 'staging', 'demo', 'production')][string]$Environment = 'production',
  [ValidateSet('standalone', 'cloud')][string]$Profile = 'standalone',
  [string]$ConfigFile,
  [switch]$DryRun
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $ConfigFile) { $ConfigFile = Join-Path $env:ProgramData 'sdkwork\aiot\config.toml' }
if (-not (Test-Path -LiteralPath $Archive -PathType Leaf)) { throw "Missing archive: $Archive" }
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Run this installer as Administrator.' }
function Invoke-Plan([string]$Command, [string[]]$Arguments) {
  if ($DryRun) { Write-Output ("dry-run: " + $Command + ' ' + ($Arguments -join ' ')); return }
  & $Command @Arguments
  if ($LASTEXITCODE -ne 0) { throw "$Command failed with exit code $LASTEXITCODE" }
}
$hash = (Get-FileHash -LiteralPath $Archive -Algorithm SHA256).Hash.ToLowerInvariant()
$release = Join-Path $env:ProgramFiles ("sdkwork\aiot\releases\" + $hash)
$binaryDir = Join-Path $env:ProgramFiles 'sdkwork\aiot\bin'
$stage = Join-Path $env:ProgramData ("sdkwork\aiot\stage\" + $hash)
if (-not $DryRun) {
  $null = New-Item -ItemType Directory -Force -Path $release, $binaryDir, $stage, (Split-Path -Parent $ConfigFile)
  Add-Type -AssemblyName System.IO.Compression.FileSystem
  $zip = [IO.Compression.ZipFile]::OpenRead($Archive)
  try {
    foreach ($entry in $zip.Entries) {
      $destination = [IO.Path]::GetFullPath((Join-Path $stage $entry.FullName))
      if (-not $destination.StartsWith([IO.Path]::GetFullPath($stage + [IO.Path]::DirectorySeparatorChar), [StringComparison]::OrdinalIgnoreCase)) { throw "Unsafe archive entry: $($entry.FullName)" }
      if ($entry.Name) {
        $null = New-Item -ItemType Directory -Force -Path (Split-Path -Parent $destination)
        [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $destination, $true)
      }
    }
  } finally { $zip.Dispose() }
  Get-ChildItem -LiteralPath (Join-Path $stage 'bin') -File | Copy-Item -Destination $binaryDir -Force
}
$gateway = Join-Path $binaryDir 'sdkwork-api-aiot-standalone-gateway.exe'
$edge = Join-Path $binaryDir 'sdkwork-aiot-device-edge-runtime.exe'
Invoke-Plan $gateway @('--version')
Invoke-Plan $edge @('--version')
if (-not $DryRun) {
  if (-not (Test-Path -LiteralPath $ConfigFile -PathType Leaf)) {
    Copy-Item -LiteralPath (Join-Path $stage 'config\config.toml.example') -Destination $ConfigFile
    throw "Created $ConfigFile with CHANGE_ME placeholders. Configure it and re-run the installer."
  }
  if (Select-String -LiteralPath $ConfigFile -Pattern 'CHANGE_ME' -Quiet) { throw "Configuration still contains CHANGE_ME placeholders: $ConfigFile" }
} else {
  Write-Output "dry-run: validate $ConfigFile and preserve existing configuration"
}
$runtimeEnv = Join-Path (Split-Path -Parent $ConfigFile) 'runtime.env'
$settings = @{
  SDKWORK_AIOT_ENVIRONMENT = $Environment
  SDKWORK_ENVIRONMENT = $Environment
  SDKWORK_AIOT_DEPLOYMENT_PROFILE = $Profile
  SDKWORK_AIOT_PROFILE_ID = "$Profile.$Environment"
  SDKWORK_AIOT_CONFIG_FILE = $ConfigFile
  SDKWORK_AIOT_APPLICATION_PUBLIC_INGRESS_BIND = '127.0.0.1:3900'
}
foreach ($key in $settings.Keys) {
  if ($DryRun) { Write-Output "dry-run: set machine environment $key=$($settings[$key])" }
  else { [Environment]::SetEnvironmentVariable($key, [string]$settings[$key], 'Machine') }
}
if ($DryRun) { Write-Output "dry-run: write $runtimeEnv" }
else { $settings.Keys | Sort-Object | ForEach-Object { "$_=$($settings[$_])" } | Set-Content -LiteralPath $runtimeEnv -Encoding ASCII }
$productionLike = $Environment -in @('staging', 'demo', 'production')
$redisUrl = [Environment]::GetEnvironmentVariable('SDKWORK_WEB_FRAMEWORK_REDIS_URL', 'Machine')
if ($productionLike -and [string]::IsNullOrWhiteSpace($redisUrl)) {
  throw 'Production-like Windows installs require machine environment variable SDKWORK_WEB_FRAMEWORK_REDIS_URL and SDKWORK_WEB_FRAMEWORK_REDIS_PASSWORD_FILE before starting the gateway.'
}
# These are console binaries, not Windows SCM services. Start them as owned
# foreground processes and persist their PIDs; never register a fake service.
$processes = @(
  @{ Name = 'gateway'; Path = $gateway },
  @{ Name = 'edge'; Path = $edge }
)
foreach ($process in $processes) {
  $pidFile = Join-Path $env:ProgramData ("sdkwork\aiot\" + $process.Name + '.pid')
  if ($DryRun) { Write-Output "dry-run: stop prior $($process.Name) process if owned, start $($process.Path), save PID to $pidFile"; continue }
  if (Test-Path -LiteralPath $pidFile -PathType Leaf) {
    $previousId = 0
    if ([int]::TryParse((Get-Content -LiteralPath $pidFile -Raw).Trim(), [ref]$previousId)) {
      $previous = Get-Process -Id $previousId -ErrorAction SilentlyContinue
      if ($null -ne $previous) {
        if (-not [string]::Equals($previous.Path, $process.Path, [StringComparison]::OrdinalIgnoreCase)) { throw "Refusing to stop unrelated process $previousId from $pidFile" }
        Stop-Process -Id $previousId -Force
        $null = Wait-Process -Id $previousId -Timeout 10 -ErrorAction SilentlyContinue
      }
    }
  }
  $startInfo = New-Object Diagnostics.ProcessStartInfo
  $startInfo.FileName = $process.Path
  $startInfo.WorkingDirectory = $env:ProgramData
  $startInfo.UseShellExecute = $false
  foreach ($key in $settings.Keys) { $startInfo.EnvironmentVariables[$key] = [string]$settings[$key] }
  if ($productionLike) {
    foreach ($key in @('SDKWORK_WEB_FRAMEWORK_REDIS_URL', 'SDKWORK_WEB_FRAMEWORK_REDIS_PASSWORD_FILE')) {
      $value = [Environment]::GetEnvironmentVariable($key, 'Machine')
      if (-not [string]::IsNullOrWhiteSpace($value)) { $startInfo.EnvironmentVariables[$key] = $value }
    }
  }
  $child = [Diagnostics.Process]::Start($startInfo)
  if ($null -eq $child -or $child.HasExited) { throw "Failed to start $($process.Path)" }
  $child.Id | Set-Content -LiteralPath $pidFile -Encoding ASCII
}
Write-Output "Installed SDKWork AIoT $Profile.$Environment from $hash"
