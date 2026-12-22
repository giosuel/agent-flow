# Installs flow, AgentFlow's command, into %USERPROFILE%\.local\bin, puts that on
# the PATH, and connects flow to @URL@. As the user who'll use flow, in PowerShell:
#   irm @URL@/install.ps1 | iex
& {
  $ErrorActionPreference = 'Stop'
  $ProgressPreference = 'SilentlyContinue'
  $url = '@URL@'
  $bin = Join-Path $env:USERPROFILE '.local\bin'
  $flow = Join-Path $bin 'flow.exe'
  $new = Join-Path $bin '.flow.new.exe'
  New-Item -ItemType Directory -Force $bin | Out-Null
  try {
    Invoke-WebRequest -UseBasicParsing "$url/download/windows-x86_64/flow.exe" -OutFile $new
    $sum = Invoke-RestMethod -UseBasicParsing "$url/download/windows-x86_64/flow.exe.sha256"
  } catch {
    Remove-Item -Force -ErrorAction SilentlyContinue $new
    throw "Couldn't download flow from $url (it has one for Windows with each live install or release): $_"
  }
  if ((Get-FileHash -Algorithm SHA256 $new).Hash -ne ("$sum" -split '\s+')[0]) {
    Remove-Item -Force $new
    throw "flow.exe doesn't match its checksum; it wasn't installed."
  }
  $version = & $new --version
  if ($LASTEXITCODE -ne 0) { Remove-Item -Force $new; throw "flow.exe doesn't run on this machine." }
  # One that's running can't be overwritten, but it can be renamed.
  if (Test-Path $flow) { Move-Item -Force $flow (Join-Path $bin 'flow.old.exe') }
  Move-Item -Force $new $flow
  Write-Host "Installed $version in $bin."
  # The user's PATH as it's written in the registry, with its %variables% left alone.
  $key = 'HKCU:\Environment'
  $path = [string](Get-Item $key).GetValue('Path', '', 'DoNotExpandEnvironmentNames')
  if (($path -split ';') -notcontains $bin) {
    Set-ItemProperty $key Path (($path.TrimEnd(';'), $bin | Where-Object { $_ }) -join ';') -Type ExpandString
    # Setting any variable this way tells Windows that they changed: new terminals see the PATH.
    [Environment]::SetEnvironmentVariable('AGENTFLOW_INSTALL', $null, 'User')
    Write-Host "Added $bin to your PATH."
  }
  if (($env:Path -split ';') -notcontains $bin) { $env:Path = "$env:Path;$bin" }
  & $flow connect $url
}
