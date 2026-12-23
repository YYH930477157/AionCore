#!/usr/bin/env bash
# remote-release.sh against a fake host whose connections fail. Needs neither network nor a host.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

TAG="v0.0.0-test.1"
BIN="${TMP_DIR}/bin"
HOST_HOME="${TMP_DIR}/host"
export HOST_HOME CALLS="${TMP_DIR}/calls" PUBLISHED="${TMP_DIR}/published"
mkdir -p "${BIN}" "${HOST_HOME}/bin" "${HOST_HOME}/dist/${TAG}" "${HOST_HOME}/dist/logs"

# A repository with the tag on its origin, holding the script under test.
git init -q --bare "${TMP_DIR}/origin.git"
git init -q "${TMP_DIR}/repo"
mkdir "${TMP_DIR}/repo/scripts"
cp "${ROOT_DIR}/scripts/remote-release.sh" "${ROOT_DIR}/scripts/remote-build.sh" "${TMP_DIR}/repo/scripts/"
(
  cd "${TMP_DIR}/repo"
  git remote add origin "${TMP_DIR}/origin.git"
  git -c user.name=test -c user.email=test@example.com commit -q --allow-empty -m test
  git tag "${TAG}"
  git push -q origin "${TAG}"
)

# What the host has built.
head -c 300001 /dev/urandom >"${HOST_HOME}/dist/${TAG}/aioncore-${TAG}-x86_64-unknown-linux-gnu.tar.gz"
head -c 200000 /dev/urandom >"${HOST_HOME}/dist/${TAG}/aioncore-${TAG}-x86_64-pc-windows-msvc.zip"
(cd "${HOST_HOME}/dist/${TAG}" && sha256sum aioncore-*.tar.gz aioncore-*.zip >aioncore-checksums.txt)
printf '== done\n== OK\n' >"${HOST_HOME}/dist/logs/${TAG}.log"

# The host: runs the command on the folders above. FAIL says how its connections misbehave.
cat >"${BIN}/ssh" <<'FAKE'
#!/usr/bin/env bash
command="${*: -1}"
seen="${CALLS}/$(printf '%s' "${command}" | cksum | tr -d ' ')"
mkdir -p "${CALLS}"
echo x >>"${seen}"
try="$(wc -l <"${seen}")"
# Starting the build is not retried: a second start would find the first one running.
case "${command}" in
  cat*) cat >/dev/null; exit 0 ;;
  *systemd-run*) exit 0 ;;
esac
case "${FAIL}" in
  refused) ((try > 2)) || exit 255 ;;
  halfway) if ((try == 1)) && [[ "${command}" == tail* ]]; then printf 'half'; exit 0; fi ;;
  always) [[ "${command}" != tail* ]] || exit 255 ;;
esac
bash -c "systemctl() { return 1; }; ${command//\/home\/aionbuild/${HOST_HOME}}"
FAKE

cat >"${BIN}/gh" <<'FAKE'
#!/usr/bin/env bash
case "$1 $2" in
  "release view") exit 1 ;;
  "release create")
    mkdir -p "${PUBLISHED}"
    for file in "${@:4}"; do [[ ! -f "${file}" ]] || cp "${file}" "${PUBLISHED}/"; done
    ;;
esac
FAKE
printf '#!/usr/bin/env bash\n' >"${BIN}/sleep"
printf '#!/usr/bin/env bash\necho Linux\n' >"${BIN}/uname"
chmod +x "${BIN}"/*

run() {
  rm -rf "${CALLS}" "${PUBLISHED}"
  FAIL="$1" PATH="${BIN}:${PATH}" bash "${TMP_DIR}/repo/scripts/remote-release.sh" "${TAG}" \
    </dev/null >"${TMP_DIR}/out" 2>&1
}

for failure in none refused halfway; do
  run "${failure}" || { cat "${TMP_DIR}/out"; echo "expected a release with: ${failure}" >&2; exit 1; }
  diff -r "${HOST_HOME}/dist/${TAG}" "${PUBLISHED}"
done

if run always; then
  echo "expected no release when the archives cannot be downloaded" >&2
  exit 1
fi
grep -q "Could not download" "${TMP_DIR}/out"
[[ ! -e "${PUBLISHED}" ]]

echo "remote-release: ok"
