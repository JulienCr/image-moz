#!/usr/bin/env bash
# Builds "Image Moz.app", installs it in /Applications and `moz` in ~/.local/bin.
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

version=$(awk -F'"' '/^version *=/ { print $2; exit }' Cargo.toml)
[ -n "$version" ] || { echo "version not found in Cargo.toml" >&2; exit 1; }

installed="/Applications/Image Moz.app"
stop_if_running() {
    if pgrep -f "^$installed/Contents/MacOS/image-moz" >/dev/null; then
        echo "Image Moz tourne : quitte l'app puis relance ce script." >&2
        exit 1
    fi
}
stop_if_running

cargo build --release --locked

out="$root/target/macos"
mkdir -p "$out"
notices="$out/THIRD-PARTY-LICENSES.txt"
cargo about generate --locked --fail -c installer/macos/about.toml about.hbs -o "$notices" || {
    echo "cargo about failed ($?); install it with: cargo install cargo-about --features cli" >&2
    exit 1
}
for font in Inter-OFL JetBrainsMono-OFL Phosphor-MIT; do
    {
        printf '\n%s\nFont: %s\n%s\n' "$(printf '=%.0s' {1..80})" "$font" "$(printf -- '-%.0s' {1..80})"
        command cat "assets/fonts/$font.txt"
    } >>"$notices"
done

iconset="$out/icon.iconset"
command rm -rf "$iconset"
mkdir -p "$iconset"
for size in 16 32 128 256 512; do
    rsvg-convert -w "$size" -h "$size" assets/icon.svg -o "$iconset/icon_${size}x${size}.png"
    rsvg-convert -w $((size * 2)) -h $((size * 2)) assets/icon.svg -o "$iconset/icon_${size}x${size}@2x.png"
done

app="$out/Image Moz.app"
command rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
command cp target/release/image-moz "$app/Contents/MacOS/image-moz"
sed "s/@VERSION@/$version/g" installer/macos/Info.plist >"$app/Contents/Info.plist"
iconutil -c icns "$iconset" -o "$app/Contents/Resources/icon.icns"
command cp LICENSE "$notices" "$app/Contents/Resources/"
plutil -lint "$app/Contents/Info.plist"
codesign --force -s - "$app"

# Again: it may have been launched during the build. Moved, so that only one copy gets registered.
stop_if_running
command rm -rf "$installed"
command mv "$app" "$installed"

bin="$HOME/.local/bin"
mkdir -p "$bin"
if [ -e "$bin/moz" ] && ! command grep -q "Image Moz" "$bin/moz"; then
    echo "$bin/moz existe et n'appartient pas à Image Moz : déplace-le puis relance ce script." >&2
    exit 1
fi
command rm -f "$bin/moz"
command cp installer/macos/moz "$bin/moz"
chmod +x "$bin/moz"
case ":$PATH:" in
    *":$bin:"*) ;;
    *) echo "Attention : $bin n'est pas dans le PATH, la commande moz ne sera pas trouvée." >&2 ;;
esac

/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$installed"
/System/Library/CoreServices/pbs -update

echo "OK : $installed ($version)"
