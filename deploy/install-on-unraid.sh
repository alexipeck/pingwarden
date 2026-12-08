#!/bin/bash
# Pingwarden: install on an Unraid server from a deploy kit.
#
# Normally run for you by deploy/deploy.sh on the build machine. By hand, as
# root on the NAS, from the unpacked kit:
#   tar xzf pingwarden-deploy-<version>.tar.gz
#   bash pingwarden-deploy-<version>/install-on-unraid.sh
#
# What it does:
#   1. Wraps the prebuilt static binary from the kit in an empty (scratch)
#      image, pingwarden:<version>. Nothing is compiled or pulled here.
#   2. Installs an Unraid user template, my-Pingwarden.xml, pointing at that
#      local image. On a reinstall it only updates the image tag, so settings
#      changed in the Docker tab are kept.
#   3. Creates the container with Unraid's own rebuild_container, exactly as
#      the Docker tab would, so Auto Start, Edit and the WebUI link all work.
# History lives in /mnt/user/appdata/pingwarden and survives reinstalls.
#
# Options (environment variables):
#   NAME=Pingwarden  container and template name
#   AUTOSTART=1      turn on Auto Start for the container (0 leaves it as is)
#   ASSUME_YES=1     do not ask before removing an old non-template container
#
# SPDX-License-Identifier: MIT OR Apache-2.0
set -euo pipefail

KIT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$KIT_DIR/Cargo.toml" | head -n1)"
IMAGE="pingwarden:${VERSION}"
NAME="${NAME:-Pingwarden}"
AUTOSTART="${AUTOSTART:-1}"

DOCKERMAN=/usr/local/emhttp/plugins/dynamix.docker.manager
TEMPLATE="/boot/config/plugins/dockerMan/templates-user/my-${NAME}.xml"
AUTOSTART_FILE=/var/lib/docker/unraid-autostart
ICON_DIRS=(/var/lib/docker/unraid/images /usr/local/emhttp/state/plugins/dynamix.docker.manager/images)

say() { printf '\n==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
confirm() {
    [ "${ASSUME_YES:-0}" = 1 ] && return 0
    read -r -p "$1 [y/N] " ans
    [[ "$ans" =~ ^[Yy] ]]
}

[ "$(id -u)" -eq 0 ] || die "run this as root on the Unraid server"
[ -x "$DOCKERMAN/scripts/rebuild_container" ] || die "this does not look like Unraid (no dockerMan)"
command -v docker >/dev/null || die "docker not found (is the Docker service enabled in Settings -> Docker?)"
docker info >/dev/null 2>&1 || die "docker daemon is not running"
[ -n "$VERSION" ] || die "could not read the version from Cargo.toml"

[ -x "$KIT_DIR/target/x86_64-unknown-linux-musl/release/pingwarden" ] \
    || die "the kit has no prebuilt binary (make it with deploy/make-kit.sh)"

# --- 1. image ---------------------------------------------------------------
say "Creating image $IMAGE (empty base + static binary)"
docker build --quiet --build-arg VERSION="$VERSION" -t "$IMAGE" "$KIT_DIR" >/dev/null
# Make sure the binary runs in the empty image before touching the running
# container. With no server to reach, `healthcheck` exits 1 ("connection
# refused"); a binary that cannot run at all exits 126/127.
rc=0
docker run --rm --network none --entrypoint /pingwarden "$IMAGE" healthcheck >/dev/null 2>&1 || rc=$?
[ "$rc" -le 1 ] || die "the binary does not run in the image (exit $rc)"
echo "image size $(docker image inspect -f '{{.Size}}' "$IMAGE" | numfmt --to=iec)"

# --- 2. template ------------------------------------------------------------
if [ -f "$TEMPLATE" ]; then
    say "Updating the image in $TEMPLATE (other settings kept)"
    sed -i "s|<Repository>[^<]*</Repository>|<Repository>${IMAGE}</Repository>|" "$TEMPLATE"
else
    say "Installing template $TEMPLATE"
    # The published template points at GHCR; this local copy uses the image
    # built above instead.
    sed -e "s|<Name>[^<]*</Name>|<Name>${NAME}</Name>|" \
        -e "s|<Repository>[^<]*</Repository>|<Repository>${IMAGE}</Repository>|" \
        "$KIT_DIR/unraid/pingwarden.xml" > "$TEMPLATE"
fi
# Unraid only downloads the <Icon> URL when no cached icon exists, so seed it.
for d in "${ICON_DIRS[@]}"; do
    install -D -m 0644 "$KIT_DIR/unraid/pingwarden.png" "$d/${NAME}-icon.png"
done

# --- remove a container from the old docker-run installer ---------------------
for old in pingwarden "$NAME"; do
    docker container inspect "$old" >/dev/null 2>&1 || continue
    mgr="$(docker inspect -f '{{index .Config.Labels "net.unraid.docker.managed"}}' "$old")"
    [ "$mgr" = dockerman ] && continue
    echo
    echo "Container '$old' was not created from an Unraid template (Docker tab shows"
    echo "it as 3rd Party). It will be replaced; history in appdata is kept."
    confirm "Remove '$old'?" || die "aborted"
    docker stop -t 15 "$old" >/dev/null || true
    docker rm "$old" >/dev/null
done

# --- 3. create the container the way the Docker tab does ----------------------
if [ "$AUTOSTART" = 1 ] && ! grep -qE "^${NAME}( |$)" "$AUTOSTART_FILE" 2>/dev/null; then
    echo "$NAME" >> "$AUTOSTART_FILE"
fi
say "Creating container $NAME from the template"
# rebuild_container removes any existing $NAME, runs the template's command
# (labelled net.unraid.docker.managed=dockerman), stops it again unless Auto
# Start is on, and removes the previous image if the tag moved.
"$DOCKERMAN/scripts/rebuild_container" "$NAME"
docker container inspect "$NAME" >/dev/null 2>&1 || die "container $NAME was not created"

# --- leave nothing behind -----------------------------------------------------
# Older Pingwarden images that no container uses (rebuild_container does not
# reliably remove the previous one), then the build-cache records of the COPY
# steps. The filter only matches descriptions naming pingwarden; layers the
# current image uses stay in the image store.
current="$(docker image inspect -f '{{.Id}}' "$IMAGE")"
in_use="$(docker ps -aq | xargs -r docker inspect -f '{{.Image}}')"
for id in $(docker images -q --no-trunc --filter label=org.opencontainers.image.title=Pingwarden | sort -u); do
    [ "$id" = "$current" ] && continue
    grep -qx "$id" <<<"$in_use" && continue
    docker image rm "$id" >/dev/null 2>&1 && echo "removed old image ${id:7:12}"
done
docker builder prune -af --filter 'description~=pingwarden' >/dev/null 2>&1 || true
if [ "$(docker inspect -f '{{.State.Running}}' "$NAME")" != true ]; then
    say "Auto Start is off, so $NAME was created but not started"
    exit 0
fi

# --- wait for the healthcheck -------------------------------------------------
say "Waiting for the healthcheck"
status=starting
for _ in $(seq 1 30); do
    sleep 3
    status="$(docker inspect -f '{{.State.Health.Status}}' "$NAME" 2>/dev/null || echo missing)"
    running="$(docker inspect -f '{{.State.Running}}' "$NAME" 2>/dev/null || echo false)"
    [ "$status" = healthy ] && break
    [ "$running" = true ] || break
done
docker logs --tail 20 "$NAME" 2>&1 | sed 's/^/    /'
[ "$status" = healthy ] || die "container is not healthy (status: $status). See: docker logs $NAME"

port="$(docker port "$NAME" 7717/tcp 2>/dev/null | head -n1 | sed 's/.*://')"
ip="$(ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p')"
say "Pingwarden $VERSION is running: http://${ip:-<server-ip>}:${port:-7717}/"
echo "Settings can now be changed in the Docker tab (Pingwarden -> Edit)."
