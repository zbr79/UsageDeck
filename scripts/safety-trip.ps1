<#
.SYNOPSIS
  The whole trip through UsageDeck's backups on a real Windows, with the real installers:
  2.16.13 -> this version -> a trial 3.0.0 that ruins the data -> back to this version.

.DESCRIPTION
  Runs in CI only (job "safety-trip" in .github/workflows/ci.yml). It installs and uninstalls
  UsageDeck, overwrites its data and its saved API keys, and answers the app's question with Yes,
  so it refuses to run anywhere but on a throwaway GitHub runner without a UsageDeck on it.

  All accounts and keys are made up. Every provider is switched off in the test settings, so the
  app never sends the fake keys anywhere and nothing but the test changes the data.

  Every wait has a limit, and a failure names the step and what was expected. On a failure the
  app's log, the state of the folders and a screenshot are written to -OutputDir.
#>
[CmdletBinding()]
param(
    # UsageDeck-Setup.exe of the version under test.
    [Parameter(Mandatory)] [string]$NewSetup,
    # UsageDeck-Setup.exe built from the same code with its version overridden.
    [Parameter(Mandatory)] [string]$TrialSetup,
    [string]$TrialVersion = '3.0.0',
    # Where to leave the evidence when something fails.
    [Parameter(Mandatory)] [string]$OutputDir
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

if ($env:GITHUB_ACTIONS -ne 'true') {
    throw 'safety-trip.ps1 overwrites the UsageDeck data and API keys of whoever runs it. It only runs on a GitHub Actions runner.'
}

# The last version without backups. Pinned by hash, so the test cannot run another file.
$OldVersion = '2.16.13'
$OldSetupUrl = "https://github.com/zbr79/UsageDeck/releases/download/v$OldVersion/UsageDeck-Setup.exe"
$OldSetupSha256 = '694e927b2e8fe67823aa3c88546e4cb560acdc31597395bb33a8182c3f012dd1'

$Data = Join-Path $env:APPDATA 'com.usagedeck.app'
$LocalData = Join-Path $env:LOCALAPPDATA 'com.usagedeck.app'
$LogFile = Join-Path $LocalData 'logs\usagedeck.log'
$BackupRoot = Join-Path $env:LOCALAPPDATA 'UsageDeck Backups'
$InstallDir = Join-Path $env:LOCALAPPDATA 'UsageDeck'
$Exe = Join-Path $InstallDir 'usagedeck.exe'
$UninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\UsageDeck'

# The version under test is the one in Cargo.toml: the only line there that starts with "version".
$cargoToml = Get-Content -LiteralPath (Join-Path $PSScriptRoot '../Cargo.toml') -Raw
if ($cargoToml -notmatch '(?m)^version = "(\d+\.\d+\.\d+)"') { throw 'could not read the version from Cargo.toml' }
$NewVersion = $Matches[1]
if ([version]$TrialVersion -le [version]$NewVersion) {
    throw "the trial version $TrialVersion has to be newer than $NewVersion; raise TRIAL_VERSION in ci.yml"
}

$NewSetup = (Resolve-Path -LiteralPath $NewSetup).Path
$TrialSetup = (Resolve-Path -LiteralPath $TrialSetup).Path
$null = New-Item -ItemType Directory -Force -Path $OutputDir
$OutputDir = (Resolve-Path -LiteralPath $OutputDir).Path
$Work = Join-Path $OutputDir 'work'
$null = New-Item -ItemType Directory -Force -Path $Work

# Never put back by a restore, by design: the version that really ran last, and the choice to stay
# on this version.
$NeverRestored = @('last-version.txt', 'update-hold.json')

# Left out only where the app has been running on the data in the meantime:
#   usage-cache.json        last known numbers, written again whenever a provider is polled
#   claude-logs-index.json  how far the Claude Code logs were read, written again by the scanner
#   spend-buckets.json      belongs to that index; compared by JSON value instead (see below)
#   model-prices.json       the public price list, fetched again about once a day
#   settings-window.json, window-pos.json   window positions, written when a window moves or closes
# The restores from the command line are compared without this list, because then nothing runs.
$WrittenWhileRunning = @(
    'usage-cache.json', 'claude-logs-index.json', 'spend-buckets.json', 'model-prices.json',
    'settings-window.json', 'window-pos.json'
)

$Alice = 'alice.tester@example.com'
$Bob = 'bob.builder@example.org'
$Cursor = 'cursor:api-key'
$KeyUsers = @($Alice, $Bob, $Cursor)

# ---- Windows calls ------------------------------------------------------------------------------

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

// Credential Manager entries exactly as the app's credential library writes them (keyring 3,
// windows-native): generic, target "<user>.UsageDeck", the key as UTF-16LE without a terminator.
public static class TripCredential
{
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct CREDENTIAL
    {
        public uint Flags;
        public uint Type;
        public string TargetName;
        public string Comment;
        public System.Runtime.InteropServices.ComTypes.FILETIME LastWritten;
        public uint CredentialBlobSize;
        public IntPtr CredentialBlob;
        public uint Persist;
        public uint AttributeCount;
        public IntPtr Attributes;
        public string TargetAlias;
        public string UserName;
    }

    private const uint Generic = 1;
    private const uint PersistEnterprise = 3;
    private const int NotFound = 1168;

    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true, EntryPoint = "CredWriteW")]
    private static extern bool CredWrite(ref CREDENTIAL credential, uint flags);

    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true, EntryPoint = "CredReadW")]
    private static extern bool CredRead(string target, uint type, uint flags, out IntPtr credential);

    [DllImport("advapi32.dll")]
    private static extern void CredFree(IntPtr buffer);

    private static string Target(string user) { return user + ".UsageDeck"; }

    public static void Write(string user, string key)
    {
        byte[] blob = Encoding.Unicode.GetBytes(key);
        IntPtr memory = Marshal.AllocHGlobal(blob.Length);
        try
        {
            Marshal.Copy(blob, 0, memory, blob.Length);
            var credential = new CREDENTIAL
            {
                Type = Generic,
                TargetName = Target(user),
                Comment = "keyring v3.6.3",
                CredentialBlobSize = (uint)blob.Length,
                CredentialBlob = memory,
                Persist = PersistEnterprise,
                TargetAlias = "",
                UserName = user,
            };
            if (!CredWrite(ref credential, 0))
                throw new Win32Exception(Marshal.GetLastWin32Error(), "CredWriteW failed for " + Target(user));
        }
        finally { Marshal.FreeHGlobal(memory); }
    }

    // The saved key, or null when there is none.
    public static string Read(string user)
    {
        IntPtr memory;
        if (!CredRead(Target(user), Generic, 0, out memory))
        {
            int error = Marshal.GetLastWin32Error();
            if (error == NotFound) return null;
            throw new Win32Exception(error, "CredReadW failed for " + Target(user));
        }
        try
        {
            var credential = Marshal.PtrToStructure<CREDENTIAL>(memory);
            var blob = new byte[credential.CredentialBlobSize];
            if (blob.Length > 0) Marshal.Copy(credential.CredentialBlob, blob, 0, blob.Length);
            return Encoding.Unicode.GetString(blob);
        }
        finally { CredFree(memory); }
    }
}

public static class TripDialog
{
    private delegate bool EnumProc(IntPtr window, IntPtr param);

    [DllImport("user32.dll")] private static extern bool EnumWindows(EnumProc callback, IntPtr param);
    [DllImport("user32.dll")] private static extern bool EnumChildWindows(IntPtr parent, EnumProc callback, IntPtr param);
    [DllImport("user32.dll")] private static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] private static extern bool IsWindow(IntPtr window);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
    [DllImport("user32.dll")] private static extern IntPtr GetDlgItem(IntPtr dialog, int id);
    [DllImport("user32.dll")] private static extern bool SetForegroundWindow(IntPtr window);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, EntryPoint = "GetClassNameW")]
    private static extern int GetClassName(IntPtr window, StringBuilder text, int length);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, EntryPoint = "PostMessageW")]
    private static extern bool PostMessage(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, EntryPoint = "SendMessageTimeoutW")]
    private static extern IntPtr SendMessageTimeout(IntPtr window, uint message, IntPtr wParam, StringBuilder lParam,
        uint flags, uint milliseconds, out IntPtr result);

    private const uint WM_GETTEXT = 0x000D;
    private const uint WM_COMMAND = 0x0111;
    private const uint BM_CLICK = 0x00F5;
    private const uint SMTO_ABORTIFHUNG = 0x0002;
    private const int IDYES = 6;

    private static string ClassOf(IntPtr window)
    {
        var text = new StringBuilder(256);
        GetClassName(window, text, text.Capacity);
        return text.ToString();
    }

    private static string TextOf(IntPtr window)
    {
        var text = new StringBuilder(4096);
        IntPtr ignored;
        SendMessageTimeout(window, WM_GETTEXT, (IntPtr)text.Capacity, text, SMTO_ABORTIFHUNG, 2000, out ignored);
        return text.ToString();
    }

    // A visible message box of this process with this title, or zero.
    public static IntPtr Find(int processId, string title)
    {
        IntPtr found = IntPtr.Zero;
        EnumWindows((window, _) =>
        {
            uint owner;
            GetWindowThreadProcessId(window, out owner);
            if (owner != (uint)processId || !IsWindowVisible(window)) return true;
            if (ClassOf(window) != "#32770" || TextOf(window) != title) return true;
            found = window;
            return false;
        }, IntPtr.Zero);
        return found;
    }

    // Everything the message box says.
    public static string Message(IntPtr dialog)
    {
        var parts = new List<string>();
        EnumChildWindows(dialog, (child, _) =>
        {
            string text = ClassOf(child) == "Static" ? TextOf(child) : "";
            if (text.Length > 0) parts.Add(text);
            return true;
        }, IntPtr.Zero);
        return string.Join("\n", parts);
    }

    public static bool HasYes(IntPtr dialog) { return GetDlgItem(dialog, IDYES) != IntPtr.Zero; }

    public static bool IsOpen(IntPtr dialog) { return IsWindow(dialog); }

    // Like a mouse click on the Yes button.
    public static void ClickYes(IntPtr dialog)
    {
        SetForegroundWindow(dialog);
        PostMessage(GetDlgItem(dialog, IDYES), BM_CLICK, IntPtr.Zero, IntPtr.Zero);
    }

    // What the button itself sends to the message box, for when the click got lost.
    public static void SendYes(IntPtr dialog)
    {
        PostMessage(dialog, WM_COMMAND, (IntPtr)IDYES, GetDlgItem(dialog, IDYES));
    }
}
'@

# ---- Reporting ----------------------------------------------------------------------------------

$script:StepNumber = 0
$script:StepName = 'start'

function Start-Step([string]$Name) {
    $script:StepNumber++
    $script:StepName = "step $($script:StepNumber) ($Name)"
    Write-Host ''
    Write-Host "== $($script:StepNumber). $Name"
}

function Write-Ok([string]$Message) { Write-Host "   ok: $Message" }

function Stop-Trip([string]$Message) { throw "$($script:StepName): $Message" }

function Assert-That([bool]$Condition, [string]$Message) {
    if (-not $Condition) { Stop-Trip $Message }
}

# Try until the block returns something, and return that. An error in the block counts as "not yet":
# a file may be busy for a moment while the app or a virus scanner has it open.
function Wait-For([string]$What, [int]$Seconds, [scriptblock]$Block) {
    $giveUp = [DateTime]::UtcNow.AddSeconds($Seconds)
    $lastError = ''
    do {
        try {
            $answer = & $Block
            if ($answer) { return $answer }
            $lastError = ''
        } catch {
            $lastError = " Last error: $($_.Exception.Message)"
        }
        Start-Sleep -Milliseconds 250
    } while ([DateTime]::UtcNow -lt $giveUp)
    Stop-Trip "waited $Seconds s for this, and it did not happen: $What.$lastError"
}

# ---- Files --------------------------------------------------------------------------------------

function Read-FileBytes([string]$Path) {
    # Share everything: the app may have the file open.
    $share = [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete
    $stream = [IO.File]::Open($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, $share)
    try {
        $memory = [IO.MemoryStream]::new()
        $stream.CopyTo($memory)
        return , $memory.ToArray()
    } finally {
        $stream.Dispose()
    }
}

function Read-FileText([string]$Path) {
    return [Text.Encoding]::UTF8.GetString((Read-FileBytes $Path))
}

function Write-FileText([string]$Path, [string]$Text) {
    $null = New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Path)
    [IO.File]::WriteAllText($Path, $Text, [Text.UTF8Encoding]::new($false))
}

function Get-FileSha256([string]$Path) {
    $hash = [Security.Cryptography.SHA256]::HashData([byte[]](Read-FileBytes $Path))
    return [Convert]::ToHexString($hash).ToLowerInvariant()
}

# Relative path (with /) -> SHA-256 of every file below a folder.
function Get-FileHashes([string]$Folder) {
    $hashes = [ordered]@{}
    if (Test-Path -LiteralPath $Folder) {
        $files = @(Get-ChildItem -LiteralPath $Folder -Recurse -File -Force | Sort-Object FullName)
        foreach ($file in $files) {
            $path = [IO.Path]::GetRelativePath($Folder, $file.FullName).Replace('\', '/')
            # Half-written files of an app that was stopped are no data, and never backed up.
            if ($path -like '*.tmp') { continue }
            $hashes[$path] = Get-FileSha256 $file.FullName
        }
    }
    return $hashes
}

# One line for every file that is missing, extra or different.
function Get-FileDifferences($Expected, $Actual, [string[]]$Ignore = @()) {
    $lines = @()
    foreach ($path in $Expected.Keys) {
        if ($path -in $Ignore) { continue }
        if (-not $Actual.Contains($path)) { $lines += "$path is missing" }
        elseif ($Actual[$path] -ne $Expected[$path]) { $lines += "$path is different" }
    }
    foreach ($path in $Actual.Keys) {
        if ($path -notin $Ignore -and -not $Expected.Contains($path)) {
            $lines += "$path should not be there"
        }
    }
    return $lines
}

# ---- Data and keys together ---------------------------------------------------------------------

function Get-SavedKeys {
    $keys = @{}
    foreach ($user in $KeyUsers) { $keys[$user] = [TripCredential]::Read($user) }
    return $keys
}

# Never says what a key is, only whose.
function Get-KeyDifferences($Expected, $Actual) {
    $lines = @()
    foreach ($user in $KeyUsers) {
        if ($null -eq $Actual[$user] -and $null -ne $Expected[$user]) { $lines += "the key of $user is missing" }
        elseif ($Actual[$user] -cne $Expected[$user]) { $lines += "the key of $user is a different one" }
    }
    return $lines
}

# The data folder and the keys as they are now, with a copy of the files to look at later.
function Save-State([string]$Name) {
    $copy = Join-Path $Work $Name
    $null = New-Item -ItemType Directory -Force -Path $copy
    Get-ChildItem -LiteralPath $Data -Force | Copy-Item -Destination $copy -Recurse -Force
    return @{ Name = $Name; Copy = $copy; Files = Get-FileHashes $Data; Keys = Get-SavedKeys }
}

# How the data and keys differ from a saved state. -AppRan: the app has been running on them since,
# so its own bookkeeping files are not compared byte by byte.
function Get-StateDifferences($State, [switch]$AppRan) {
    $ignore = $NeverRestored
    if ($AppRan) { $ignore += $WrittenWhileRunning }
    $lines = @(Get-FileDifferences $State.Files (Get-FileHashes $Data) $ignore)
    $lines += @(Get-KeyDifferences $State.Keys (Get-SavedKeys))
    if ($AppRan) {
        # Money spent, so it matters; but the scanner may write the same rows again.
        $file = 'spend-buckets.json'
        $want = [Text.Json.Nodes.JsonNode]::Parse((Read-FileText (Join-Path $State.Copy $file)))
        $have = [Text.Json.Nodes.JsonNode]::Parse((Read-FileText (Join-Path $Data $file)))
        if (-not [Text.Json.Nodes.JsonNode]::DeepEquals($want, $have)) { $lines += "$file has other values" }
    }
    return $lines
}

function Assert-State($State, [string]$When, [switch]$AppRan) {
    $differences = @(Get-StateDifferences $State -AppRan:$AppRan)
    Assert-That ($differences.Count -eq 0) ("$When, the data and keys should equal the state " +
        "'$($State.Name)', but: " + ($differences -join '; '))
}

# ---- Backups ------------------------------------------------------------------------------------

# Every finished backup, newest first, as its manifest describes it.
function Get-Backups {
    $backups = @()
    if (Test-Path -LiteralPath $BackupRoot) {
        foreach ($folder in Get-ChildItem -LiteralPath $BackupRoot -Directory -Force) {
            if ($folder.Name.StartsWith('.')) { continue }
            $manifest = Read-FileText (Join-Path $folder.FullName 'manifest.json') | ConvertFrom-Json
            $backups += [pscustomobject]@{
                Id             = $folder.Name
                Path           = $folder.FullName
                Created        = $manifest.created
                Trigger        = $manifest.trigger
                DataVersion    = $manifest.dataVersion
                Files          = @($manifest.files)
                Keys           = $manifest.keys
                KeysUnreadable = $manifest.keysUnreadable
            }
        }
    }
    return @($backups | Sort-Object Created, Id -Descending)
}

function Show-Backups {
    foreach ($b in @(Get-Backups)) {
        Write-Host "   backup $($b.Id): $($b.Trigger), data of $($b.DataVersion), $($b.Files.Count) files, $($b.Keys) keys"
    }
}

# A backup is intact, holds exactly these files, and all keys, sealed.
function Assert-Backup($Backup, $Expected) {
    $id = $Backup.Id
    $onDisk = Get-FileHashes (Join-Path $Backup.Path 'data')
    $promised = [ordered]@{}
    foreach ($file in $Backup.Files) {
        $promised[$file.path] = $file.sha256.ToLowerInvariant()
        $real = Get-Item -LiteralPath (Join-Path $Backup.Path "data/$($file.path)") -Force -ErrorAction SilentlyContinue
        Assert-That ($null -ne $real -and $real.Length -eq $file.size) `
            "backup ${id}: $($file.path) should be there with the $($file.size) bytes its manifest says"
    }
    $differences = @(Get-FileDifferences $promised $onDisk)
    Assert-That ($differences.Count -eq 0) ("backup ${id} should hold what its manifest says, but: " +
        ($differences -join '; '))

    $differences = @(Get-FileDifferences $Expected.Files $onDisk $NeverRestored)
    Assert-That ($differences.Count -eq 0) ("backup ${id} should be byte for byte the state " +
        "'$($Expected.Name)', but: " + ($differences -join '; '))

    Assert-That ($Backup.Keys -eq $KeyUsers.Count -and $Backup.KeysUnreadable -eq 0) `
        "backup ${id} should hold $($KeyUsers.Count) keys, but has $($Backup.Keys) ($($Backup.KeysUnreadable) unreadable)"
    Assert-That (Test-Path -LiteralPath (Join-Path $Backup.Path 'keys.dpapi')) `
        "backup ${id} should have its keys in keys.dpapi"
}

# No key in readable form anywhere in the backup folder, as UTF-8 or as UTF-16.
function Assert-NoReadableKeys([string[]]$Keys) {
    $latin1 = [Text.Encoding]::Latin1
    $needles = foreach ($key in $Keys) {
        $latin1.GetString([Text.Encoding]::UTF8.GetBytes($key))
        $latin1.GetString([Text.Encoding]::Unicode.GetBytes($key))
    }
    # Proof that this search finds things: the e-mail address is in there, readable.
    $control = $false
    $files = @(Get-ChildItem -LiteralPath $BackupRoot -Recurse -File -Force)
    foreach ($file in $files) {
        $text = $latin1.GetString([byte[]](Read-FileBytes $file.FullName))
        $control = $control -or $text.Contains($Alice, [StringComparison]::Ordinal)
        foreach ($needle in $needles) {
            Assert-That (-not $text.Contains($needle, [StringComparison]::Ordinal)) `
                "$($file.FullName) contains an API key in readable form; keys must only be in keys.dpapi, sealed"
        }
    }
    Assert-That $control "the search for readable keys should at least find $Alice in the backups; the search is broken"
    Write-Ok "no readable API key in the $($files.Count) files of the backup folder"
}

# ---- The app and its installers -----------------------------------------------------------------

function Get-AppProcesses { return @(Get-Process -Name 'usagedeck' -ErrorAction SilentlyContinue) }

function Stop-App {
    Get-AppProcesses | Stop-Process -Force -ErrorAction SilentlyContinue
    $null = Wait-For 'usagedeck.exe to be gone after stopping it' 15 { @(Get-AppProcesses).Count -eq 0 }
}

function Start-App {
    $process = Start-Process -FilePath $Exe -WorkingDirectory $InstallDir -PassThru
    $null = $process.Handle # keeps the exit code available
    return $process
}

function Get-InstalledVersion {
    if (-not (Test-Path $UninstallKey)) { return $null }
    return (Get-ItemProperty -Path $UninstallKey -Name DisplayVersion).DisplayVersion
}

function Invoke-Setup([string]$Setup, [string[]]$Arguments, [int]$Seconds = 120) {
    $shown = "$(Split-Path -Leaf $Setup) $($Arguments -join ' ')"
    $process = Start-Process -FilePath $Setup -ArgumentList $Arguments -PassThru
    $null = $process.Handle
    if (-not $process.WaitForExit($Seconds * 1000)) {
        Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
        Stop-Trip "'$shown' should finish by itself, but still ran after $Seconds s"
    }
    Assert-That ($process.ExitCode -eq 0) "'$shown' should exit with 0, but exited with $($process.ExitCode)"
}

function Assert-Installed([string]$Version) {
    $installed = Get-InstalledVersion
    Assert-That ($installed -eq $Version) "version $Version should be installed, but Windows lists '$installed'"
    Assert-That (Test-Path -LiteralPath $Exe) "$Exe should exist after installing $Version"
    Write-Ok "$Version is installed"
}

# Version that last ran on the data, as the app itself notes it on every start.
function Get-LastVersion { return (Read-FileText (Join-Path $Data 'last-version.txt')).Trim() }

# One of the app's command-line modes. The app has no console, so its output goes through files.
function Invoke-App([string[]]$Arguments, [int]$Seconds = 60) {
    $out = Join-Path $Work 'cli-out.txt'
    $err = Join-Path $Work 'cli-err.txt'
    $process = Start-Process -FilePath $Exe -ArgumentList $Arguments -PassThru `
        -RedirectStandardOutput $out -RedirectStandardError $err
    $null = $process.Handle
    if (-not $process.WaitForExit($Seconds * 1000)) {
        Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
        Stop-Trip "'usagedeck $($Arguments -join ' ')' should print and exit, but still ran after $Seconds s"
    }
    $result = [pscustomobject]@{
        Code  = $process.ExitCode
        Lines = @((Read-FileText $out) -split '\r?\n' | Where-Object { $_.Trim() -ne '' })
        Error = (Read-FileText $err).Trim()
    }
    Write-Host "   > usagedeck $($Arguments -join ' ')   (exit $($result.Code))"
    $result.Lines | ForEach-Object { Write-Host "     $_" }
    if ($result.Error) { Write-Host "     [stderr] $($result.Error)" }
    return $result
}

# Run a mode that prints one backup id, and return that backup.
function Invoke-AppForBackup([string[]]$Arguments) {
    $result = Invoke-App $Arguments
    $shown = "'usagedeck $($Arguments -join ' ')'"
    Assert-That ($result.Code -eq 0) "$shown should exit with 0, but exited with $($result.Code): $($result.Error)"
    $id = if ($result.Lines.Count -gt 0) { $result.Lines[-1].Trim() } else { '' }
    $backup = @(Get-Backups | Where-Object Id -EQ $id)
    Assert-That ($backup.Count -eq 1) "$shown should print the id of a backup, but '$id' is not one"
    return $backup[0]
}

function Get-LogText {
    if (-not (Test-Path -LiteralPath $LogFile)) { return '' }
    return Read-FileText $LogFile
}

function Get-AppCrashes {
    return @(Get-ChildItem -Path (Join-Path $LocalData 'logs\crash-*.txt') -ErrorAction SilentlyContinue)
}

# The app has started, noted its version, and made its backup first.
function Wait-ForFirstStart([string]$Version, [string]$DataVersion) {
    $null = Wait-For "UsageDeck $Version to run and note its version in last-version.txt" 60 {
        (Get-LastVersion) -eq $Version
    }
    # Stopped right away: were a newer release out, the app would start installing it after 5 s.
    Assert-That (@(Get-AppProcesses).Count -gt 0) "UsageDeck $Version should still be running after its start"
    Stop-App
    $made = @(Get-Backups | Where-Object { $_.DataVersion -eq $DataVersion -and $_.Trigger -in 'version-change', 'before-update' })
    Show-Backups
    Assert-That ($made.Count -eq 1) `
        "the first start of $Version should have made one backup of the data of $DataVersion, but there are $($made.Count)"
    Write-Ok "$Version made backup $($made[0].Id) on its first start"
    return $made[0]
}

# ---- Evidence for a failure ---------------------------------------------------------------------

function Save-Evidence {
    Write-Host ''
    Write-Host "--- processes: $(@(Get-Process -Name '*usagedeck*' -ErrorAction SilentlyContinue | ForEach-Object { "$($_.Name) ($($_.Id))" }) -join ', ')"
    Write-Host "--- installed: $(Get-InstalledVersion)"
    foreach ($folder in $Data, $BackupRoot) {
        Write-Host "--- $folder"
        Get-ChildItem -LiteralPath $folder -Recurse -File -Force -ErrorAction SilentlyContinue |
            Select-Object -First 80 |
            ForEach-Object { Write-Host "    $([IO.Path]::GetRelativePath($folder, $_.FullName)) ($($_.Length) bytes)" }
    }
    Write-Host "--- end of $LogFile"
    (Get-LogText) -split '\r?\n' | Select-Object -Last 60 | ForEach-Object { Write-Host "    $_" }
    foreach ($crash in Get-AppCrashes) {
        Write-Host "--- $($crash.Name)"
        Get-Content -LiteralPath $crash.FullName -TotalCount 25 | ForEach-Object { Write-Host "    $_" }
    }
    if (Test-Path -LiteralPath $LogFile) { Copy-Item -LiteralPath $LogFile -Destination $OutputDir -Force }

    Add-Type -AssemblyName System.Windows.Forms, System.Drawing
    $screen = [Windows.Forms.SystemInformation]::VirtualScreen
    $image = [Drawing.Bitmap]::new($screen.Width, $screen.Height)
    $canvas = [Drawing.Graphics]::FromImage($image)
    $canvas.CopyFromScreen($screen.Location, [Drawing.Point]::Empty, $screen.Size)
    $image.Save((Join-Path $OutputDir 'screen.png'))
    $canvas.Dispose()
    $image.Dispose()
}

# ---- The trip -----------------------------------------------------------------------------------

try {
    Start-Step 'Make sure this machine has no UsageDeck of its own'
    foreach ($place in $Data, $LocalData, $BackupRoot, $InstallDir, $UninstallKey) {
        Assert-That (-not (Test-Path $place)) `
            "$place already exists. This test deletes UsageDeck data, so it only runs where there is none."
    }
    foreach ($user in $KeyUsers) {
        Assert-That ($null -eq [TripCredential]::Read($user)) "there is already a saved key for $user"
    }
    Write-Ok 'nothing to lose here'

    # ---------------------------------------------------------------------------------------------
    Start-Step "Install and start the released $OldVersion"
    $oldSetup = Join-Path $Work "UsageDeck-Setup-$OldVersion.exe"
    Invoke-WebRequest -Uri $OldSetupUrl -OutFile $oldSetup -MaximumRetryCount 4 -RetryIntervalSec 5 -TimeoutSec 180
    $hash = Get-FileSha256 $oldSetup
    Assert-That ($hash -eq $OldSetupSha256) `
        "the $OldVersion installer should have SHA-256 $OldSetupSha256, but the download has $hash"
    Invoke-Setup $oldSetup @('/S')
    Assert-Installed $OldVersion
    $null = Start-App
    $null = Wait-For "UsageDeck $OldVersion to run and note its version in last-version.txt" 60 {
        (Get-LastVersion) -eq $OldVersion
    }
    # This version always updates itself, 5 s after its start at the earliest. It has to be gone by
    # then, or from the day a newer release is out this test would no longer start from it.
    Start-Sleep -Seconds 1
    Assert-That (@(Get-AppProcesses).Count -eq 1) "UsageDeck $OldVersion should be running, once"
    Stop-App
    Assert-Installed $OldVersion
    Assert-That (-not (Test-Path -LiteralPath $BackupRoot)) "$OldVersion should not make backups, but $BackupRoot exists"

    # ---------------------------------------------------------------------------------------------
    Start-Step 'Fill it with made-up accounts, settings, history and keys'
    $now = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    $minute = [long][math]::Floor($now / 60000)
    # Letters outside ASCII are typical for nicknames and must survive too.
    Write-FileText (Join-Path $Data 'settings.json') @"
{
  "opencodeEnabled": false,
  "cursorEnabled": false,
  "grokEnabled": false,
  "codexEnabled": false,
  "claudeEnabled": false,
  "antigravityEnabled": false,
  "deepseekPeakHourWarning": false,
  "hideInFullscreen": true,
  "showProviderNames": true,
  "fableShade": true,
  "themeMode": "dark",
  "panelTheme": "system",
  "appSkin": "default",
  "displayNames": {
    "$Alice": "Work $([char]0x2615)",
    "opencode:$Bob": "B$([char]0x00FC)ro"
  },
  "disabledAccounts": ["opencode:$Bob"],
  "providerOrder": ["claude", "opencode", "codex", "cursor", "antigravity", "grok"],
  "startAtLogin": false,
  "claudeHourlyTarget": 25,
  "snoozedUntil": {},
  "hiddenBars": { "opencode": ["monthly"] },
  "autoHideExhausted": true,
  "taskbarMeterStyle": "segmentedBar",
  "taskbarExhaustedStyle": "mutedDim",
  "systemMonitorEnabled": false,
  "unsubscribedAccounts": [],
  "subscriptionEndsAt": { "opencode:$Alice": "2027-06-30" }
}
"@
    Write-FileText (Join-Path $Data 'accounts.json') @"
[
  { "email": "$Alice" },
  { "email": "$Bob" }
]
"@
    Write-FileText (Join-Path $Data 'seen-accounts.json') @"
{
  "claude": [{ "id": "$Alice", "label": "$Alice" }],
  "codex": [{ "id": "$Bob", "label": "$Bob" }]
}
"@
    $history = foreach ($i in 40..1) {
        '{"t":' + ($now - $i * 300000) + ',"p":"claude","a":"3f9a1c2e","w":{"fiveHour":{"pct":' + (60 - $i) +
            '.5,"resetsAt":null},"weekly":{"pct":31.0,"resetsAt":null}}}'
    }
    Write-FileText (Join-Path $Data 'usage-history.jsonl') (($history -join "`n") + "`n")
    # An index without files, as on a PC without Claude Code logs: the scanner has nothing to add.
    Write-FileText (Join-Path $Data 'claude-logs-index.json') '{ "version": 2, "files": {}, "seen": "" }'
    Write-FileText (Join-Path $Data 'spend-buckets.json') @"
{
  "version": 2,
  "rows": [
    [$($minute - 90), "test-model", "standard", 1200, 3400, 56000, 700, 0, 3],
    [$($minute - 30), "test-model", "standard", 800, 2100, 61000, 0, 0, 2]
  ]
}
"@
    Write-FileText (Join-Path $Data 'usage-cache.json') '{ "opencode": {} }'
    # Files no version knows about, in a folder of their own: a backup takes everything.
    Write-FileText (Join-Path $Data "extra\deeper\$([char]0x00DC)bersicht.txt") "kept`r`n"
    Write-FileText (Join-Path $Data 'extra\empty.txt') ''

    # Made up here and random, so nothing that looks like a key is in the repository.
    $keyOf = @{
        $Alice  = 'oc_sk_' + [guid]::NewGuid().ToString('N')
        $Bob    = 'oc_sk_' + [guid]::NewGuid().ToString('N')
        $Cursor = 'crsr_' + [guid]::NewGuid().ToString('N')
    }
    foreach ($user in $KeyUsers) { [TripCredential]::Write($user, $keyOf[$user]) }
    $damagedKey = 'oc_sk_' + [guid]::NewGuid().ToString('N')
    $allKeys = @($keyOf.Values) + $damagedKey

    $seeded = Save-State "as $OldVersion left it"
    $differences = @(Get-KeyDifferences $keyOf $seeded.Keys)
    Assert-That ($differences.Count -eq 0) "the keys should read back as saved, but: $($differences -join '; ')"
    Write-Ok "$($seeded.Files.Count) files and $($KeyUsers.Count) keys"

    # ---------------------------------------------------------------------------------------------
    Start-Step "Update to $NewVersion the way the app does it"
    Invoke-Setup $NewSetup @('/S', '/R', '/UPDATE')
    Assert-Installed $NewVersion
    $backup = Wait-ForFirstStart $NewVersion $OldVersion
    Assert-Backup $backup $seeded
    Write-Ok "the backup is byte for byte the data of $OldVersion, with $($backup.Keys) keys"
    Assert-NoReadableKeys $allKeys
    Assert-State $seeded "after $NewVersion ran" -AppRan
    Write-Ok "$NewVersion itself left the data as it was"
    Assert-That (-not (Test-Path (Join-Path $Data 'update-hold.json'))) `
        'a normal update should not pause updates, but update-hold.json exists'

    # ---------------------------------------------------------------------------------------------
    Start-Step "Use $NewVersion a little, so the newest backup differs from the first"
    $settings = Read-FileText (Join-Path $Data 'settings.json')
    $edited = $settings.Replace('"Work ', '"Office ')
    Assert-That ($edited -cne $settings) 'the test should have found the nickname to change in settings.json'
    Write-FileText (Join-Path $Data 'settings.json') $edited
    [IO.File]::AppendAllText((Join-Path $Data 'usage-history.jsonl'), $history[-1] + "`n")
    $before = Save-State "right before $TrialVersion"
    Write-Ok 'one nickname and one history line changed'

    # ---------------------------------------------------------------------------------------------
    Start-Step "Update to the trial $TrialVersion"
    Invoke-Setup $TrialSetup @('/S', '/R', '/UPDATE')
    Assert-Installed $TrialVersion
    $wayBack = Wait-ForFirstStart $TrialVersion $NewVersion
    Assert-Backup $wayBack $before
    Write-Ok "the backup is byte for byte the data right before $TrialVersion"

    # ---------------------------------------------------------------------------------------------
    Start-Step "Ruin the data, as if $TrialVersion had gone wrong"
    Write-FileText (Join-Path $Data 'settings.json') '{ "themeMode": "light", "displayNames": {}, "startAtLogin": false, "opencodeEnabled": false, "cursorEnabled": false, "grokEnabled": false, "codexEnabled": false, "claudeEnabled": false, "antigravityEnabled": false }'
    Remove-Item -LiteralPath (Join-Path $Data 'accounts.json') -Force
    Remove-Item -LiteralPath (Join-Path $Data 'extra') -Recurse -Force
    Write-FileText (Join-Path $Data 'made-by-3.json') '{ "newFormat": true }'
    [TripCredential]::Write($Alice, $damagedKey)
    $damaged = Save-State "ruined by $TrialVersion"
    Assert-That (@(Get-StateDifferences $before).Count -ge 5) 'the test should have ruined the data by now'
    Write-Ok 'settings changed, accounts.json and a folder deleted, a file added, one key replaced'

    # ---------------------------------------------------------------------------------------------
    Start-Step "Go back: install $NewVersion over $TrialVersion and answer Yes"
    $logBefore = (Get-LogText).Length
    Invoke-Setup $NewSetup @('/S')
    Assert-Installed $NewVersion
    $app = Start-App
    $dialog = Wait-For "UsageDeck $NewVersion to ask whether to put the data back (a message box titled 'UsageDeck')" 60 {
        if ($app.HasExited) { throw "usagedeck.exe already exited with $($app.ExitCode)" }
        $window = [TripDialog]::Find($app.Id, 'UsageDeck')
        if ($window -ne [IntPtr]::Zero) { $window }
    }
    $message = [TripDialog]::Message($dialog)
    Write-Host "   the app asks:"
    $message -split '\r?\n' | ForEach-Object { Write-Host "     | $_" }
    Assert-That ([TripDialog]::HasYes($dialog)) "the message box should be the Yes/No question, but it says: $message"

    # All of this has to be true before the answer, whatever the answer is.
    $hold = Read-FileText (Join-Path $Data 'update-hold.json') | ConvertFrom-Json
    Assert-That ($hold.wentBackFrom -eq $TrialVersion) `
        "update-hold.json should say wentBackFrom $TrialVersion, but says '$($hold.wentBackFrom)'"
    Write-Ok "updates are paused because of $TrialVersion"
    $ruinedBackup = @(Get-Backups | Where-Object DataVersion -EQ $TrialVersion)
    Assert-That ($ruinedBackup.Count -eq 1) `
        "the data of $TrialVersion should be backed up before the question, but there are $($ruinedBackup.Count) such backups"
    Assert-State $damaged 'while the question is open'

    [TripDialog]::ClickYes($dialog)
    Start-Sleep -Seconds 3
    if ([TripDialog]::IsOpen($dialog)) {
        Write-Host '   the click did not close the message box; sending its Yes command'
        [TripDialog]::SendYes($dialog)
    }
    $null = Wait-For 'the message box to close after Yes' 15 { -not [TripDialog]::IsOpen($dialog) }

    # Waits for the restore to finish; Assert-State then says what is still different, if anything.
    $giveUp = [DateTime]::UtcNow.AddSeconds(45)
    while ([DateTime]::UtcNow -lt $giveUp) {
        try { if (@(Get-StateDifferences $before -AppRan).Count -eq 0) { break } } catch { Write-Verbose "$_" }
        Start-Sleep -Milliseconds 500
    }
    Assert-State $before 'after answering Yes' -AppRan
    Write-Ok "settings, accounts, history, folder and keys are as they were right before $TrialVersion"
    Show-Backups
    $undo = @(Get-Backups | Where-Object Trigger -EQ 'before-restore')
    Assert-That ($undo.Count -eq 1) "the restore should have left one backup to undo it, but there are $($undo.Count)"
    $undo = $undo[0]
    Assert-Backup $undo $damaged
    Write-Ok "the ruined state is kept in $($undo.Id)"

    # ---------------------------------------------------------------------------------------------
    Start-Step "Stay on $NewVersion"
    # The first update check would come 5 s after the start.
    foreach ($second in 1..20) {
        Start-Sleep -Seconds 1
        Assert-That (-not $app.HasExited) "UsageDeck should keep running, but it exited after about $second s"
    }
    Assert-Installed $NewVersion
    $last = Get-LastVersion
    Assert-That ($last -eq $NewVersion) "last-version.txt should say $NewVersion, but says '$last'"
    Assert-That (Test-Path -LiteralPath (Join-Path $Data 'update-hold.json')) `
        'updates should still be paused after the restore, but update-hold.json is gone'
    $log = Get-LogText
    # The log starts anew when it gets too big.
    if ($log.Length -ge $logBefore) { $log = $log.Substring($logBefore) }
    $paused = @($log -split '\r?\n' | Where-Object { $_ -match 'automatic updates are paused|auto-install: paused' })
    Assert-That ($paused.Count -gt 0) "the log should say that automatic updates are paused, but has no such line since going back"
    $paused | ForEach-Object { Write-Host "     $_" }
    Assert-State $before 'after running for a while' -AppRan
    Write-Ok 'still running, still the same version, updates paused'

    # ---------------------------------------------------------------------------------------------
    Start-Step 'Command line: no restore while the app is running'
    $result = Invoke-App @('--restore-backup', $undo.Id)
    Assert-That ($result.Code -eq 3) `
        "--restore-backup should refuse with exit code 3 while UsageDeck is running, but exited with $($result.Code)"
    Assert-State $before 'after the refused restore' -AppRan
    Assert-That (-not $app.HasExited) 'the refused restore should not have closed the running UsageDeck'
    Write-Ok 'refused, nothing changed'
    Stop-App

    # From here on nothing runs next to the data, so every file is compared byte for byte.
    # ---------------------------------------------------------------------------------------------
    Start-Step 'Command line: back up now, and list'
    $good = Save-State 'at the backup by hand'
    $manual = Invoke-AppForBackup @('--backup-now')
    Assert-That ($manual.Trigger -eq 'manual') "--backup-now should make a 'manual' backup, but made '$($manual.Trigger)'"
    Assert-That ($manual.DataVersion -eq $NewVersion) `
        "--backup-now should note that the data is from $NewVersion, but noted '$($manual.DataVersion)'"
    Assert-Backup $manual $good
    $result = Invoke-App @('--list-backups')
    Assert-That ($result.Code -eq 0) "--list-backups should exit with 0, but exited with $($result.Code)"
    $all = @(Get-Backups)
    foreach ($b in $all) {
        $line = @($result.Lines | Where-Object { ($_ -split '\s+')[0] -eq $b.Id })
        Assert-That ($line.Count -eq 1) "--list-backups should have one line for $($b.Id), but has $($line.Count)"
        foreach ($part in $b.Trigger, $b.DataVersion, $b.Files.Count, $b.Keys) {
            Assert-That (($line[0] -split '\s+') -contains "$part") `
                "--list-backups should say '$part' for $($b.Id), but says: $($line[0])"
        }
    }
    Write-Ok "all $($all.Count) backups are listed"

    # ---------------------------------------------------------------------------------------------
    Start-Step 'Command line: undo the restore, and undo that'
    $undoOfUndo = Invoke-AppForBackup @('--restore-backup', $undo.Id)
    Assert-That ($undoOfUndo.Trigger -eq 'before-restore' -and $undoOfUndo.Id -ne $undo.Id) `
        "--restore-backup should print the id of a new 'before-restore' backup, but printed $($undoOfUndo.Id)"
    Assert-State $damaged 'after undoing the restore'
    Write-Ok 'the ruined state is back, down to the replaced key'
    $null = Invoke-AppForBackup @('--restore-backup', $undoOfUndo.Id)
    Assert-State $good 'after undoing the undo'
    Write-Ok 'the good state is back, byte for byte'
    $hold = Read-FileText (Join-Path $Data 'update-hold.json') | ConvertFrom-Json
    Assert-That ($hold.wentBackFrom -eq $TrialVersion) 'restoring should not switch updates back on, but update-hold.json changed'
    Assert-NoReadableKeys $allKeys
    $crashes = @(Get-AppCrashes)
    Assert-That ($crashes.Count -eq 0) `
        "UsageDeck should not have crashed on the way, but left $($crashes.Count) crash reports in its log folder"

    # ---------------------------------------------------------------------------------------------
    Start-Step 'Uninstall with "delete everything"; the backups stay'
    $kept = Get-FileHashes $BackupRoot
    Invoke-Setup (Join-Path $InstallDir 'UsageDeck-Uninstall.exe') @('/UNINSTALL', '/S', '/DELETE-DATA')
    $null = Wait-For "$InstallDir to be gone (the uninstaller deletes itself a moment after it exits)" 30 {
        -not (Test-Path -LiteralPath $InstallDir)
    }
    foreach ($place in $Data, $LocalData, $UninstallKey) {
        Assert-That (-not (Test-Path $place)) "$place should be gone after uninstalling with /DELETE-DATA"
    }
    foreach ($user in $KeyUsers) {
        Assert-That ($null -eq [TripCredential]::Read($user)) "the saved key of $user should be gone after /DELETE-DATA"
    }
    $differences = @(Get-FileDifferences $kept (Get-FileHashes $BackupRoot))
    Assert-That ($kept.Count -gt 0 -and $differences.Count -eq 0) `
        "the backups should be untouched by uninstalling, but: $($differences -join '; ')"
    Write-Ok "app, data and keys are gone; all $($kept.Count) backup files are still there"

    Write-Host ''
    Write-Host "The whole trip worked: $OldVersion -> $NewVersion -> $TrialVersion -> back to $NewVersion."
} catch {
    $reason = $_.Exception.Message
    # An error of a cmdlet or of the test itself does not name the step yet.
    if (-not $reason.StartsWith($script:StepName)) { $reason = "$($script:StepName): $reason" }
    Write-Host "FAILED at $reason"
    Write-Host $_.ScriptStackTrace
    # Never let missing evidence hide the failure itself.
    try { Save-Evidence } catch { Write-Host "(could not collect everything: $($_.Exception.Message))" }
    Write-Host "::error title=Backup trip failed::$($reason -replace '%', '%25' -replace '\r?\n', ' | ')"
    exit 1
} finally {
    # Nothing may keep running into the next steps of the job.
    Get-AppProcesses | Stop-Process -Force -ErrorAction SilentlyContinue
}
