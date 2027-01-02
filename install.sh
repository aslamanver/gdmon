#!/bin/sh
echo --% >/dev/null;: ' | out-null
<#'
# Installs GDMon (Google Drive Monitor), or updates it. The same file works everywhere:
#
#   Mac, Linux:            curl -fsSL https://raw.githubusercontent.com/aslamanver/gdmon/main/install.sh | sh
#   Windows (PowerShell):  irm https://raw.githubusercontent.com/aslamanver/gdmon/main/install.sh | iex
#
# It installs the newest version and needs no administrator rights.
#
# How one file does it: a shell takes the lines above for a command that does nothing
# and stops at "exit" below. PowerShell takes everything up to there for a comment.

set -u

say() { printf '%s\n' "$@"; } # each argument on its own line
fail() { printf 'GDMon was not installed: %s\n' "$*" >&2; exit 1; }
has() { command -v "$1" >/dev/null 2>&1; }

# fetch URL FILE
fetch() {
    if has curl; then
        # Without --retry: with it, curl 8.14.1 (in macOS) calls a missing file a success.
        curl -fsSL --connect-timeout 20 -o "$2" "$1"
    elif has wget; then
        wget -q -T 20 -O "$2" "$1"
    else
        fail "curl or wget is needed. Install one of them and try again."
    fi
}

checksum() {
    if has sha256sum; then sha256sum "$1"
    elif has shasum; then shasum -a 256 "$1"
    elif has openssl; then openssl dgst -sha256 -r "$1"
    else fail "sha256sum, shasum or openssl is needed to check the download."
    fi | cut -d ' ' -f 1
}

# Add the folder to PATH for new terminals, once, in the file that this shell reads.
add_to_path() {
    case $1 in
        "$HOME"/*) dir="\$HOME${1#"$HOME"}" ;;
        *) dir=$1 ;;
    esac
    line="export PATH=\"$dir:\$PATH\""
    case ${SHELL:-} in
        */zsh) file=${ZDOTDIR:-$HOME}/.zshrc ;;
        */bash) if [ "$(uname -s)" = Darwin ]; then file=$HOME/.bash_profile; else file=$HOME/.bashrc; fi ;;
        */fish) file=${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d/gdmon.fish; line="set -gx PATH \"$dir\" \$PATH" ;;
        *) file=$HOME/.profile ;;
    esac
    if ! grep -qsF "$line" "$file"; then
        mkdir -p "$(dirname "$file")" && printf '\n# GDMon\n%s\n' "$line" >>"$file" || {
            say "Could not change $file. Add this line to it yourself:" "  $line"
            return
        }
    fi
    say "Added to PATH in $file. Open a new terminal to use gdmon."
}

main() {
    [ -n "${HOME:-}" ] || fail "HOME is not set."
    url=https://github.com/aslamanver/gdmon/releases/latest/download

    machine=$(uname -m)
    case $(uname -s) in
        Darwin)
            system=macos
            # A terminal that runs through Rosetta says x86_64 on an Apple chip too.
            [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ] && machine=arm64
            [ "$(sw_vers -productVersion | cut -d . -f 1)" -ge 11 ] || fail "macOS 11 or newer is needed."
            ;;
        Linux) system=linux ;;
        MINGW* | MSYS* | CYGWIN*)
            # Git Bash and the like: let PowerShell run its part of this file. It gets a saved
            # file, because Microsoft Defender blocks "irm ... | iex" when a shell starts it.
            temp=$(mktemp -d) || fail "cannot create a temporary folder."
            trap 'rm -rf "$temp"' EXIT
            trap 'exit 1' HUP INT TERM
            from=https://raw.githubusercontent.com/aslamanver/gdmon/main/install.sh
            fetch "$from" "$temp/install.ps1" && [ -s "$temp/install.ps1" ] || fail "could not download $from"
            powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$(cygpath -w "$temp/install.ps1")" </dev/null
            exit
            ;;
        *) fail "there is no version for $(uname -s)." ;;
    esac
    case $machine in
        arm64 | aarch64) machine=arm64 ;;
        x86_64 | amd64) machine=x64 ;;
        *) fail "there is no version for this processor ($machine)." ;;
    esac
    name=gdmon-$system-$machine

    dir=$HOME/.local/bin
    mkdir -p "$dir" || fail "cannot create $dir."
    dir=$(cd "$dir" && pwd) || fail "cannot open $dir."
    # In the same folder, so that the last step replaces the old version at once.
    temp=$(mktemp -d "$dir/.gdmon-install.XXXXXX") || fail "cannot write to $dir."
    trap 'rm -rf "$temp"' EXIT
    trap 'exit 1' HUP INT TERM

    say "Downloading GDMon for $system $machine..."
    fetch "$url/SHA256SUMS" "$temp/sums" && [ -s "$temp/sums" ] || fail "could not download $url/SHA256SUMS"
    # Up to version 0.1.3, there was only the program for Macs, and no app.
    app=
    if [ $system = macos ] && grep -q "[ *]$name\.tar\.gz\$" "$temp/sums"; then
        name=$name.tar.gz
        app=$HOME/.gdmon/GDMon.app
    fi
    fetch "$url/$name" "$temp/file" && [ -s "$temp/file" ] || fail "could not download $url/$name"
    want=$(awk -v name="$name" '$2 == name || $2 == "*" name { print $1; exit }' "$temp/sums")
    [ -n "$want" ] || fail "SHA256SUMS does not list $name."
    [ "$(checksum "$temp/file")" = "$want" ] || fail "the download is damaged (wrong checksum). Try again."

    if [ -n "$app" ]; then
        tar -xzf "$temp/file" -C "$temp" && [ -d "$temp/GDMon.app" ] || fail "cannot unpack the download."
        program=$temp/GDMon.app/Contents/MacOS/gdmon
    else
        program=$temp/gdmon
        mv "$temp/file" "$program" && chmod 755 "$program" || fail "cannot write to $dir."
    fi
    version=$("$program" --version) || fail "the program does not start on this computer."
    if [ -n "$app" ]; then
        # The app stays in one place, and gdmon is a link into it. So macOS knows it again
        # after an update, and shows its name and icon in the settings.
        (umask 077 && mkdir -p "$HOME/.gdmon") || fail "cannot create $HOME/.gdmon."
        [ ! -e "$app" ] || mv "$app" "$temp/old.app" || fail "cannot replace $app."
        mv "$temp/GDMon.app" "$app" || {
            [ ! -e "$temp/old.app" ] || mv "$temp/old.app" "$app"
            fail "cannot write $app."
        }
        program=$temp/gdmon
        ln -s "$app/Contents/MacOS/gdmon" "$program" || fail "cannot write to $dir."
    fi
    mv -f "$program" "$dir/gdmon" || fail "cannot write $dir/gdmon."
    say "Installed $version in $dir/gdmon"

    case ":$PATH:" in
        *":$dir:"*)
            found=$(command -v gdmon || :)
            [ "$found" = "$dir/gdmon" ] || say "Note: 'gdmon' still starts another one first: $found"
            ;;
        *) add_to_path "$dir" ;;
    esac
    say "" "To start, go to the folder you want to sync and run:" "  gdmon --setup"
}

main
exit
#>

# From here on: Windows PowerShell.
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue' # the progress bar makes downloads very slow
    if ($PSVersionTable.PSVersion.Major -ge 6 -and -not $IsWindows) {
        throw 'On a Mac or Linux, use: curl -fsSL https://raw.githubusercontent.com/aslamanver/gdmon/main/install.sh | sh'
    }
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $url = 'https://github.com/aslamanver/gdmon/releases/latest/download'

    # The x64 program also runs on Windows 11 for ARM.
    if (-not [Environment]::Is64BitOperatingSystem) { throw 'GDMon was not installed: 64-bit Windows is needed.' }
    $name = 'gdmon-windows-x64.exe'

    $dir = Join-Path $env:LOCALAPPDATA 'Programs\gdmon'
    New-Item -ItemType Directory -Force $dir | Out-Null
    $dir = (Resolve-Path -LiteralPath $dir).ProviderPath
    $exe = Join-Path $dir 'gdmon.exe'
    $new = Join-Path $dir "gdmon-new-$PID.exe"
    $sums = Join-Path $dir "gdmon-new-$PID.txt"
    try {
        Write-Host 'Downloading GDMon for Windows...'
        foreach ($get in @($name, $new), @('SHA256SUMS', $sums)) {
            try { Invoke-WebRequest -UseBasicParsing "$url/$($get[0])" -OutFile $get[1] } catch {
                throw "GDMon was not installed: could not download $url/$($get[0]) ($($_.Exception.Message))"
            }
        }
        $want = Get-Content $sums | ForEach-Object { , ($_ -split '\s+\*?', 2) } | Where-Object { $_[1] -eq $name } | ForEach-Object { $_[0] } | Select-Object -First 1
        if (-not $want) { throw "GDMon was not installed: SHA256SUMS does not list $name." }
        if ((Get-FileHash -LiteralPath $new -Algorithm SHA256).Hash -ne $want) { throw 'GDMon was not installed: the download is damaged (wrong checksum). Try again.' }
        $version = & $new --version
        if ($LASTEXITCODE -ne 0) { throw 'GDMon was not installed: the program does not start on this computer.' }

        # Windows does not replace a program that is running, but lets us rename it.
        Get-ChildItem -LiteralPath $dir -Filter 'gdmon-old-*.exe' | Remove-Item -Force -ErrorAction SilentlyContinue
        $old = Join-Path $dir "gdmon-old-$PID.exe"
        if (Test-Path -LiteralPath $exe) { Move-Item -LiteralPath $exe $old -Force }
        try { Move-Item -LiteralPath $new $exe } catch {
            if (Test-Path -LiteralPath $old) { Move-Item -LiteralPath $old $exe }
            throw
        }
        Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
    } finally {
        Remove-Item -LiteralPath $new, $sums -Force -ErrorAction SilentlyContinue
    }
    Write-Host "Installed $version in $exe"

    # Straight from the registry, so that entries like %USERPROFILE%\bin stay as they are.
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    $path = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
    $listed = $path -split ';' | ForEach-Object { [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') }
    if ($listed -notcontains $dir.TrimEnd('\')) {
        $key.SetValue('Path', (@($path.TrimEnd(';'), $dir) -ne '' -join ';'), 'ExpandString')
        # Tells running programs, so that new terminals know the folder.
        [Environment]::SetEnvironmentVariable('GDMON_INSTALL', $null, 'User')
        Write-Host 'Added to PATH for new terminals.'
    }
    $key.Close()
    if ($env:Path -split ';' -notcontains $dir) { $env:Path = "$env:Path;$dir" }
    Write-Host "`nTo start, go to the folder you want to sync and run:`n  gdmon --setup"
}
