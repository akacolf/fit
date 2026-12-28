# Install fit on Windows from its GitHub releases:
#
#   irm https://github.com/akacolf/fit/releases/latest/download/install.ps1 | iex
#
# $env:FIT_VERSION       version to install, such as 0.14.0 (default: the latest release)
# $env:FIT_INSTALL_DIR   where to put fit.exe (default: ~\.local\bin)
# $env:FIT_NO_PATH       1: do not add that directory to your PATH
# $env:FIT_AGENTS        no: do not teach the coding agents on this computer to use fit
#                        refresh: only bring up to date what they were taught before

# Everything runs from here, so a script cut off mid-download does nothing. It never calls
# `exit`, which would close the window of whoever pasted the command.
function Install-Fit {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue' # drawing it makes downloads many times slower
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor 3072
    $repo = 'https://github.com/akacolf/fit'

    $cpu = $env:PROCESSOR_ARCHITEW6432
    if (-not $cpu) { $cpu = $env:PROCESSOR_ARCHITECTURE }
    switch ($cpu) {
        'AMD64' { $target = 'x86_64-pc-windows-msvc' }
        'ARM64' { $target = 'aarch64-pc-windows-msvc' }
        default { throw "fit install: there is no binary for Windows on $cpu" }
    }

    if ($env:FIT_VERSION) {
        $tag = 'v' + $env:FIT_VERSION.TrimStart('v')
    } else {
        $request = [Net.WebRequest]::Create("$repo/releases/latest")
        $request.Method = 'HEAD'
        $request.UserAgent = 'fit-install'
        $response = $request.GetResponse()
        $tag = $response.ResponseUri.Segments[-1]
        $response.Close()
        if ($tag -notmatch '^v[0-9]') { throw 'fit install: could not find the latest release' }
    }

    $dir = $env:FIT_INSTALL_DIR
    if (-not $dir) { $dir = Join-Path $env:USERPROFILE '.local\bin' }
    $name = "fit-$tag-$target"
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ('fit-install-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory $tmp | Out-Null
    try {
        Write-Host "Downloading fit $tag for $target"
        $zip = Join-Path $tmp "$name.zip"
        foreach ($file in "$name.zip", "$name.zip.sha256") {
            $url = "$repo/releases/download/$tag/$file"
            Invoke-WebRequest -UseBasicParsing $url -OutFile (Join-Path $tmp $file)
        }
        $expected = ((Get-Content -Raw "$zip.sha256").Trim() -split '\s+')[0]
        $actual = (Get-FileHash -Algorithm SHA256 $zip).Hash
        if (-not $expected -or $actual -ne $expected) {
            throw 'fit install: the checksum of the download does not match; nothing was installed'
        }
        Expand-Archive $zip $tmp

        # Stage next to the destination, and make sure that it runs here before it replaces
        # one that works.
        New-Item -ItemType Directory -Force $dir | Out-Null
        $dir = (Resolve-Path $dir).ProviderPath
        $exe = Join-Path $dir 'fit.exe'
        $id = [Guid]::NewGuid().ToString('N')
        $staged = Join-Path $dir ".fit-new-$id.exe"
        $old = Join-Path $dir ".fit-old-$id.exe"
        Copy-Item (Join-Path $tmp "$name\fit.exe") $staged
        try {
            & $staged --version | Out-Null
            if ($LASTEXITCODE -ne 0) { throw 'fit install: the binary does not run on this system' }
            # A program that is running cannot be replaced, but it can be renamed.
            if (Test-Path $exe) { Move-Item $exe $old }
            try {
                Move-Item $staged $exe
            } catch {
                if (Test-Path $old) { Move-Item $old $exe }
                throw
            }
        } finally {
            Remove-Item -Force $staged -ErrorAction SilentlyContinue
        }
        # One that still runs stays until the next time.
        Get-ChildItem -Force $dir -Filter '.fit-old-*.exe' |
            Remove-Item -Force -ErrorAction SilentlyContinue
        Write-Host "Installed $(& $exe --version) to $exe"
    } finally {
        Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    }

    $known = ($env:Path -split ';') | Where-Object { $_.TrimEnd('\') -eq $dir.TrimEnd('\') }
    if (-not $known) {
        if ($env:FIT_NO_PATH) {
            Write-Host "$dir is not on your PATH."
        } else {
            # Read and written as it is, since it can have variables in it.
            $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
            $path = $key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
            if (($path -split ';') -notcontains $dir) {
                $key.SetValue('Path', (@($dir) + @($path | Where-Object { $_ })) -join ';', 'ExpandString')
                # Setting any variable like this tells other programs to look again.
                [Environment]::SetEnvironmentVariable('FIT_INSTALLED', $null, 'User')
            }
            $key.Close()
            $env:Path = "$dir;$env:Path"
            Write-Host "Added $dir to your PATH. Programs that are open now see that after a restart."
        }
    }

    # It is no reason to fail if this does not work: fit itself is installed.
    if ($env:FIT_AGENTS -ne 'no') {
        $how = if ($env:FIT_AGENTS -eq 'refresh') { 'refresh' } else { 'add' }
        & $exe agents $how
        if ($LASTEXITCODE -ne 0) { Write-Host "To try this again: fit agents $how" }
    }
}

Install-Fit
