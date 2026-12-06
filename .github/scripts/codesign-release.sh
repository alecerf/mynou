#!/usr/bin/env bash
# Signs the release executable with Mynou's code-signing identity, so that
# macOS keeps the privacy permissions a user gave Mynou, such as access to an
# external disk, when an update replaces it.
#
# macOS records the designated requirement of the executable a user allows,
# and later allows any executable that satisfies it. The linker's ad-hoc
# signature makes that requirement one build's code hash, so every update was
# asked again. Signed with this identity, a self-signed certificate, the
# requirement names only the identifier and the certificate, which every
# release shares.
#
# The identity is a secret of the `release` environment, which only version
# tags can use: MYNOU_CODESIGN_P12 holds it as a base64 PKCS#12 archive and
# MYNOU_CODESIGN_PASSWORD the archive's password. Without both, as in pull
# requests, forks and local builds, the executable keeps its ad-hoc signature.
#
# Usage: codesign-release.sh EXECUTABLE [CERTIFICATE_SHA1]
set -euo pipefail
umask 077

binary=$1
# The SHA-1 of the identity's certificate, "Mynou release signing", valid
# until 2046-12-06. Users' permissions follow it: a secret holding another
# identity fails here instead of shipping. Changing it costs every user one
# more approval.
certificate=$(printf '%s' "${2:-7EE5D5B53E3AEFC1E65D52B3380220F353FEB06F}" | tr 'abcdef' 'ABCDEF')
# Permissions also follow this identifier, which never changes either:
# org.mynou is the namespace of Mynou's launchd labels, mynou the executable.
identifier=org.mynou.mynou
expected="identifier \"$identifier\" and certificate leaf = H\"$(printf '%s' "$certificate" | tr 'ABCDEF' 'abcdef')\""

if [ ! -f "$binary" ] || [ -L "$binary" ]; then
  printf '%s is not an ordinary file.\n' "$binary" >&2
  exit 1
fi
case $certificate in
  *[!0-9A-F]* | '') printf 'The certificate SHA-1 must be 40 hexadecimal digits.\n' >&2; exit 1 ;;
esac
[ "${#certificate}" -eq 40 ] || { printf 'The certificate SHA-1 must be 40 hexadecimal digits.\n' >&2; exit 1; }

# The designated requirement macOS records for an executable; codesign shows
# the one an ad-hoc signature implies as a comment.
requirement() {
  codesign --display --requirements - "$1" 2>&1 | sed -n -E 's/^(# )?designated => //p'
}

if [ -z "${MYNOU_CODESIGN_P12:-}" ] && [ -z "${MYNOU_CODESIGN_PASSWORD:-}" ]; then
  message="No code-signing identity: the executable keeps its ad-hoc signature, so macOS will ask again for the permissions it was given."
  if [ "${GITHUB_REF_TYPE:-}" = tag ]; then
    printf '::warning::%s\n' "$message"
  else
    printf '%s\n' "$message"
  fi
  codesign --verify --strict --verbose=2 "$binary"
  printf 'Designated requirement: %s\n' "$(requirement "$binary")"
  exit 0
fi
if [ -z "${MYNOU_CODESIGN_P12:-}" ] || [ -z "${MYNOU_CODESIGN_PASSWORD:-}" ]; then
  printf 'Set both MYNOU_CODESIGN_P12 and MYNOU_CODESIGN_PASSWORD, or neither.\n' >&2
  exit 1
fi

# A temporary keychain, deleted on exit, holds the identity while codesign
# uses it; a random password unlocks it without a prompt.
work=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/mynou-codesign.XXXXXX")
keychain=$work/signing.keychain-db
searched=
cleanup() {
  if [ -n "$searched" ]; then
    # shellcheck disable=SC2086 # the runner's keychain paths have no spaces
    security list-keychains -d user -s $searched || true
  fi
  security delete-keychain "$keychain" 2> /dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT
keychain_password=$(openssl rand -hex 24)
if [ "${GITHUB_ACTIONS:-}" = true ]; then
  printf '::add-mask::%s\n' "$keychain_password"
fi
security create-keychain -p "$keychain_password" "$keychain"
security set-keychain-settings -lut 900 "$keychain"
security unlock-keychain -p "$keychain_password" "$keychain"
printf '%s' "$MYNOU_CODESIGN_P12" | base64 --decode > "$work/identity.p12" ||
  { printf 'MYNOU_CODESIGN_P12 is not base64.\n' >&2; exit 1; }
security import "$work/identity.p12" -k "$keychain" -f pkcs12 -P "$MYNOU_CODESIGN_PASSWORD" \
  -T /usr/bin/codesign > /dev/null ||
  { printf 'Cannot import MYNOU_CODESIGN_P12 with MYNOU_CODESIGN_PASSWORD.\n' >&2; exit 1; }
rm -f "$work/identity.p12"
# Lets codesign use the key without asking.
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$keychain_password" \
  "$keychain" > /dev/null
searched=$(security list-keychains -d user | tr -d '"' | tr '\n' ' ')
# shellcheck disable=SC2086
security list-keychains -d user -s "$keychain" $searched

identities=$(security find-identity -p codesigning "$keychain")
case $identities in
  *" $certificate "*) ;;
  *) printf 'MYNOU_CODESIGN_P12 does not hold the certificate %s.\n' "$certificate" >&2; exit 1 ;;
esac
codesign --force --sign "$certificate" --keychain "$keychain" --identifier "$identifier" \
  --timestamp=none "$binary"

codesign --verify --strict --verbose=2 "$binary"
codesign --display --verbose=2 "$binary" 2>&1
actual=$(requirement "$binary")
printf 'Designated requirement: %s\n' "$actual"
if [ "$actual" != "$expected" ]; then
  printf 'Expected the designated requirement %s\n' "$expected" >&2
  exit 1
fi
codesign --verify --strict -R="$expected" "$binary"
