[CmdletBinding()]
Param(
    [Parameter()][Alias('i')][switch]$Install,
    [Parameter()][Alias('h')][switch]$Help,
    [Parameter()][Alias('a')][string]$Architecture,
    [Parameter()][switch]$AppOnly
)

# https://stackoverflow.com/questions/57949031/powershell-script-stops-if-program-fails-like-bash-set-o-errexit
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$buildSuccess = $false

$OSArchitecture = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
    "X64" { "x86_64" }
    "Arm64" { "aarch64" }
    default { throw "Unsupported architecture" }
}

$Architecture = if ($Architecture) {
    $Architecture
} else {
    $OSArchitecture
}

$CargoOutDir = "./target/$Architecture-pc-windows-msvc/release"

function Get-VSArch {
    param(
        [string]$Arch
    )

    switch ($Arch) {
        "x86_64" { "amd64" }
        "aarch64" { "arm64" }
    }
}

$target = "$Architecture-pc-windows-msvc"

if ($Help) {
    Write-Output "Usage: bundle-windows.ps1 [-Architecture x86_64|aarch64] [-AppOnly] [-Install] [-Help]"
    Write-Output "Build the installer for Windows."
    Write-Output "Options:"
    Write-Output "  -Architecture, -a Which architecture to build (x86_64 or aarch64)"
    Write-Output "  -AppOnly          Skip building and packaging the remote server."
    Write-Output "  -Install, -i      Run the installer after building."
    Write-Output "  -Help, -h         Show this help message."
    exit 0
}

$vsDevShell = Get-ChildItem -Path "C:\Program Files\Microsoft Visual Studio\2022\*\Common7\Tools\Launch-VsDevShell.ps1" -ErrorAction SilentlyContinue | Select-Object -First 1
if ($vsDevShell) {
    Push-Location
    & $vsDevShell.FullName -Arch (Get-VSArch -Arch $Architecture) -HostArch (Get-VSArch -Arch $OSArchitecture)
    Pop-Location
}

$workspace = (Resolve-Path "$PSScriptRoot\..").Path
$env:ZED_WORKSPACE = $workspace

Push-Location -Path "$workspace\crates\wu"
$channel = if ($env:ZED_RELEASE_CHANNEL) { $env:ZED_RELEASE_CHANNEL } else { Get-Content "RELEASE_CHANNEL" }
$env:ZED_RELEASE_CHANNEL = $channel
$env:RELEASE_CHANNEL = $channel
Pop-Location

if ([string]::IsNullOrWhiteSpace($env:RELEASE_VERSION)) {
    $cargoToml = Get-Content "$workspace\crates\wu\Cargo.toml"
    $upstreamVersion = ($cargoToml | Select-String -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches.Groups[1].Value
    $plusRevision = (Get-Content "$workspace\crates\release_channel\WU_PLUS_REVISION" -Raw).Trim()
    $env:RELEASE_VERSION = "$upstreamVersion.$plusRevision"
}

$innoDir = "$workspace\inno\$Architecture"

function PrepareForBundle {
    if (Test-Path "$innoDir") {
        Remove-Item -Path "$innoDir" -Recurse -Force
    }
    New-Item -Path "$innoDir" -ItemType Directory -Force
    Copy-Item -Path "$workspace\crates\wu\resources\windows\*" -Destination "$innoDir" -Recurse -Force
    New-Item -Path "$innoDir\make_appx" -ItemType Directory -Force
    New-Item -Path "$innoDir\appx" -ItemType Directory -Force
    New-Item -Path "$innoDir\bin" -ItemType Directory -Force
    New-Item -Path "$innoDir\tools" -ItemType Directory -Force

    rustup target add $target
}

function GenerateLicenses {
    . $PSScriptRoot/generate-licenses.ps1
}

function BundleSubversion {
    $package, $checksum = switch ($Architecture) {
        'x86_64' { 'Slik-Subversion-1.14.5-x64', '77D4FE02999DDA3BDC3A20E86243AE6EDE99AAF072B4C12B0CDEDB54D88E954A' }
        'aarch64' { 'Slik-Subversion-1.14.5-ARM64', 'A912BFF8358BBDE801E1CF4B0B32B80A977BC0B3A5E06E1BC726DE05D0E600B6' }
    }
    $staging = Join-Path $innoDir 'svn-staging'
    New-Item -Path $staging -ItemType Directory | Out-Null
    try {
        $archive = Join-Path $staging "$package.zip"
        Invoke-WebRequest -Uri "https://sliksvn.com/assets/uploads/2026/03/$package.zip" -OutFile $archive
        if ((Get-FileHash $archive -Algorithm SHA256).Hash -ne $checksum) {
            throw "Subversion archive checksum mismatch for $package"
        }
        Expand-Archive -LiteralPath $archive -DestinationPath $staging
        $msi = Join-Path $staging "$package.msi"
        $extractorArchive = Join-Path $staging 'lessmsi.zip'
        Invoke-WebRequest -Uri 'https://github.com/activescott/lessmsi/releases/download/v2.12.9/lessmsi-v2.12.9.zip' -OutFile $extractorArchive
        if ((Get-FileHash $extractorArchive -Algorithm SHA256).Hash -ne '5B4E187E74B184AD3A63CCF06C3D17DAE2B8C4B6C298A996DBD51A9F6DB29D21') {
            throw 'lessmsi archive checksum mismatch'
        }
        $extractor = Join-Path $staging 'lessmsi'
        Expand-Archive -LiteralPath $extractorArchive -DestinationPath $extractor
        $extracted = Join-Path $staging 'extracted'
        & "$extractor\lessmsi.exe" x $msi "$extracted\"

        $client = @(Get-ChildItem -LiteralPath $extracted -Filter svn.exe -File -Recurse)
        if ($client.Count -ne 1) {
            throw "Expected one svn.exe in the Subversion package"
        }
        $bin = $client[0].Directory.FullName
        $destination = Join-Path $innoDir 'subversion'
        New-Item -Path $destination -ItemType Directory | Out-Null
        Copy-Item -LiteralPath $client[0].FullName -Destination $destination
        Copy-Item -Path "$bin\SlikSvn-*.dll" -Destination $destination
        foreach ($runtime in Get-ChildItem -LiteralPath $bin -Directory -Filter 'System*') {
            Copy-Item -Path "$($runtime.FullName)\*.dll" -Destination $destination
        }
        if (Test-Path "$bin\engines") {
            Copy-Item -LiteralPath "$bin\engines" -Destination $destination -Recurse
        }
        Copy-Item -LiteralPath (Join-Path (Split-Path $bin) 'Licenses') -Destination $destination -Recurse
        Copy-Item -LiteralPath "$PSScriptRoot\windows-svn-sources.txt" -Destination "$destination\Licenses\Sources.txt"

        $svn = Join-Path $destination 'svn.exe'
        # Opt in inside svn.exe, where SVN converts its Windows command line to the active code page.
        & mt.exe -nologo "-inputresource:$svn;#1" -manifest "$PSScriptRoot\windows-svn-utf8.manifest" "-outputresource:$svn;#1"
    } finally {
        Remove-Item -LiteralPath $staging -Recurse -Force
    }
}

function BuildWuAndItsFriends {
    Write-Output "Building Wu and its friends, for channel: $channel"
    cargo --config .cargo/bundle-config.toml build --locked --release --package wu --package cli --package auto_update_helper --target $target
    cargo build --locked --release --manifest-path plugin/Cargo.toml --target $target --target-dir target
    Copy-Item -Path ".\$CargoOutDir\wu.exe" -Destination "$innoDir\Wu.exe" -Force
    Copy-Item -Path ".\$CargoOutDir\cli.exe" -Destination "$innoDir\cli.exe" -Force
    Copy-Item -Path ".\$CargoOutDir\auto_update_helper.exe" -Destination "$innoDir\auto_update_helper.exe" -Force
    Copy-Item -Path ".\$CargoOutDir\wu-plus-subversion-provider.exe" -Destination "$innoDir\wu-plus-subversion-provider.exe" -Force
    switch ($channel) {
        "stable" {
            cargo --config .cargo/bundle-config.toml build --locked --release --features stable --no-default-features --package explorer_command_injector --target $target
        }
        default {
            cargo --config .cargo/bundle-config.toml build --locked --release --package explorer_command_injector --target $target
        }
    }
    Copy-Item -Path ".\$CargoOutDir\explorer_command_injector.dll" -Destination "$innoDir\zed_explorer_command_injector.dll" -Force
}

function BuildRemoteServer {
    Write-Output "Building remote_server for $target"
    cargo --config .cargo/bundle-config.toml build --locked --release --package remote_server --target $target

    $remoteServerSrc = (Resolve-Path ".\$CargoOutDir\remote_server.exe").Path
    $remoteServerDst = "$workspace\target\wu-remote-server-windows-$Architecture.gz"
    Write-Output "Compressing remote_server to $remoteServerDst"

    $input = [System.IO.File]::OpenRead($remoteServerSrc)
    $output = [System.IO.File]::Create($remoteServerDst)
    $gzip = New-Object System.IO.Compression.GZipStream($output, [System.IO.Compression.CompressionLevel]::Optimal)
    try {
        $input.CopyTo($gzip)
    } finally {
        $gzip.Dispose()
        $output.Dispose()
        $input.Dispose()
    }
}

function MakeAppx {
    $manifestFile = "$workspace\crates\explorer_command_injector\AppxManifest.xml"
    $manifest = Get-Content -Raw $manifestFile
    if ($channel -eq "dev") {
        $manifest = $manifest.Replace('Chenqinru.WuPlus', 'Chenqinru.WuPlus.Dev').Replace(
            '68a3714a-322a-4a70-8b1a-b3fbe7bfdd37', 'b9f0a052-0bf1-43f4-980e-ef0743d3434a')
    }
    Set-Content -Path "$innoDir\make_appx\AppxManifest.xml" -Value $manifest -Encoding utf8
    $makeAppx = Get-ChildItem -Path "C:\Program Files (x86)\Windows Kits\10\bin\10.*\x64\makeappx.exe" -ErrorAction SilentlyContinue | Sort-Object FullName -Descending | Select-Object -First 1
    if (-not $makeAppx) {
        throw "makeappx.exe not found; install the Windows 10/11 SDK"
    }
    & $makeAppx.FullName pack /d "$innoDir\make_appx" /p "$innoDir\zed_explorer_command_injector.appx" /nv
}

function DownloadAMDGpuServices {
    # If you update the AGS SDK version, please also update the version in `crates/gpui/src/platform/windows/directx_renderer.rs`
    $url = "https://codeload.github.com/GPUOpen-LibrariesAndSDKs/AGS_SDK/zip/refs/tags/v6.3.0"
    $zipPath = ".\AGS_SDK_v6.3.0.zip"
    Invoke-WebRequest -Uri $url -OutFile $zipPath
    if ((Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash -ne '292c5ce0c7f51d44a1e56f2a73d82f1e7304bb14d2b8e39a05708877210de884') {
        throw 'AMD GPU Services archive checksum mismatch'
    }
    Expand-Archive -Path $zipPath -DestinationPath "." -Force
}

function DownloadConpty {
    # TODO: Switch back to the stable channel once Microsoft finally decides to publish v1.26
    $url = "https://github.com/microsoft/terminal/releases/download/v1.25.1912.0/Microsoft.Windows.Console.ConPTY.1.25.260710002-preview.nupkg"
    $zipPath = ".\Microsoft.Windows.Console.ConPTY.1.25.260710002-preview.zip"
    Invoke-WebRequest -Uri $url -OutFile $zipPath
    if ((Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash -ne '05fe9b571ea4fb198f5012405cb39a132cf23eee50feaa496524c149b2502692') {
        throw 'ConPTY archive checksum mismatch'
    }
    Expand-Archive -Path $zipPath -DestinationPath ".\conpty" -Force
}

function CollectFiles {
    Move-Item -Path "$innoDir\zed_explorer_command_injector.appx" -Destination "$innoDir\appx\zed_explorer_command_injector.appx" -Force
    Move-Item -Path "$innoDir\zed_explorer_command_injector.dll" -Destination "$innoDir\appx\zed_explorer_command_injector.dll" -Force
    Move-Item -Path "$innoDir\cli.exe" -Destination "$innoDir\bin\wu-plus.exe" -Force
    Move-Item -Path "$innoDir\zed.sh" -Destination "$innoDir\bin\wu-plus" -Force
    Move-Item -Path "$innoDir\auto_update_helper.exe" -Destination "$innoDir\tools\auto_update_helper.exe" -Force
    if($Architecture -eq "aarch64") {
        New-Item -Type Directory -Path "$innoDir\arm64" -Force
        Move-Item -Path ".\conpty\build\native\runtimes\arm64\OpenConsole.exe" -Destination "$innoDir\arm64\OpenConsole.exe" -Force
        Move-Item -Path ".\conpty\runtimes\win-arm64\native\conpty.dll" -Destination "$innoDir\conpty.dll" -Force
    }
    else {
        New-Item -Type Directory -Path "$innoDir\x64" -Force
        New-Item -Type Directory -Path "$innoDir\arm64" -Force
        Move-Item -Path ".\AGS_SDK-6.3.0\ags_lib\lib\amd_ags_x64.dll" -Destination "$innoDir\amd_ags_x64.dll" -Force
        Move-Item -Path ".\conpty\build\native\runtimes\x64\OpenConsole.exe" -Destination "$innoDir\x64\OpenConsole.exe" -Force
        Move-Item -Path ".\conpty\build\native\runtimes\arm64\OpenConsole.exe" -Destination "$innoDir\arm64\OpenConsole.exe" -Force
        Move-Item -Path ".\conpty\runtimes\win-x64\native\conpty.dll" -Destination "$innoDir\conpty.dll" -Force
    }
}

function BuildInstaller {
    $issFilePath = "$innoDir\zed.iss"
    [xml]$appxManifest = Get-Content -LiteralPath "$innoDir\make_appx\AppxManifest.xml" -Raw
    $appxIdentity = $appxManifest.Package.Identity
    $appxName = $appxIdentity.GetAttribute('Name').Replace("'", "''")
    $appxPublisher = $appxIdentity.GetAttribute('Publisher').Replace("'", "''")
    $appxRemoval = "Get-AppxPackage -Name '$appxName' | Where-Object Publisher -eq '$appxPublisher' | Remove-AppxPackage -ErrorAction Stop"
    # Keep the publisher's distinguished name intact across Inno Setup and Windows command-line quoting.
    $appxRemovalCommand = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($appxRemoval))
    $stableAppId = "{{1DCFCB93-8D27-4132-83F4-678BEDDA3DC6}"
    switch ($channel) {
        "stable" {
            $appId = $stableAppId
            $appIconName = "app-icon"
            $appName = "Wu Plus"
            $appDisplayName = "Wu Plus"
            $appSetupName = "Wu-Plus-$Architecture"
            # Must match `app_identifier()` in crates/release_channel/src/lib.rs plus the "-Instance-Mutex" suffix
            # used by crates/wu/src/wu/windows_only_instance.rs.
            $appMutex = "Wu-Plus-Editor-Stable-Instance-Mutex"
            $appExeName = "Wu"
            $regValueName = "WuPlus"
            $appUserId = "Chenqinru.WuPlus"
            $appShellNameShort = "W&u Plus"
            $appProtocol = "wu-plus"
        }
        "dev" {
            $appId = "{{925F3B18-9BBD-40D3-A290-445A82B499A4}"
            $appIconName = "app-icon-dev"
            $appName = "Wu Plus Dev"
            $appDisplayName = "Wu Plus Dev"
            $appSetupName = "Wu-Plus-$Architecture"
            $appMutex = "Wu-Plus-Editor-Dev-Instance-Mutex"
            $appExeName = "Wu"
            $regValueName = "WuPlusDev"
            $appUserId = "Chenqinru.WuPlus.Dev"
            $appShellNameShort = "W&u Plus Dev"
            $appProtocol = "wu-plus-dev"
        }
        default {
            Write-Error "can't bundle installer for $channel."
            exit 1
        }
    }

    # Windows runner 2022 default has iscc in PATH, https://github.com/actions/runner-images/blob/main/images/windows/Windows2022-Readme.md
    $innoSetupPath = "C:\Program Files (x86)\Inno Setup 6\ISCC.exe"

    $definitions = @{
        "AppId"          = $appId
        "StableAppId"    = $stableAppId
        "AppIconName"    = $appIconName
        "OutputDir"      = "$workspace\target"
        "AppSetupName"   = $appSetupName
        "AppName"        = $appName
        "AppDisplayName" = $appDisplayName
        "RegValueName"   = $regValueName
        "AppMutex"       = $appMutex
        "AppExeName"     = $appExeName
        "AppProtocol"    = $appProtocol
        "ResourcesDir"   = "$innoDir"
        "ShellNameShort" = $appShellNameShort
        "AppUserId"      = $appUserId
        "AppxRemovalCommand" = $appxRemovalCommand
        "Version"        = "$env:RELEASE_VERSION"
        "SourceDir"      = "$workspace"
    }

    $defs = @()
    foreach ($key in $definitions.Keys) {
        $defs += "/d$key=`"$($definitions[$key])`""
    }

    $innoArgs = @($issFilePath) + $defs

    Write-Host "Running Inno Setup: $innoSetupPath $innoArgs"
    $process = Start-Process -FilePath $innoSetupPath -ArgumentList $innoArgs -NoNewWindow -Wait -PassThru

    if ($process.ExitCode -eq 0) {
        Write-Host "Inno Setup successfully compiled the installer"
        if ($env:GITHUB_ENV) {
            Write-Output "SETUP_PATH=target/$appSetupName.exe" >> $env:GITHUB_ENV
        }
        $script:buildSuccess = $true
    }
    else {
        Write-Host "Inno Setup failed: $($process.ExitCode)"
        $script:buildSuccess = $false
    }
}

Push-Location $workspace
PrepareForBundle
GenerateLicenses
BundleSubversion
BuildWuAndItsFriends
if (-not $AppOnly) {
    BuildRemoteServer
}
MakeAppx
DownloadAMDGpuServices
DownloadConpty
CollectFiles
BuildInstaller
Pop-Location

if ($buildSuccess) {
    Write-Output "Build successful"
    if ($Install) {
        Write-Output "Installing Wu..."
        Start-Process -FilePath "$workspace/target/Wu-Plus-$Architecture.exe"
    }
    exit 0
}
else {
    Write-Output "Build failed"
    exit 1
}
