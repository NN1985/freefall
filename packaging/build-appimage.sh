#!/usr/bin/env bash
set -euo pipefail

BIN_DIR="${1:?Usage: $0 <bin-dir> <output-appimage>}"
OUT_APPIMAGE="${2:?Usage: $0 <bin-dir> <output-appimage>}"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

APPDIR="$(mktemp -d)"
trap 'rm -rf "${APPDIR}"' EXIT

mkdir -p "${APPDIR}/usr/bin" "${APPDIR}/usr/lib" \
  "${APPDIR}/usr/share/applications" \
  "${APPDIR}/usr/share/icons/hicolor/256x256/apps" \
  "${APPDIR}/usr/share/icons/hicolor/scalable/apps" \
  "${APPDIR}/usr/share/licenses/freefall"

for bin in freefall freefall-rtc freefall-wayland; do
  install -m 0755 "${BIN_DIR}/${bin}" "${APPDIR}/usr/bin/${bin}"
done

# The awk lookups below read all their input. Exiting early can kill ldd or
# ldconfig with SIGPIPE, which pipefail turns into a failed build.
# Bundle libopus if available so freefall-rtc runs even without distro opus installed.
# Leave libc, libgbm, libxcb, and GL/EGL to the host so host Mesa/NVIDIA GPU
# drivers work across distributions.
OPUS_PATH="$(ldd "${BIN_DIR}/freefall-rtc" | awk '/libopus\.so/ && !found++ {print $3}')"
if [[ -n "${OPUS_PATH}" && -r "${OPUS_PATH}" ]]; then
  cp -L "${OPUS_PATH}" "${APPDIR}/usr/lib/libopus.so.0"
fi

# AppRun prefers the host's libpipewire (it must match the host's SPA plugins)
# and xkbcommon libraries, and only falls back to these copies when the host
# lacks them, so the control bar still starts on X11 systems without PipeWire.
# winit loads libxkbcommon-x11 at runtime, so ldd does not list it.
for lib in libpipewire-0.3.so.0 libxkbcommon.so.0 libxkbcommon-x11.so.0 libxcb-xkb.so.1; do
  LIB_PATH="$(ldd "${BIN_DIR}/freefall" | awk -v lib="${lib}" '$1 == lib && !found++ {print $3}')"
  if [[ -z "${LIB_PATH}" ]]; then
    LIB_PATH="$(/sbin/ldconfig -p | awk -v lib="${lib}" '$1 == lib && !found++ {print $NF}')"
  fi
  if [[ -z "${LIB_PATH}" || ! -r "${LIB_PATH}" ]]; then
    echo "${lib} not found for ${BIN_DIR}/freefall" >&2
    exit 1
  fi
  mkdir -p "${APPDIR}/usr/lib/fallback/${lib}"
  cp -L "${LIB_PATH}" "${APPDIR}/usr/lib/fallback/${lib}/${lib}"
done

install -m 0644 "${REPO_ROOT}/packaging/freefall.desktop" "${APPDIR}/freefall.desktop"
install -m 0644 "${REPO_ROOT}/packaging/freefall.desktop" "${APPDIR}/usr/share/applications/freefall.desktop"
install -m 0644 "${REPO_ROOT}/packaging/freefall.png" "${APPDIR}/freefall.png"
install -m 0644 "${REPO_ROOT}/packaging/freefall.png" "${APPDIR}/.DirIcon"
install -m 0644 "${REPO_ROOT}/packaging/freefall.png" "${APPDIR}/usr/share/icons/hicolor/256x256/apps/freefall.png"
install -m 0644 "${REPO_ROOT}/packaging/freefall.svg" "${APPDIR}/usr/share/icons/hicolor/scalable/apps/freefall.svg"
install -D -m 0644 "${REPO_ROOT}/packaging/io.github.colonelpanic8.freefall.appdata.xml" \
  "${APPDIR}/usr/share/metainfo/io.github.colonelpanic8.freefall.appdata.xml"
install -m 0644 "${REPO_ROOT}/LICENSE" "${APPDIR}/usr/share/licenses/freefall/LICENSE"
install -m 0644 "${REPO_ROOT}/src/brand/inter/Inter-LICENSE.txt" "${APPDIR}/usr/share/licenses/freefall/Inter-LICENSE.txt"
install -m 0644 "${REPO_ROOT}/src/ink/KaTeX-fonts-LICENSE.txt" "${APPDIR}/usr/share/licenses/freefall/KaTeX-fonts-LICENSE.txt"

cat > "${APPDIR}/AppRun" <<'EOF'
#!/usr/bin/env sh
HERE="$(dirname "$(readlink -f "$0")")"
host_has_lib() {
  for ldconfig in ldconfig /sbin/ldconfig /usr/sbin/ldconfig; do
    if "${ldconfig}" -p 2>/dev/null | grep -q "x86-64.*=> .*/$1\$"; then
      return 0
    fi
  done
  for libdir in /usr/lib/x86_64-linux-gnu /lib/x86_64-linux-gnu /usr/lib64 /lib64 /usr/lib /lib; do
    [ -e "${libdir}/$1" ] && return 0
  done
  return 1
}
LIBS="${HERE}/usr/lib"
for dir in "${HERE}"/usr/lib/fallback/*; do
  [ -d "${dir}" ] || continue
  host_has_lib "$(basename "${dir}")" || LIBS="${LIBS}:${dir}"
done
# A bare locale such as en_IN can mean UTF-8 to libc but ISO-8859-1 to
# xkbcommon. Qualify it only when libc confirms UTF-8 for both names.
case "${LANG:-}" in
  *_*.*|*@*) ;;
  *_*)
    if [ -z "${LC_ALL:-}${LC_CTYPE:-}" ] &&
       [ "$(locale charmap 2>/dev/null)" = UTF-8 ] &&
       [ "$(LC_CTYPE="${LANG}.UTF-8" locale charmap 2>/dev/null)" = UTF-8 ]; then
      export LC_CTYPE="${LANG}.UTF-8"
    fi ;;
esac
export PATH="${HERE}/usr/bin:${PATH}"
export LD_LIBRARY_PATH="${LIBS}${LD_LIBRARY_PATH:+:${LD_LIBRARY_PATH}}"
# Launched without arguments (e.g. from a file manager), open the control bar.
[ "$#" -gt 0 ] || set -- --mode linux --bar
exec "${HERE}/usr/bin/freefall" "$@"
EOF
chmod -R a+rX "${APPDIR}"
chmod 0755 "${APPDIR}/AppRun"

APPIMAGETOOL="${APPIMAGETOOL:-appimagetool}"
if ! command -v "${APPIMAGETOOL}" >/dev/null 2>&1; then
  TOOL_PATH="${APPDIR}/../appimagetool-x86_64.AppImage"
  curl -fsSL -o "${TOOL_PATH}" \
    "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage"
  chmod 0755 "${TOOL_PATH}"
  APPIMAGETOOL="${TOOL_PATH}"
fi

mkdir -p "$(dirname "${OUT_APPIMAGE}")"
ARCH=x86_64 "${APPIMAGETOOL}" --appimage-extract-and-run "${APPDIR}" "${OUT_APPIMAGE}"
chmod 0755 "${OUT_APPIMAGE}"
