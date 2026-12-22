# Installs flow, AgentFlow's command, and agentflow-builder (for `flow builder add`) into
# %USERPROFILE%\.local\bin, puts that on the PATH, and connects flow to @URL@. As the user who'll
# use flow, in PowerShell:
#   irm @URL@/install.ps1 | iex
& {
  $ErrorActionPreference = 'Stop'
  $ProgressPreference = 'SilentlyContinue'
  $url = '@URL@'
  $bin = Join-Path $env:USERPROFILE '.local\bin'
  New-Item -ItemType Directory -Force $bin | Out-Null
  # Downloads a program next to its place and checks it against its checksum.
  function Get-Program($name) {
    $new = Join-Path $bin ".$name.new.exe"
    try {
      Invoke-WebRequest -UseBasicParsing "$url/download/windows-x86_64/$name.exe" -OutFile $new
      $sum = Invoke-RestMethod -UseBasicParsing "$url/download/windows-x86_64/$name.exe.sha256"
    } catch {
      Remove-Item -Force -ErrorAction SilentlyContinue $new
      throw "Couldn't download $name from $url (it has one for Windows with each live install or release): $_"
    }
    if ((Get-FileHash -Algorithm SHA256 $new).Hash -ne ("$sum" -split '\s+')[0]) {
      Remove-Item -Force $new
      throw "$name.exe doesn't match its checksum; it wasn't installed."
    }
    $new
  }
  # Puts a program in its place. One that's running can't be overwritten, but it can be renamed.
  function Set-Program($new, $path) {
    if (Test-Path $path) { Move-Item -Force $path ($path -replace '\.exe$', '.old.exe') }
    Move-Item -Force $new $path
  }
  $flow = Join-Path $bin 'flow.exe'
  $new = Get-Program 'flow'
  $version = & $new --version
  if ($LASTEXITCODE -ne 0) { Remove-Item -Force $new; throw "flow.exe doesn't run on this machine." }
  Set-Program $new $flow
  Write-Host "Installed $version in $bin."
  $builder = Join-Path $bin 'agentflow-builder.exe'
  $new = try { Get-Program 'agentflow-builder' } catch { Write-Host "$_" }
  if ($new) {
    Set-Program $new $builder
    Write-Host "Installed agentflow-builder (for flow builder add) in $bin."
    # This machine's builder has a copy of its own: it takes the new program now.
    if (Get-Service agentflow-builder -ErrorAction SilentlyContinue) {
      try {
        $own = Join-Path $env:ProgramFiles 'agentflow-builder'
        $copy = Join-Path $own '.agentflow-builder.new.exe'
        Copy-Item -Force $builder $copy
        Stop-Service agentflow-builder
        Set-Program $copy (Join-Path $own 'agentflow-builder.exe')
        Start-Service agentflow-builder
        Write-Host "Restarted this machine's builder with it."
      } catch {
        Write-Host "This machine's builder wasn't updated: $_"
        Write-Host 'Run this again in a terminal started with "Run as administrator".'
      }
    }
  }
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
