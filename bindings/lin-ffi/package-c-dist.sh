#!/usr/bin/env bash
# Package a self-contained C library distribution archive for `lin-ffi` (`LIN-1950`).
# Produces:
#   <out-dir>/lin-c-ffi-<version>-<os>-<arch>/
#     include/lin.h
#     lib/liblin_ffi.{dylib,so,dll}
#     lib/liblin_ffi.a
#     lib/pkgconfig/lin.pc
#     lin.pc
#     SHA256SUMS
#   <out-dir>/lin-c-ffi-<version>-<os>-<arch>.tar.gz

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT_DIR="${SCRIPT_DIR}/dist"
PROFILE="release"
LIB_DIR=""
PREFIX="/usr/local"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --out-dir)
      OUT_DIR="$2"
      shift 2
      ;;
    --profile)
      PROFILE="$2"
      shift 2
      ;;
    --lib-dir)
      LIB_DIR="$2"
      shift 2
      ;;
    --prefix)
      PREFIX="$2"
      shift 2
      ;;
    *)
      echo "unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

VERSION="$(awk -F'"' '/^version = / { print $2; exit }' "${SCRIPT_DIR}/Cargo.toml")"
OS_NAME="$(uname -s | tr '[:upper:]' '[:lower:]')"
ARCH_NAME="$(uname -m)"

if [[ -z "${LIB_DIR}" ]]; then
  if [[ "${PROFILE}" == "release" ]]; then
    cargo build --manifest-path "${SCRIPT_DIR}/Cargo.toml" --locked --release
    LIB_DIR="${SCRIPT_DIR}/target/release"
  else
    cargo build --manifest-path "${SCRIPT_DIR}/Cargo.toml" --locked
    LIB_DIR="${SCRIPT_DIR}/target/debug"
  fi
fi

PKG_NAME="lin-c-ffi-${VERSION}-${OS_NAME}-${ARCH_NAME}"
STAGE_DIR="${OUT_DIR}/${PKG_NAME}"
rm -rf "${STAGE_DIR}"
mkdir -p "${STAGE_DIR}/include" "${STAGE_DIR}/lib/pkgconfig"

cp "${SCRIPT_DIR}/include/lin.h" "${STAGE_DIR}/include/lin.h"
cp "${SCRIPT_DIR}/../../LICENSE" "${STAGE_DIR}/LICENSE"

COPIED_LIBS=0
for cand in \
  "${LIB_DIR}/liblin_ffi.dylib" \
  "${LIB_DIR}/liblin_ffi.so" \
  "${LIB_DIR}/lin_ffi.dll" \
  "${LIB_DIR}/liblin_ffi.a" \
  "${LIB_DIR}/lin_ffi.lib"
do
  if [[ -f "${cand}" ]]; then
    cp "${cand}" "${STAGE_DIR}/lib/"
    COPIED_LIBS=$((COPIED_LIBS + 1))
  fi
done

if [[ "${COPIED_LIBS}" -eq 0 ]]; then
  echo "error: no compiled lin_ffi library artifacts found in ${LIB_DIR}" >&2
  exit 1
fi

sed \
  -e "s|@PREFIX@|${PREFIX}|g" \
  -e "s|@LIBDIR@|\${prefix}/lib|g" \
  -e "s|@INCLUDEDIR@|\${prefix}/include|g" \
  -e "s|@VERSION@|${VERSION}|g" \
  "${SCRIPT_DIR}/lin.pc.in" > "${STAGE_DIR}/lib/pkgconfig/lin.pc"

cp "${STAGE_DIR}/lib/pkgconfig/lin.pc" "${STAGE_DIR}/lin.pc"

(
  cd "${STAGE_DIR}"
  if command -v shasum >/dev/null 2>&1; then
    find include lib lin.pc LICENSE -type f | LC_ALL=C sort | xargs shasum -a 256 > SHA256SUMS
  else
    find include lib lin.pc LICENSE -type f | LC_ALL=C sort | xargs sha256sum > SHA256SUMS
  fi
)

TARBALL="${OUT_DIR}/${PKG_NAME}.tar.gz"
tar -C "${OUT_DIR}" -czf "${TARBALL}" "${PKG_NAME}"
echo "${TARBALL}"
