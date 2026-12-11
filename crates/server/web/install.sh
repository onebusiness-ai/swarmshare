#!/bin/sh
# SwarmShare installer for macOS and Linux.
#
#   curl -fsSL https://swarmshare.onebusiness.ai/install.sh | sh
#   curl -fsSL https://swarmshare.onebusiness.ai/install.sh | sh -s -- --uninstall
#
# Installs SwarmShare for this user (no admin rights): on macOS the app goes into
# ~/Applications, on Linux it is added to the app menu, and the `swarmshare` command goes
# into ~/.local/bin, which is added to your PATH. Run it again to update. Every download
# is checked against the SHA-256 published by the server before it is installed.
#
# Environment overrides:
#   SWARMSHARE_INSTALL_DIR    install folder (default: ~/.local/bin)
#   SWARMSHARE_NO_MODIFY_PATH set to 1 to leave shell profiles untouched
#   SWARMSHARE_BASE           server to install from (default: https://swarmshare.onebusiness.ai)
#   SWARMSHARE_APP_DIR        macOS: where SwarmShare.app goes (default: ~/Applications)
#   SWARMSHARE_NO_SHORTCUT    set to 1 to skip the app bundle / app menu entry
#
# Everything runs inside main(), so a partially downloaded script never executes.

set -u

PATH_MARKER="# added by the SwarmShare installer"

say() { printf '%s\n' "$*"; }
err() { printf 'swarmshare-install: %s\n' "$*" >&2; exit 1; }

fetch() { # fetch <url> <output file>
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --proto '=https' --tlsv1.2 -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$2" "$1"
    else
        err "needs curl or wget"
    fi
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d' ' -f1
    else
        err "needs sha256sum or shasum to verify the download"
    fi
}

json_field() { # json_field <field> : read one flat JSON object from stdin
    sed -n "s/.*\"$1\":\"\\([^\"]*\\)\".*/\\1/p"
}

profile_file() {
    case "$(basename "${SHELL:-sh}")" in
        zsh) printf '%s\n' "${ZDOTDIR:-$HOME}/.zshrc" ;;
        bash)
            if [ "$(uname -s)" = Darwin ]; then printf '%s\n' "$HOME/.bash_profile"
            else printf '%s\n' "$HOME/.bashrc"; fi ;;
        fish) printf '%s\n' "${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d/swarmshare.fish" ;;
        *) printf '%s\n' "$HOME/.profile" ;;
    esac
}

add_to_path() { # add_to_path <dir>
    case ":${PATH}:" in *":$1:"*) return 0 ;; esac
    if [ "${SWARMSHARE_NO_MODIFY_PATH:-0}" = 1 ]; then
        say "Add $1 to your PATH to run 'swarmshare' from anywhere."
        return 0
    fi
    profile="$(profile_file)"
    if [ -f "$profile" ] && grep -qF "$PATH_MARKER" "$profile"; then
        :
    else
        mkdir -p "$(dirname "$profile")"
        case "$profile" in
            *.fish) line="fish_add_path \"$1\" $PATH_MARKER" ;;
            *) line="export PATH=\"$1:\$PATH\" $PATH_MARKER" ;;
        esac
        printf '\n%s\n' "$line" >>"$profile"
        say "Added $1 to your PATH in $profile"
    fi
    NEW_SHELL_NEEDED=1
}

remove_from_path() {
    for profile in "${ZDOTDIR:-$HOME}/.zshrc" "$HOME/.bash_profile" "$HOME/.bashrc" "$HOME/.profile"; do
        [ -f "$profile" ] && grep -qF "$PATH_MARKER" "$profile" || continue
        tmp="$profile.swarmshare-tmp"
        grep -vF "$PATH_MARKER" "$profile" >"$tmp" && cat "$tmp" >"$profile"
        rm -f "$tmp"
        say "Removed the PATH entry from $profile"
    done
    rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d/swarmshare.fish"
}

APP_ID="ai.onebusiness.swarmshare"
data_home() { printf '%s\n' "${XDG_DATA_HOME:-$HOME/.local/share}"; }

install_macos_app() { # install_macos_app <binary> <version> <base> <bin dir>
    app="${SWARMSHARE_APP_DIR:-$HOME/Applications}/SwarmShare.app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" || err "cannot create $app"
    cp "$1" "$app/Contents/MacOS/.swarmshare.new" && chmod 755 "$app/Contents/MacOS/.swarmshare.new" \
        && mv -f "$app/Contents/MacOS/.swarmshare.new" "$app/Contents/MacOS/swarmshare" \
        || err "cannot write to $app"
    cat >"$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>SwarmShare</string>
  <key>CFBundleDisplayName</key><string>SwarmShare</string>
  <key>CFBundleIdentifier</key><string>$APP_ID</string>
  <key>CFBundleExecutable</key><string>swarmshare</string>
  <key>CFBundleIconFile</key><string>swarmshare</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$2</string>
  <key>CFBundleVersion</key><string>$2</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
    fetch "$3/icons/swarmshare.icns" "$app/Contents/Resources/swarmshare.icns" \
        || say "Note: could not download the app icon."
    xattr -dr com.apple.quarantine "$app" 2>/dev/null || true
    codesign --force --sign - "$app" >/dev/null 2>&1 || true
    touch "$app"
    lsregister=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
    [ -x "$lsregister" ] && "$lsregister" -f "$app" >/dev/null 2>&1
    # The command is a link to the app's binary, so both always match.
    mkdir -p "$4" || err "cannot create $4"
    ln -sfn "$app/Contents/MacOS/swarmshare" "$4/swarmshare" || err "cannot write to $4"
    say "Installed $app"
}

install_linux_menu_entry() { # install_linux_menu_entry <binary path> <base>
    apps="$(data_home)/applications"
    icons="$(data_home)/icons/hicolor/256x256/apps"
    mkdir -p "$apps" "$icons" || return 0
    fetch "$2/icons/swarmshare-256.png" "$icons/swarmshare.png" || say "Note: could not download the app icon."
    cat >"$apps/swarmshare.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=SwarmShare
GenericName=File sharing
Comment=Send big files straight to people you trust
Exec="$1"
Icon=swarmshare
Terminal=false
Categories=Network;FileTransfer;
StartupWMClass=swarmshare
DESKTOP
    command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$apps" >/dev/null 2>&1
    command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t "$(data_home)/icons/hicolor" >/dev/null 2>&1
    say "Added SwarmShare to the app menu."
}

uninstall() {
    dir="${SWARMSHARE_INSTALL_DIR:-$HOME/.local/bin}"
    if [ -f "$dir/swarmshare" ] || [ -L "$dir/swarmshare" ]; then
        rm -f "$dir/swarmshare"
        say "Removed $dir/swarmshare"
    else
        say "The swarmshare command is not installed in $dir"
    fi
    app="${SWARMSHARE_APP_DIR:-$HOME/Applications}/SwarmShare.app"
    if [ "$(uname -s)" = Darwin ] && [ -d "$app" ]; then
        rm -rf "$app" && say "Removed $app"
    fi
    if [ -f "$(data_home)/applications/swarmshare.desktop" ]; then
        rm -f "$(data_home)/applications/swarmshare.desktop" "$(data_home)/icons/hicolor/256x256/apps/swarmshare.png"
        say "Removed SwarmShare from the app menu"
    fi
    remove_from_path
    say "Your device identity and contacts were kept. Reinstalling restores the same device."
}

main() {
    case "${1:-}" in
        --uninstall) uninstall; return ;;
        "") ;;
        *) err "unknown option: $1 (the only option is --uninstall)" ;;
    esac

    base="${SWARMSHARE_BASE:-https://swarmshare.onebusiness.ai}"
    base="${base%/}"
    dir="${SWARMSHARE_INSTALL_DIR:-$HOME/.local/bin}"

    case "$(uname -s)" in
        Darwin) os=macos ;;
        Linux) os=linux ;;
        *) err "unsupported system $(uname -s). On Windows, use: irm $base/install.ps1 | iex" ;;
    esac
    case "$(uname -m)" in
        x86_64 | amd64) arch=x64 ;;
        arm64 | aarch64) arch=arm64 ;;
        *) err "unsupported processor $(uname -m)" ;;
    esac

    work="$(mktemp -d 2>/dev/null || mktemp -d -t swarmshare)" || err "cannot create a temporary folder"
    trap 'rm -rf "$work"' EXIT INT TERM

    fetch "$base/api/downloads" "$work/listing.json" || err "cannot reach $base"
    listing="$(tr -d '\n' <"$work/listing.json")"
    latest="$(printf '%s' "$listing" | json_field latest)"
    [ -n "$latest" ] || err "no SwarmShare release is published yet"

    # One JSON object per line; file objects contain no nested braces.
    objects="$(printf '%s' "$listing" | tr '{}' '\n\n' | grep -F "\"version\":\"$latest\"" | grep -F "\"os\":\"$os\"")"
    # Desktop app builds use the system C library (glibc) to open windows; Alpine and
    # other musl systems get the static, command-line-only build.
    variants="app cli"
    if [ "$os" = linux ] && { [ -e /lib/ld-musl-x86_64.so.1 ] || [ -e /lib/ld-musl-aarch64.so.1 ] \
        || ldd --version 2>&1 | grep -qi musl; }; then
        variants="cli"
    fi
    pick=""
    for variant in $variants; do
        for want in universal "$arch"; do
            pick="$(printf '%s\n' "$objects" | grep -F "\"arch\":\"$want\"" | grep -F "\"variant\":\"$variant\"" | head -n 1)"
            [ -n "$pick" ] && break 2
        done
    done
    [ -n "$pick" ] || err "no $os/$arch build of SwarmShare $latest is available"

    name="$(printf '%s' "$pick" | json_field name)"
    url="$(printf '%s' "$pick" | json_field url)"
    sum="$(printf '%s' "$pick" | json_field sha256)"
    [ -n "$url" ] && [ -n "$sum" ] || err "the release listing is malformed"
    case "$url" in /downloads/*) ;; *) err "unexpected download location: $url" ;; esac

    say "Downloading SwarmShare $latest ($name)..."
    fetch "$base$url" "$work/$name" || err "download failed"
    got="$(sha256_of "$work/$name")"
    [ "$got" = "$sum" ] || err "checksum mismatch for $name (expected $sum, got $got); nothing was installed"

    case "$name" in
        *.tar.gz) tar -xzf "$work/$name" -C "$work" swarmshare || err "cannot extract $name" ;;
        *) err "unexpected package type: $name" ;;
    esac
    [ -f "$work/swarmshare" ] || err "$name does not contain swarmshare"

    shortcut=1
    [ "${SWARMSHARE_NO_SHORTCUT:-0}" = 1 ] && shortcut=0
    case "$pick" in *'"variant":"cli"'*) shortcut=0 ;; esac

    if [ "$os" = macos ] && [ "$shortcut" = 1 ]; then
        install_macos_app "$work/swarmshare" "$latest" "$base" "$dir"
    else
        mkdir -p "$dir" || err "cannot create $dir"
        # Copy, then rename, so a running copy is never half-overwritten.
        rm -f "$dir/.swarmshare.new"
        [ -L "$dir/swarmshare" ] && rm -f "$dir/swarmshare"
        cp "$work/swarmshare" "$dir/.swarmshare.new" && chmod 755 "$dir/.swarmshare.new" \
            && mv -f "$dir/.swarmshare.new" "$dir/swarmshare" || err "cannot write to $dir"
        if [ "$os" = macos ]; then
            xattr -d com.apple.quarantine "$dir/swarmshare" 2>/dev/null || true
        fi
        [ "$os" = linux ] && [ "$shortcut" = 1 ] && install_linux_menu_entry "$dir/swarmshare" "$base"
    fi

    say "Installed $dir/swarmshare"
    NEW_SHELL_NEEDED=0
    add_to_path "$dir"
    "$dir/swarmshare" --version >/dev/null 2>&1 || "$dir/swarmshare" --help >/dev/null 2>&1 \
        || say "Warning: the installed program did not start on this system."

    say ""
    if [ "$shortcut" = 1 ] && [ "$os" = macos ]; then
        say "Open SwarmShare from your Applications folder or Launchpad."
    elif [ "$shortcut" = 1 ]; then
        say "Open SwarmShare from your app menu."
    fi
    if [ "$NEW_SHELL_NEEDED" = 1 ]; then
        say "From a new terminal:"
    else
        say "From a terminal:"
    fi
    if [ "$shortcut" = 1 ]; then
        say "  swarmshare            opens the app"
    else
        say "  swarmshare            sets up this device and shows your Device ID"
    fi
    say "  swarmshare --help     command-line use"
}

main "$@"
