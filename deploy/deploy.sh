#!/bin/bash
# Build here, deploy to the Unraid NAS: test, build the binary and kit, copy
# it over SSH, run the installer there, and remove the kit from the NAS.
#
#   deploy/deploy.sh [user@host]      (default root@nas)
#   SKIP_TESTS=1 deploy/deploy.sh     skip cargo test
#
# SPDX-License-Identifier: MIT OR Apache-2.0
set -euo pipefail

host="${1:-root@nas}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

if [ "${SKIP_TESTS:-0}" != 1 ]; then
    echo "==> cargo test"
    cargo test --locked --quiet
fi
echo "==> building kit"
kit="$(deploy/make-kit.sh)"
name="$(basename "$kit" .tar.gz)"
echo "    $kit ($(du -h "$kit" | cut -f1))"

echo "==> copying to $host"
remote="$(ssh -o BatchMode=yes "$host" 'mktemp -d /tmp/pingwarden-deploy.XXXXXX')"
scp -q -o BatchMode=yes "$kit" "$kit.sha256" "$host:$remote/"

echo "==> installing on $host"
ssh -o BatchMode=yes "$host" bash -s -- "$remote" "$name" <<'EOF'
set -u
remote="$1"; name="$2"
cd "$remote" \
  && sha256sum -c --quiet "$name.tar.gz.sha256" \
  && tar xzf "$name.tar.gz" --warning=no-timestamp \
  && ASSUME_YES=1 bash "$name/install-on-unraid.sh"
rc=$?
rm -rf "$remote"
exit $rc
EOF
