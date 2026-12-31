param(
    # A separate directory inside this ToB workspace may be used for testing.
    [string]$InstallDirectory = ''
)

$ErrorActionPreference = 'Stop'
$root = (Get-Item -LiteralPath (Split-Path -Parent $PSScriptRoot)).FullName
$bins = @('lizi-learn.exe', 'lizi-learn-worker.exe')
$comparison = [StringComparison]::OrdinalIgnoreCase
$stage = $null
$keepStage = $false
$lock = $null
$lockPath = $null
$installed = $false

# One-time dependency preparation for a new checkout:
# cargo fetch --locked
# The actual learning build and subsequent builds use the locked offline graph.

function Assert-PlainPath {
    param([string]$Path, [switch]$Directory)
    $item = Get-Item -LiteralPath $Path -Force
    if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Reparse points are refused: $Path"
    }
    if ($item.PSIsContainer -ne $Directory.IsPresent) {
        throw "Unexpected path type: $Path"
    }
    return $item
}

function Assert-PlainAncestors {
    param([string]$Path)
    $current = [IO.Path]::GetFullPath($Path)
    while ($current) {
        [void](Assert-PlainPath -Path $current -Directory)
        $parent = [IO.Path]::GetDirectoryName($current)
        if (!$parent -or $parent -eq $current) { break }
        $current = $parent
    }
}

function Get-InstallDirectory {
    param([string]$Path)
    $resolved = [IO.Path]::GetFullPath($Path)
    $prefix = $root.TrimEnd('\') + '\'
    if (!$resolved.StartsWith($prefix, $comparison)) {
        throw 'The learning installation must be inside the ToB workspace.'
    }
    Assert-PlainAncestors $root
    $current = $root
    foreach ($part in $resolved.Substring($prefix.Length).Split('\')) {
        if (!$part) { continue }
        $current = Join-Path $current $part
        if (!(Get-Item -LiteralPath $current -Force -ErrorAction SilentlyContinue)) {
            [void](New-Item -ItemType Directory -Path $current)
        }
        [void](Assert-PlainPath -Path $current -Directory)
    }
    return $resolved
}

if (!('LiziLearningInstall.LinkCounter' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

namespace LiziLearningInstall {
    public static class LinkCounter {
        [StructLayout(LayoutKind.Sequential)]
        private struct FileInformation {
            public uint Attributes;
            public System.Runtime.InteropServices.ComTypes.FILETIME Creation, Access, Write;
            public uint VolumeSerial, SizeHigh, SizeLow, NumberOfLinks, IndexHigh, IndexLow;
        }

        [DllImport("kernel32.dll", SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        private static extern bool GetFileInformationByHandle(
            SafeFileHandle handle, out FileInformation information);

        public static uint Count(string path) {
            using (FileStream file = File.Open(path, FileMode.Open, FileAccess.Read,
                       FileShare.Read | FileShare.Delete)) {
                FileInformation information;
                if (!GetFileInformationByHandle(file.SafeFileHandle, out information)) {
                    throw new Win32Exception(Marshal.GetLastWin32Error());
                }
                return information.NumberOfLinks;
            }
        }
    }
}
'@
}

function Get-BinaryHash {
    param([string]$Path, [switch]$SingleLink)
    [void](Assert-PlainPath -Path $Path)
    if ($SingleLink -and [LiziLearningInstall.LinkCounter]::Count($Path) -ne 1) {
        throw "Learning binary is not an independent single-link file: $Path"
    }
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash
}

Push-Location -LiteralPath $root
try {
    if (!$InstallDirectory) {
        $InstallDirectory = Join-Path $root 'dist\learning'
    }
    $install = Get-InstallDirectory $InstallDirectory

    # Refuse accidental use of the ToC/shared Cargo target. Read Cargo's
    # effective target directory and use the verified ToB directory.
    $metadataOutput = cargo metadata --format-version 1 --no-deps --locked --offline
    if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed' }
    $metadata = ($metadataOutput -join [Environment]::NewLine) | ConvertFrom-Json
    $targetRoot = [IO.Path]::GetFullPath($metadata.target_directory)
    $workspacePrefix = $root.TrimEnd('\') + '\'
    if (!$targetRoot.StartsWith($workspacePrefix, $comparison) -and
        !$targetRoot.Equals('D:\.lizi-cargo-tob', $comparison)) {
        throw "Cargo target must belong exclusively to ToB: $targetRoot"
    }

    $buildOutput = cargo build --locked --offline --release -p lizi-learning --bins --message-format=json-render-diagnostics
    if ($LASTEXITCODE -ne 0) {
        throw 'Learning release build failed. If dependencies are missing, run cargo fetch --locked first.'
    }
    $executables = @{}
    foreach ($line in $buildOutput) {
        $message = $line | ConvertFrom-Json
        if ($message.reason -eq 'compiler-artifact' -and $message.executable -and
            $message.target.kind -contains 'bin') {
            $name = $message.target.name + '.exe'
            if ($name -in $bins) {
                $executables[$name] = [IO.Path]::GetFullPath($message.executable)
            }
        }
    }
    $release = Join-Path $targetRoot 'release'
    Assert-PlainAncestors $release
    foreach ($name in $bins) {
        if (!$executables[$name] -or
            !$executables[$name].Equals((Join-Path $release $name), $comparison)) {
            throw "Cargo did not return the expected release artifact: $name"
        }
    }

    Assert-PlainAncestors $install
    $lockPath = Join-Path $install '.learning-install.lock'
    if (Get-Item -LiteralPath $lockPath -Force -ErrorAction SilentlyContinue) {
        [void](Assert-PlainPath $lockPath)
        if ([LiziLearningInstall.LinkCounter]::Count($lockPath) -ne 1) {
            throw 'Installation lock is not an independent file.'
        }
    }
    $lock = [IO.File]::Open($lockPath, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
    $running = Get-Process -Name lizi-learn,lizi-learn-worker -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and (Split-Path -Parent $_.Path).Equals($install, $comparison) }
    if ($running) { throw 'Stop the learning executable and worker in this installation before replacing them.' }

    $stage = Join-Path $install ('.stage-learning-' + [Guid]::NewGuid().ToString('N'))
    [void](New-Item -ItemType Directory -Path $stage)
    Assert-PlainAncestors $stage
    $hashes = @{}
    $oldHashes = @{}
    foreach ($name in $bins) {
        $source = $executables[$name]
        $staged = Join-Path $stage $name
        $hash = Get-BinaryHash $source
        Copy-Item -LiteralPath $source -Destination $staged
        if ((Get-BinaryHash $staged -SingleLink) -ne $hash -or (Get-BinaryHash $source) -ne $hash) {
            throw "Binary changed during staging: $name"
        }
        $hashes[$name] = $hash
        $destination = Join-Path $install $name
        if (Get-Item -LiteralPath $destination -Force -ErrorAction SilentlyContinue) {
            $oldHashes[$name] = Get-BinaryHash $destination -SingleLink
        }
    }

    try {
        foreach ($name in $bins) {
            Assert-PlainAncestors $stage
            $destination = Join-Path $install $name
            $staged = Join-Path $stage $name
            if ((Get-BinaryHash $staged -SingleLink) -ne $hashes[$name]) {
                throw "Staged binary changed: $name"
            }
            if ($oldHashes.ContainsKey($name)) {
                if ((Get-BinaryHash $destination -SingleLink) -ne $oldHashes[$name]) {
                    throw "Existing binary changed before replacement: $name"
                }
                [IO.File]::Replace($staged, $destination, (Join-Path $stage "$name.backup"))
            } else {
                [IO.File]::Move($staged, $destination)
            }
        }
        foreach ($name in $bins) {
            if ((Get-BinaryHash (Join-Path $install $name) -SingleLink) -ne $hashes[$name]) {
                throw "Installation hash mismatch: $name"
            }
        }
    } catch {
        $installError = $_
        try {
            Assert-PlainAncestors $stage
            foreach ($name in $bins) {
                $destination = Join-Path $install $name
                $backup = Join-Path $stage "$name.backup"
                $destinationExists = Get-Item -LiteralPath $destination -Force -ErrorAction SilentlyContinue
                if ($oldHashes.ContainsKey($name)) {
                    if (Get-Item -LiteralPath $backup -Force -ErrorAction SilentlyContinue) {
                        if ((Get-BinaryHash $backup -SingleLink) -ne $oldHashes[$name]) {
                            throw "Rollback backup changed: $name"
                        }
                        if ($destinationExists) {
                            $currentHash = Get-BinaryHash $destination -SingleLink
                            if ($currentHash -ne $hashes[$name] -and $currentHash -ne $oldHashes[$name]) {
                                throw "Installation changed during rollback: $name"
                            }
                            [IO.File]::Replace($backup, $destination, (Join-Path $stage "$name.failed"))
                        } else {
                            [IO.File]::Move($backup, $destination)
                        }
                    }
                    if ((Get-BinaryHash $destination -SingleLink) -ne $oldHashes[$name]) {
                        throw "Rollback did not restore the previous binary: $name"
                    }
                } elseif ($destinationExists) {
                    if ((Get-BinaryHash $destination -SingleLink) -ne $hashes[$name]) {
                        throw "Unexpected file created during installation: $name"
                    }
                    Remove-Item -LiteralPath $destination
                }
            }
        } catch {
            $keepStage = $true
            throw "Learning installation rollback could not finish. Backups retained in $stage. $_"
        }
        throw $installError
    }
    foreach ($name in $bins) {
        Write-Host "$name SHA256 $($hashes[$name])"
    }
    $installed = $true
    Write-Host "Verified learning installation: $install"
} finally {
    try {
        if (!$keepStage -and $stage -and (Test-Path -LiteralPath $stage)) {
            try {
                Assert-PlainAncestors $stage
                if (!(Split-Path -Parent $stage).Equals($install, $comparison) -or
                    (Split-Path -Leaf $stage) -notmatch '^\.stage-learning-[a-f0-9]{32}$') {
                    throw 'Invalid learning staging location.'
                }
                # Delete only files this script created. Never recursively
                # remove an installation directory or an unexpected file.
                foreach ($name in $bins) {
                    foreach ($suffix in @('', '.backup', '.failed')) {
                        $path = Join-Path $stage ($name + $suffix)
                        if (Get-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue) {
                            [void](Assert-PlainPath $path)
                            Remove-Item -LiteralPath $path
                        }
                    }
                }
                if (!(Get-ChildItem -LiteralPath $stage -Force)) {
                    Remove-Item -LiteralPath $stage
                }
            } catch {
                if (!$installed) { throw }
                Write-Warning "Verified installation kept, but staging cleanup failed at $stage. $_"
            }
        }
    } finally {
        if ($lock) {
            $lock.Dispose()
            try {
                Assert-PlainAncestors $install
                $lockFile = Assert-PlainPath $lockPath
                if ($lockFile.Length -eq 0 -and [LiziLearningInstall.LinkCounter]::Count($lockPath) -eq 1) {
                    Remove-Item -LiteralPath $lockPath
                }
            } catch {
                # A concurrent installer may already own the empty lock.
                Write-Verbose 'Learning installation lock retained.'
            }
        }
        Pop-Location
    }
}
