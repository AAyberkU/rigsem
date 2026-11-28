# rigsem installer (Windows PowerShell 5.1 and PowerShell 7).
#   irm https://raw.githubusercontent.com/AAyberkU/rigsem/main/install.ps1 | iex
# Downloads the latest GitHub release, checks its SHA-256, installs rigsem.exe into
# %LOCALAPPDATA%\Programs\rigsem and adds that folder to the user PATH. No admin rights needed.

& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    } catch { }

    $repo = 'AAyberkU/rigsem'
    $arch = $env:PROCESSOR_ARCHITEW6432
    if (-not $arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
    switch ($arch) {
        'AMD64' { $target = 'x86_64-pc-windows-msvc' }
        'ARM64' { $target = 'aarch64-pc-windows-msvc' }
        default { throw "rigsem: unsupported architecture '$arch' (Windows x64 and ARM64 only)" }
    }

    $asset = "rigsem-$target.zip"
    $base = "https://github.com/$repo/releases/latest/download"
    $installDir = Join-Path $env:LOCALAPPDATA 'Programs\rigsem'
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("rigsem-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmp | Out-Null

    try {
        $zip = Join-Path $tmp $asset
        Write-Host "rigsem: downloading $asset"
        Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset" -OutFile $zip
        $shaText = (Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset.sha256").Content
        if ($shaText -is [byte[]]) { $shaText = [Text.Encoding]::ASCII.GetString($shaText) }
        $expected = ([string]$shaText).Trim().Split()[0].ToLowerInvariant()
        $actual = (Get-FileHash -Algorithm SHA256 -Path $zip).Hash.ToLowerInvariant()
        if ($expected -ne $actual) {
            throw "rigsem: SHA-256 mismatch (expected $expected, got $actual). Nothing was installed."
        }

        $extract = Join-Path $tmp 'x'
        Expand-Archive -Path $zip -DestinationPath $extract -Force
        $exe = Get-ChildItem -Path $extract -Recurse -Filter 'rigsem.exe' | Select-Object -First 1
        if (-not $exe) { throw 'rigsem: rigsem.exe not found in the archive' }

        New-Item -ItemType Directory -Path $installDir -Force | Out-Null
        $dest = Join-Path $installDir 'rigsem.exe'
        try {
            Copy-Item -Path $exe.FullName -Destination $dest -Force
        } catch {
            throw "rigsem: cannot write $dest. Is rigsem running a job? Close it and run the installer again."
        }
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (-not $userPath) { $userPath = '' }
    $entries = $userPath.Split(';') | Where-Object { $_ }
    $present = $entries | Where-Object { $_.TrimEnd('\') -ieq $installDir.TrimEnd('\') }
    if (-not $present) {
        $newPath = (@($entries) + $installDir) -join ';'
        [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
        Write-Host "rigsem: added $installDir to your user PATH (open a new terminal to use it)"
    }
    if (($env:Path.Split(';') | Where-Object { $_.TrimEnd('\') -ieq $installDir.TrimEnd('\') }) -eq $null) {
        $env:Path = "$env:Path;$installDir"
    }

    $version = & $dest --version
    Write-Host "rigsem: installed $version at $dest"
    Write-Host 'rigsem: run "rigsem doctor" to check your setup'
}
