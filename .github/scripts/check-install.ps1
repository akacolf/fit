# Install a packaged build with install.ps1 and land something with it, with and without sh.
#
#   check-install.ps1 <directory with the packages>
#
# Invoke-WebRequest is replaced, so install.ps1 takes the packages from the directory.
param([string]$Dist)

$ErrorActionPreference = 'Stop'
$global:Dist = (Resolve-Path $Dist).ProviderPath
$version = [regex]::Match((Get-Content -Raw Cargo.toml), '(?m)^version = "(.*)"').Groups[1].Value
$root = Join-Path ([IO.Path]::GetTempPath()) ('fit check ' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory $root | Out-Null

function global:Invoke-WebRequest([string]$Uri, [string]$OutFile, [switch]$UseBasicParsing) {
    Copy-Item (Join-Path $global:Dist ($Uri -split '/')[-1]) $OutFile
}
function Check([bool]$Good, [string]$What) { if (-not $Good) { throw "failed: $What" } }
function Fit { & $exe @args; if ($LASTEXITCODE -ne 0) { throw "fit $args ended with $LASTEXITCODE" } }

# Not the agents of whoever runs this.
$env:HOME = Join-Path $root 'home'
New-Item -ItemType Directory (Join-Path $env:HOME '.claude') | Out-Null
$env:FIT_VERSION = $version
$env:FIT_INSTALL_DIR = Join-Path $root 'bin'
$exe = Join-Path $env:FIT_INSTALL_DIR 'fit.exe'
$script = Get-Content -Raw install.ps1
Invoke-Expression $script
Check ((Fit --version) -eq "fit $version") 'the version'
Check (Test-Path (Join-Path $env:HOME '.claude/skills/fit-vcs/SKILL.md')) 'the skill for agents'
Check (([Environment]::GetEnvironmentVariable('Path', 'User') -split ';') -contains $env:FIT_INSTALL_DIR) 'the PATH'

# Again, while the old one is running.
$running = Start-Process $exe 'watch' -WorkingDirectory (Get-Location) -PassThru -WindowStyle Hidden
Invoke-Expression $script
Check ((Fit --version) -eq "fit $version") 'the version after replacing one that runs'
if (-not $running.HasExited) { $running.Kill() }

foreach ($who in 'AUTHOR', 'COMMITTER') {
    Set-Item "env:GIT_${who}_NAME" test
    Set-Item "env:GIT_${who}_EMAIL" test@example.com
}
function Land([string]$Name, [string]$Test) {
    $repo = Join-Path $root $Name
    Fit init $repo | Out-Null
    Push-Location $repo
    Fit spawn one | Out-Null
    Push-Location "../$Name.fit/one"
    Set-Content hello.txt hello
    Fit land -m 'Add hello' --verify $Test | Out-Null
    Fit drop | Out-Null
    Pop-Location
    Check ((Fit show main:hello.txt) -eq 'hello') "landing in $Name"
    Pop-Location
}
Land 'with-sh' 'test -f hello.txt'
# Where Git for Windows is not installed, tests run with cmd.
$path = $env:Path
$env:Path = "$env:SystemRoot\System32;$env:SystemRoot"
# Windows sets the first of these from the second for every program that starts.
$env:ProgramFiles = $env:ProgramW6432 = Join-Path $root 'none'
Land 'without-sh' 'if not exist hello.txt exit 1'
$env:Path = $path
Write-Host 'Installed, replaced itself, and landed tested commits'
