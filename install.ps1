# Installs the latest agent-sidekick release for Windows (x86_64).
& {
  $ErrorActionPreference = 'Stop'

  function Update-AgentSidekickUserPath {
    param([string]$Bindir)

    $options = [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
    try {
      $userPath = [string]$key.GetValue('Path', '', $options)
      if (($userPath -split ';') -contains $Bindir) { return }
      $kind = if (@($key.GetValueNames()) -contains 'Path') {
        $key.GetValueKind('Path')
      } else {
        [Microsoft.Win32.RegistryValueKind]::ExpandString
      }
      $newPath = if ([string]::IsNullOrEmpty($userPath)) { $Bindir } else { "$userPath;$Bindir" }
      $key.SetValue('Path', $newPath, $kind)
    } finally {
      $key.Dispose()
    }

    $probe = [guid]::NewGuid().ToString()
    [Environment]::SetEnvironmentVariable($probe, '1', 'User')
    [Environment]::SetEnvironmentVariable($probe, [NullString]::Value, 'User')
    Write-Host 'Added the install folder to your PATH. Open a new terminal to use it.'
  }

  $repo = 'https://github.com/markadv/agent-sidekick'
  $target = 'x86_64-pc-windows-msvc'
  $bindir = Join-Path $env:LOCALAPPDATA 'Programs\agent-sidekick'

  $tag = (Invoke-RestMethod -Uri 'https://api.github.com/repos/markadv/agent-sidekick/releases/latest' -UseBasicParsing).tag_name
  if (-not $tag) { throw 'Could not find the latest release.' }

  $name = "agent-sidekick-$tag-$target"
  $tmp = Join-Path ([IO.Path]::GetTempPath()) ([IO.Path]::GetRandomFileName())
  New-Item -ItemType Directory -Path $tmp | Out-Null
  try {
    $archive = Join-Path $tmp "$name.tar.gz"
    Invoke-WebRequest -Uri "$repo/releases/download/$tag/$name.tar.gz" -OutFile $archive -UseBasicParsing
    Invoke-WebRequest -Uri "$repo/releases/download/$tag/$name.tar.gz.sha256" -OutFile "$archive.sha256" -UseBasicParsing
    $expected = ((Get-Content -Raw "$archive.sha256") -split '\s+')[0]
    $actual = (Get-FileHash -Algorithm SHA256 -Path $archive).Hash
    if ($actual -ne $expected) { throw "Checksum mismatch for $name.tar.gz." }
    tar -xzf $archive -C $tmp
    if ($LASTEXITCODE -ne 0) { throw 'Could not unpack the download.' }
    New-Item -ItemType Directory -Force -Path $bindir | Out-Null
    Copy-Item -Force (Join-Path $tmp "$name\agent-sidekick.exe") $bindir
  } finally {
    Remove-Item -Recurse -Force $tmp
  }

  Update-AgentSidekickUserPath $bindir
  Write-Host "Installed agent-sidekick $tag to $bindir"
}
