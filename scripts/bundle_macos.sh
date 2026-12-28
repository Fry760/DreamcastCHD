#!/usr/bin/env bash
set -euo pipefail

APP_NAME="DreamcastCHD"
BUNDLE_ID="local.dreamcastchd.converter"
VERSION="0.6.0"

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
RELEASE_BIN="$ROOT_DIR/target/release/$APP_NAME"
DIST_DIR="$ROOT_DIR/dist"
APP_DIR="$DIST_DIR/$APP_NAME.app"
CONTENTS_DIR="$APP_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"
BIN_DIR="$RESOURCES_DIR/bin"
FRAMEWORKS_DIR="$CONTENTS_DIR/Frameworks"

if [[ ! -f "$RELEASE_BIN" ]]; then
    echo "Error: release binary not found at $RELEASE_BIN" >&2
    echo "Run: cargo build --release" >&2
    exit 1
fi

rm -rf "$APP_DIR"
mkdir -p "$MACOS_DIR" "$RESOURCES_DIR" "$BIN_DIR" "$FRAMEWORKS_DIR"

cp "$RELEASE_BIN" "$MACOS_DIR/$APP_NAME"
chmod +x "$MACOS_DIR/$APP_NAME"

# Copy bundled CLI tools into Contents/Resources/bin/
copy_tool() {
    local name="$1"
    local src=""
    for candidate in "/opt/homebrew/bin/$name" "/usr/local/bin/$name" "$(command -v "$name" 2>/dev/null || true)"; do
        if [[ -n "$candidate" && -f "$candidate" ]]; then
            src="$candidate"
            break
        fi
    done
    if [[ -z "$src" ]]; then
        echo "Error: required tool '$name' not found." >&2
        exit 1
    fi

for tool in cdirip chdman mkisofs; do
    copy_tool "$tool"
done

# Bundle all non-system dylibs into Contents/Frameworks/ and rewrite load paths
if command -v dylibbundler >/dev/null 2>&1; then
    for tool in cdirip chdman mkisofs; do
        dylibbundler -od -b \
            -x "$BIN_DIR/$tool" \
            -d "$FRAMEWORKS_DIR" \
            -p "@loader_path/../../Frameworks/"
    done
else
    python3 - "$BIN_DIR" "$FRAMEWORKS_DIR" <<'PY'
import os, shutil, subprocess, sys

bin_dir, fw_dir = sys.argv[1], sys.argv[2]

def is_system_lib(path: str) -> bool:
    return (
        path.startswith("/System/")
        or path.startswith("/usr/lib/")
        or path.startswith("@")
    )

def list_deps(binary_path: str):
    out = subprocess.check_output(["otool", "-L", binary_path], text=True)
    deps = []
    for line in out.splitlines()[1:]:
        dep = line.strip().split(" (", 1)[0]
        if dep and not is_system_lib(dep):
            deps.append(dep)
    return deps

seen = {}  # dep_basename -> dest_path
queue = []

# First pass: inspect executables in Contents/Resources/bin/
for name in sorted(os.listdir(bin_dir)):
    exe_path = os.path.join(bin_dir, name)
    if not os.path.isfile(exe_path):
        continue
    deps = list_deps(exe_path)
    for dep in deps:
        base = os.path.basename(dep)
        if base not in seen:
            real_src = os.path.realpath(dep)
            dest = os.path.join(fw_dir, base)
            shutil.copy2(real_src, dest)
            os.chmod(dest, 0o755)
            seen[base] = dest
            queue.append(dest)
            subprocess.check_call(["install_name_tool", "-id", f"@loader_path/{base}", dest])
            print(f"Bundled dylib: {base} <- {real_src}")
        subprocess.check_call([
            "install_name_tool",
            "-change",
            dep,
            f"@loader_path/../../Frameworks/{base}",
            exe_path,
        ])

# Recursively handle transitive dylib dependencies inside Contents/Frameworks/
while queue:
    lib_path = queue.pop(0)
    lib_base = os.path.basename(lib_path)
    for dep in list_deps(lib_path):
        base = os.path.basename(dep)
        if base == lib_base:
            continue
        if base not in seen:
            real_src = os.path.realpath(dep)
            dest = os.path.join(fw_dir, base)
            shutil.copy2(real_src, dest)
            os.chmod(dest, 0o755)
            seen[base] = dest
            queue.append(dest)
            subprocess.check_call(["install_name_tool", "-id", f"@loader_path/{base}", dest])
            print(f"Bundled transitive dylib: {base} <- {real_src}")
        subprocess.check_call([
            "install_name_tool",
            "-change",
            dep,
            f"@loader_path/{base}",
            lib_path,
        ])
PY
fi

# Remove empty Frameworks dir if nothing needed bundling
if [[ -d "$FRAMEWORKS_DIR" ]] && [[ -z "$(ls -A "$FRAMEWORKS_DIR")" ]]; then
    rmdir "$FRAMEWORKS_DIR"
fi

# Generate app icon (.icns) using Python + macOS iconutil if available (or reuse existing icon)
ICONSET_DIR="$DIST_DIR/$APP_NAME.iconset"
rm -rf "$ICONSET_DIR"
ICON_PLIST_ENTRY=""
if [[ -n "${REUSE_ICNS:-}" && -f "$REUSE_ICNS" ]]; then
    cp "$REUSE_ICNS" "$RESOURCES_DIR/AppIcon.icns"
    ICON_PLIST_ENTRY='    <key>CFBundleIconFile</key>
    <string>AppIcon</string>'
elif command -v python3 >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
    python3 "$ROOT_DIR/assets/generate_icon.py" "$ICONSET_DIR"
    iconutil -c icns "$ICONSET_DIR" -o "$RESOURCES_DIR/AppIcon.icns"
    rm -rf "$ICONSET_DIR"
    ICON_PLIST_ENTRY='    <key>CFBundleIconFile</key>
    <string>AppIcon</string>'
fi

cat > "$CONTENTS_DIR/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>$APP_NAME</string>
    <key>CFBundleIdentifier</key>
    <string>$BUNDLE_ID</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>$APP_NAME</string>
    <key>CFBundleDisplayName</key>
    <string>$APP_NAME</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$VERSION</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
$ICON_PLIST_ENTRY
    <key>CFBundleDocumentTypes</key>
    <array>
        <dict>
            <key>CFBundleTypeName</key>
            <string>Disc Image</string>
            <key>CFBundleTypeRole</key>
            <string>Viewer</string>
            <key>CFBundleTypeExtensions</key>
            <array>
                <string>cdi</string>
                <string>gdi</string>
                <string>cue</string>
            </array>
        </dict>
    </array>
</dict>
</plist>
EOF

# Re-sign the entire .app bundle (including Frameworks and Resources/bin)
codesign --force --deep --sign - "$APP_DIR"
echo "Packaged standalone app bundle: $APP_DIR"
