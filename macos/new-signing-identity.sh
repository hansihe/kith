#!/usr/bin/env bash
# Makes the Mac app's signing identity: a self-signed code signing
# certificate and its key, as a password-protected PKCS#12 file. Once.
# Keep the file and its password safe and backed up: builds signed with
# another identity are another app to the Keychain and to macOS's privacy
# settings. docs/releasing.md says where it goes.
#
#   macos/new-signing-identity.sh ~/keys/kith-mac.p12
#
# Asks for the file's password (or takes KITH_MAC_P12_PASSWORD).
set -euo pipefail
out=${1:?usage: macos/new-signing-identity.sh <out.p12>}
if [ -e "$out" ]; then
  echo "$out exists; not overwriting it" >&2
  exit 1
fi
password=${KITH_MAC_P12_PASSWORD:-}
if [ -z "$password" ]; then
  read -rsp "Password for $out: " password && echo
  read -rsp "Again: " again && echo
  [ "$password" = "$again" ] || { echo "they differ" >&2; exit 1; }
fi

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
umask 077
cat > "$dir/cert.cnf" <<'EOF'
[req]
distinguished_name = dn
prompt = no
x509_extensions = ext
[dn]
CN = Kith (self-signed)
[ext]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
subjectKeyIdentifier = hash
EOF
# macOS's LibreSSL: its PKCS#12 files open everywhere (Keychain Access
# included), where OpenSSL 3's need -legacy.
/usr/bin/openssl req -x509 -newkey rsa:3072 -nodes -days 7300 -config "$dir/cert.cnf" \
  -keyout "$dir/key.pem" -out "$dir/cert.pem" 2>/dev/null
KITH_PW=$password /usr/bin/openssl pkcs12 -export -inkey "$dir/key.pem" -in "$dir/cert.pem" \
  -name "Kith (self-signed)" -passout env:KITH_PW -out "$out"

fingerprint=$(/usr/bin/openssl x509 -in "$dir/cert.pem" -noout -fingerprint -sha1 | sed 's/.*=//; s/://g' | tr 'A-F' 'a-f')
echo "Wrote $out"
echo "Certificate SHA-1: $fingerprint (the signatures' designated requirement names it)"
