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
        # .NET instead of Get-FileHash: works even when PSModulePath points at another PowerShell.
        $sha = [System.Security.Cryptography.SHA256]::Create()
        $stream = [System.IO.File]::OpenRead($zip)
        try { $actual = (-join ($sha.ComputeHash($stream) | ForEach-Object { $_.ToString('x2') })) }
        finally { $stream.Dispose(); $sha.Dispose() }
        if ($expected -ne $actual) {
            throw "rigsem: SHA-256 mismatch (expected $expected, got $actual). Nothing was installed."
        }

        $extract = Join-Path $tmp 'x'
        # .NET instead of Expand-Archive, for the same PSModulePath reason as above.
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        [System.IO.Compression.ZipFile]::ExtractToDirectory($zip, $extract)
        $exe = Get-ChildItem -Path $extract -Recurse -Filter 'rigsem.exe' | Select-Object -First 1
        if (-not $exe) { throw 'rigsem: rigsem.exe not found in the archive' }

        New-Item -ItemType Directory -Path $installDir -Force | Out-Null
        $dest = Join-Path $installDir 'rigsem.exe'
        # Leftovers from earlier upgrades; ones still in use stay until the next install.
        Get-ChildItem -Path $installDir -Filter 'rigsem.old-*.exe' -ErrorAction SilentlyContinue |
            Remove-Item -Force -ErrorAction SilentlyContinue
        try {
            Copy-Item -Path $exe.FullName -Destination $dest -Force
        } catch {
            # A running job keeps rigsem.exe open. Windows lets a running exe be renamed, so move it
            # aside; running jobs keep working and new runs use the new version.
            $aside = Join-Path $installDir ("rigsem.old-{0}.exe" -f [DateTime]::UtcNow.ToString('yyyyMMddHHmmss'))
            try {
                Move-Item -LiteralPath $dest -Destination $aside -Force
                Copy-Item -Path $exe.FullName -Destination $dest -Force
            } catch {
                throw "rigsem: cannot write $dest. Is rigsem running a job? Close it and run the installer again."
            }
        }
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }

    # Read and write the raw registry value: [Environment]::GetEnvironmentVariable expands
    # entries like %USERPROFILE%\bin and SetEnvironmentVariable would store them expanded.
    $added = $false
    $envKey = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
    try {
        $userPath = [string]$envKey.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $entries = $userPath.Split(';') | Where-Object { $_ }
        $present = $entries | Where-Object {
            $_.TrimEnd('\') -ieq $installDir.TrimEnd('\') -or
            [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') -ieq $installDir.TrimEnd('\')
        }
        if (-not $present) {
            $newPath = (@($entries) + $installDir) -join ';'
            $envKey.SetValue('Path', $newPath, [Microsoft.Win32.RegistryValueKind]::ExpandString)
            $added = $true
        }
    } finally {
        $envKey.Close()
    }
    if ($added) {
        # Tell Explorer and other programs that the environment changed, so terminals started
        # from now on see the new PATH (terminals that are already open never do).
        try {
            if (-not ('RigsemInstall.Native' -as [type])) {
                Add-Type -Namespace RigsemInstall -Name Native -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
'@
            }
            $result = [UIntPtr]::Zero
            # HWND_BROADCAST, WM_SETTINGCHANGE, SMTO_ABORTIFHUNG, 5 s.
            [void][RigsemInstall.Native]::SendMessageTimeout([IntPtr]0xffff, 0x1A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$result)
        } catch { }
        Write-Host "rigsem: added $installDir to your user PATH (open a new terminal to use it)"
    }
    if (($env:Path.Split(';') | Where-Object { $_.TrimEnd('\') -ieq $installDir.TrimEnd('\') }) -eq $null) {
        $env:Path = "$env:Path;$installDir"
    }

    $version = & $dest --version
    Write-Host "rigsem: installed $version at $dest"
    Write-Host 'rigsem: run "rigsem doctor" to check your setup'
}
