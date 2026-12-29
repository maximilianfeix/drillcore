#!/bin/sh
# Builds the example image and records demo.gif and the screenshots. Needs docker.
set -eu
cd "$(dirname "$0")/../.."
export MSYS_NO_PATHCONV=1
here=$(pwd -W 2> /dev/null || pwd)
docker build -q -t shop:latest docs/demo
docker build -q -t drillcore-bench -f bench/Dockerfile .
docker build -q -t drillcore-vhs - <<'END'
FROM drillcore-bench AS tool
FROM ghcr.io/charmbracelet/vhs:v2.0.1
COPY --from=tool /usr/local/bin/drillcore /usr/local/bin/drillcore
END
docker save shop:latest -o docs/demo/shop.tar
docker run --rm -v "$here:/work" -w /work --entrypoint sh drillcore-vhs -c '
    cp docs/demo/shop.tar /tmp/ && cp docs/demo/demo.tape /tmp/ && mkdir -p /tmp/docs/demo && cd /tmp && vhs demo.tape && cp docs/demo/*.gif docs/demo/*.png /work/docs/demo/'
rm docs/demo/shop.tar
