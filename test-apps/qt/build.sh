#!/bin/sh
# Build the minimal Qt 6 (MSVC ABI) repro apps on macOS and stage them, with
# the Qt runtime they need, under real_exes/qt-apps/.
#
# Same Qt build as Audacity 4 (6.10.1 msvc2022_64), so a bug that shows up
# here is one Audacity hits too. No moc/rcc/qmlcachegen: every app is written
# without Q_OBJECT and loads its QML from disk, so no host Qt is needed.
#
# Prerequisites (one-time, into the gitignored real_exes/):
#   uvx --from aqtinstall aqt install-qt windows desktop 6.10.1 win64_msvc2022_64 -O real_exes/qt
#   xwin --accept-license --arch x86_64 splat --output real_exes/msvc
#   brew install lld
#
# Usage: test-apps/qt/build.sh [app ...]   (default: every *.cpp here)
set -eu

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
SRC="$ROOT/test-apps/qt"
QT="$ROOT/real_exes/qt/6.10.1/msvc2022_64"
MSVC="$ROOT/real_exes/msvc"
OUT="$ROOT/real_exes/qt-apps"
LLD_LINK=${LLD_LINK:-/opt/homebrew/opt/lld/bin/lld-link}

for need in "$QT/bin/Qt6Core.dll" "$MSVC/crt/include" "$LLD_LINK"; do
    [ -e "$need" ] || { echo "missing $need (see prerequisites in $0)" >&2; exit 1; }
done

CXXFLAGS="--driver-mode=cl -target x86_64-pc-windows-msvc -fuse-ld=lld
  /std:c++17 /EHsc /MD /O1 /Zc:__cplusplus /permissive- /utf-8 /nologo
  -Wno-unused-command-line-argument
  /DUNICODE /D_UNICODE /DWIN32 /D_WIN64 /DQT_NO_DEBUG
  -imsvc $MSVC/crt/include -imsvc $MSVC/sdk/include/ucrt
  -imsvc $MSVC/sdk/include/um -imsvc $MSVC/sdk/include/shared
  -I$QT/include -I$QT/include/QtCore -I$QT/include/QtGui
  -I$QT/include/QtWidgets -I$QT/include/QtQml -I$QT/include/QtQuick
  -I$QT/include/QtSvg"
LIBPATHS="/libpath:$MSVC/crt/lib/x86_64 /libpath:$MSVC/sdk/lib/um/x86_64
  /libpath:$MSVC/sdk/lib/ucrt/x86_64 /libpath:$QT/lib"
QTLIBS="Qt6Core.lib Qt6Gui.lib Qt6Widgets.lib Qt6Qml.lib Qt6Quick.lib Qt6Svg.lib
  Qt6EntryPoint.lib shell32.lib user32.lib"

mkdir -p "$OUT/obj"
apps=${*:-$(cd "$SRC" && ls *.cpp | sed 's/\.cpp$//')}
for app in $apps; do
    echo "build $app"
    # shellcheck disable=SC2086
    clang $CXXFLAGS /c "/Fo$OUT/obj/$app.obj" -- "$SRC/$app.cpp"
    # shellcheck disable=SC2086
    "$LLD_LINK" /nologo /subsystem:console /out:"$OUT/$app.exe" \
        "$OUT/obj/$app.obj" $LIBPATHS $QTLIBS
done

# The runtime: the DLLs these apps link, the Windows platform plugin, the
# image/svg plugins, and the QML modules a QML app imports. Copied, not linked,
# so the app dir is self-contained like a shipped Qt app.
for dll in Qt6Core Qt6Gui Qt6Widgets Qt6Qml Qt6QmlModels Qt6QmlMeta \
    Qt6QmlWorkerScript Qt6Quick Qt6QuickControls2 Qt6QuickControls2Impl \
    Qt6QuickControls2Basic Qt6QuickControls2BasicStyleImpl \
    Qt6QuickControls2Fusion Qt6QuickControls2FusionStyleImpl \
    Qt6QuickTemplates2 Qt6QuickLayouts Qt6OpenGL Qt6Network Qt6Svg \
    Qt6SvgWidgets; do
    [ -e "$QT/bin/$dll.dll" ] && cp -p "$QT/bin/$dll.dll" "$OUT/"
done
mkdir -p "$OUT/plugins"
for dir in platforms imageformats styles iconengines; do
    [ -d "$QT/plugins/$dir" ] || continue
    mkdir -p "$OUT/plugins/$dir"
    # Release plugins only: the debug twins end in d.dll.
    find "$QT/plugins/$dir" -name '*.dll' ! -name '*d.dll' -exec cp -p {} "$OUT/plugins/$dir/" \;
done
rsync -a --exclude '*d.dll' --exclude '*.pdb' "$QT/qml/QtQuick" "$QT/qml/QtQml" "$OUT/qml/"
printf '[Paths]\nPlugins = plugins\nQmlImports = qml\n' > "$OUT/qt.conf"
cp -p "$SRC"/*.qml "$OUT/" 2>/dev/null || true
echo "staged in $OUT"
