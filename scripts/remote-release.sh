#!/usr/bin/env bash
# Build an AionCore release on a remote Linux host and publish it to GitHub Releases.
#
# Usage: scripts/remote-release.sh <tag> [--test]
#
# The tag must already be pushed to origin. The host builds the Windows x64 and
# Linux x64 archives with scripts/remote-build.sh, keeping its cargo target dir
# warm between releases, so only crates that changed since the last release are
# recompiled. `--test` runs the workspace tests on the host first. The archives
# then pass scripts/check-upgrade.sh and are published from this machine with
# the local gh login, so the host holds no GitHub credentials.
#
# Environment:
#   AIONCORE_BUILD_HOST  ssh alias of the build host (default: perf)
#   AIONCORE_BUILD_USER  unprivileged build account on the host (default: aionbuild)
#   AIONCORE_UPGRADE_FROM  release tags whose databases the build must open
#                          (space separated; default: the latest published release)
#
# One-time host setup: a Rust toolchain matching rust-toolchain.toml, cargo-xwin,
# cargo-nextest, clang/lld, zip, and a clone of this repo at ~/AionCore for the
# build account.
set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 || ( $# -eq 2 && "$2" != "--test" ) ]]; then
  echo "Usage: $0 <tag> [--test]" >&2
  exit 2
fi

tag="$1"
test_flag="${2:-}"
host="${AIONCORE_BUILD_HOST:-perf}"
user="${AIONCORE_BUILD_USER:-aionbuild}"
script_dir="$(cd "$(dirname "$0")" && pwd)"
home="/home/${user}"
unit="aion-build"
log="${home}/dist/logs/${tag}.log"

if [[ ! "${tag}" =~ ^v[0-9A-Za-z.+-]+$ ]]; then
  echo "Invalid tag: ${tag}" >&2
  exit 2
fi

origin_url="$(git -C "${script_dir}" remote get-url origin)"
repo="$(sed -E 's#^(https://github.com/|git@github.com:)##; s#\.git$##' <<<"${origin_url}")"

if ! git -C "${script_dir}" ls-remote --exit-code --tags origin "refs/tags/${tag}" >/dev/null; then
  echo "Tag ${tag} is not on origin; push it first." >&2
  exit 1
fi

# The host sometimes closes a connection, so everything that may safely run twice is retried.
tries=6
remote() {
  ssh -n -o ConnectTimeout=20 -o ServerAliveInterval=15 "${host}" "$1"
}

# Run a command again when the connection failed: ssh reports that as 255 and passes on any other
# status of the command itself.
retry_remote() {
  local try status
  for ((try = 1; try <= tries; try++)); do
    status=0
    remote "$1" || status=$?
    ((status == 255)) || return "${status}"
    sleep $((try * 2))
  done
  echo "The connection to ${host} keeps failing." >&2
  return 255
}

# Fetch bytes [offset, offset + length) of an archive, from the start on every try. A connection
# closed halfway can still look like a success, so the length decides.
fetch_range() {
  local name="$1" offset="$2" length="$3" part="$4" try
  for ((try = 1; try <= tries; try++)); do
    remote "tail -c +$((offset + 1)) ${home}/dist/${tag}/${name} | head -c ${length}" >"${part}" || true
    [[ "$(stat -c '%s' "${part}")" != "${length}" ]] || return 0
    sleep $((try * 2))
  done
  echo "Could not download ${name} from byte ${offset}." >&2
  return 1
}

echo "Building ${tag} on ${host}..."
ssh "${host}" "cat > ${home}/bin/aion-build.sh && chmod 755 ${home}/bin/aion-build.sh \
  && chown ${user}: ${home}/bin/aion-build.sh" <"${script_dir}/remote-build.sh"

# Run as a transient unit so the build survives a dropped ssh session, and cap
# it so it cannot starve the other services on the host.
ssh "${host}" "systemctl is-active -q ${unit} && { echo 'Another build is running.' >&2; exit 1; }
  systemd-run --quiet --unit=${unit} --collect --uid=${user} --gid=${user} \
    -p MemoryHigh=10G -p MemoryMax=12G -p CPUWeight=20 -p IOWeight=20 -p Nice=10 \
    -p WorkingDirectory=${home} \
    bash -lc '${home}/bin/aion-build.sh ${tag} ${test_flag} > ${log} 2>&1'"
retry_remote "while systemctl is-active -q ${unit}; do sleep 10; done
  grep '^== ' ${log}
  tail -n 1 ${log} | grep -qx '== OK' || { tail -n 40 ${log}; exit 1; }"

# Pull the archives back in parallel byte ranges: a single ssh stream from the
# host can be several times slower than the link allows.
dist="$(mktemp -d)"
upgrade="$(mktemp -d)"
trap 'rm -rf "${dist}" "${upgrade}"' EXIT
# The connections start one after another because the host refuses a burst of them.
streams=6
sizes="$(retry_remote "cd ${home}/dist/${tag} && stat -c '%s %n' aioncore-*")"
while read -r size name; do
  chunk=$(( (size + streams - 1) / streams ))
  pids=()
  parts=()
  for ((offset = 0; offset < size; offset += chunk)); do
    part="${dist}/${name}.part${#parts[@]}"
    length=$((size - offset < chunk ? size - offset : chunk))
    fetch_range "${name}" "${offset}" "${length}" "${part}" &
    pids+=("$!")
    parts+=("${part}")
    sleep 0.7
  done
  # Let all of them end before giving up: they write to the folder that is removed on exit.
  failed=0
  for pid in "${pids[@]}"; do wait "${pid}" || failed=1; done
  ((failed == 0)) || exit 1
  cat "${parts[@]}" >"${dist}/${name}"
  rm -f "${parts[@]}"
  echo "Downloaded ${name}"
done <<<"${sizes}"
(cd "${dist}" && sha256sum -c --quiet aioncore-checksums.txt)

# Refuse to publish a build that cannot open the databases earlier releases made.
case "$(uname -s)" in
  MINGW* | MSYS*)
    unzip -q "${dist}"/*-x86_64-pc-windows-msvc.zip -d "${upgrade}/new"
    previous_tags="${AIONCORE_UPGRADE_FROM:-$(gh release list --repo "${repo}" --exclude-drafts --limit 20 \
      --json tagName -q '.[].tagName' | grep -vx "${tag}" | head -n 1)}"
    for previous in ${previous_tags}; do
      echo "Checking the upgrade from ${previous}..."
      gh release download "${previous}" --repo "${repo}" --pattern '*x86_64-pc-windows-msvc.zip' --dir "${upgrade}/${previous}"
      unzip -q "${upgrade}/${previous}"/*.zip -d "${upgrade}/${previous}"
      "${script_dir}/check-upgrade.sh" "${upgrade}/${previous}/aioncore.exe" "${upgrade}/new/aioncore.exe"
    done
    ;;
  *)
    echo "Skipping the upgrade check: it runs the Windows backend." >&2
    ;;
esac

if gh release view "${tag}" --repo "${repo}" >/dev/null 2>&1; then
  gh release upload "${tag}" "${dist}"/* --repo "${repo}" --clobber
else
  gh release create "${tag}" "${dist}"/* --repo "${repo}" --title "${tag}" --generate-notes --verify-tag
fi
echo "Published https://github.com/${repo}/releases/tag/${tag}"
