#!/bin/sh
# Pull the latest image anonymously (the saved ghcr.io login on this server
# belongs to other deploys and may be expired) and restart the container.
set -e
cd "$(dirname "$0")"
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
DOCKER_CONFIG="$T" docker pull -q ghcr.io/outcast1000/viboplr-radio-api:${TAG:-latest}
docker compose up -d
docker image prune -f --filter "label=org.opencontainers.image.source=https://github.com/outcast1000/viboplr-radio-api" >/dev/null
docker compose ps
