#!/usr/bin/env bash
# Build reproducible release distribution artifacts for the current host + WASM:
#   - lin-<version>-<os>-<arch>.tar.gz        (CLI binary + README + LICENSE/SECURITY)
#   - lin-c-ffi-<version>-<os>-<arch>.tar.gz  (C99/C11 header, cdylib, staticlib, pkg-config)
#   - lin_py-<version>-py3-none-<plat>.whl    (PEP 427 wheel bundling native liblin_ffi)
#   - lin-wasm-<version>.tar.gz               (wasm32-unknown-unknown binary + .d.ts + package.json)
#   - sbom.cdx.json, provenance.json, SHA256SUMS
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="${1:-${ROOT}/target/release-dist}"
rm -rf "${OUT_DIR}"
mkdir -p "${OUT_DIR}"

VERSION="$(awk -F'"' '/^version = / { print $2; exit }' "${ROOT}/Cargo.toml")"
OS_NAME="$(uname -s | tr '[:upper:]' '[:lower:]')"
ARCH_NAME="$(uname -m)"

echo "==> [1/5] Building release CLI binary (lin ${VERSION} ${OS_NAME}-${ARCH_NAME})"
cargo build --manifest-path "${ROOT}/Cargo.toml" --release --locked --bin lin
CLI_STAGE="${OUT_DIR}/lin-${VERSION}-${OS_NAME}-${ARCH_NAME}"
mkdir -p "${CLI_STAGE}"
cp "${ROOT}/target/release/lin" "${CLI_STAGE}/lin"
cp "${ROOT}/LICENSE" "${ROOT}/README.md" "${ROOT}/CHANGELOG.md" "${ROOT}/SECURITY.md" "${CLI_STAGE}/"
tar -C "${OUT_DIR}" -czf "${OUT_DIR}/lin-${VERSION}-${OS_NAME}-${ARCH_NAME}.tar.gz" "lin-${VERSION}-${OS_NAME}-${ARCH_NAME}"
rm -rf "${CLI_STAGE}"

echo "==> [2/5] Building C99/C11 FFI distribution archive"
cargo build --manifest-path "${ROOT}/bindings/lin-ffi/Cargo.toml" --release --locked
FFI_LIB_DIR="${ROOT}/bindings/lin-ffi/target/release"
C_TARBALL="$(bash "${ROOT}/bindings/lin-ffi/package-c-dist.sh" --out-dir "${OUT_DIR}/c-stage" --lib-dir "${FFI_LIB_DIR}")"
mv "${C_TARBALL}" "${OUT_DIR}/"
rm -rf "${OUT_DIR}/c-stage"

echo "==> [3/5] Building native-bundled PEP 427 Python wheel"
case "${OS_NAME}" in
  darwin) FFI_CDYLIB="${FFI_LIB_DIR}/liblin_ffi.dylib" ;;
  msys*|mingw*|cygwin*) FFI_CDYLIB="${FFI_LIB_DIR}/lin_ffi.dll" ;;
  *) FFI_CDYLIB="${FFI_LIB_DIR}/liblin_ffi.so" ;;
esac
python3 "${ROOT}/bindings/lin-py/build-wheel.py" --out-dir "${OUT_DIR}" --lib-path "${FFI_CDYLIB}" >/dev/null

echo "==> [4/5] Building @lin-db/wasm WebAssembly package"
if rustup target list --installed 2>/dev/null | grep -qx 'wasm32-unknown-unknown'; then
  cargo build --manifest-path "${ROOT}/bindings/lin-wasm/Cargo.toml" --target wasm32-unknown-unknown --release --locked
  WASM_STAGE="${OUT_DIR}/lin-wasm-${VERSION}"
  mkdir -p "${WASM_STAGE}"
  cp "${ROOT}/bindings/lin-wasm/target/wasm32-unknown-unknown/release/lin_wasm.wasm" "${WASM_STAGE}/lin_wasm.wasm"
  cp "${ROOT}/bindings/lin-wasm/lin_wasm.d.ts" "${WASM_STAGE}/lin_wasm.d.ts"
  cp "${ROOT}/bindings/lin-wasm/package.json" "${WASM_STAGE}/package.json"
  cp "${ROOT}/LICENSE" "${WASM_STAGE}/LICENSE"
  tar -C "${OUT_DIR}" -czf "${OUT_DIR}/lin-wasm-${VERSION}.tar.gz" "lin-wasm-${VERSION}"
  rm -rf "${WASM_STAGE}"
fi

echo "==> [5/5] Generating CycloneDX SBOM, provenance receipt, and SHA256SUMS"
ARTIFACT_ARGS=()
for f in "${OUT_DIR}"/*; do
  if [[ -f "$f" ]]; then
    ARTIFACT_ARGS+=(--artifact "$f")
  fi
done
python3 "${ROOT}/scripts/sbom-and-provenance.py" \
  --repo-root "${ROOT}" \
  --output-dir "${OUT_DIR}" \
  "${ARTIFACT_ARGS[@]}" \
  --verify >/dev/null

(
  cd "${OUT_DIR}"
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 *.tar.gz *.whl sbom.cdx.json provenance.json > RELEASE_SHA256SUMS
  else
    sha256sum *.tar.gz *.whl sbom.cdx.json provenance.json > RELEASE_SHA256SUMS
  fi
)

ls -lh "${OUT_DIR}"
