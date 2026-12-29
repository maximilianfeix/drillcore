#!/bin/sh
# Measures drillcore against dive and LayerX on two images. Needs docker, about 25 GB of disk space
# and about 20 minutes, most of it for building and saving the images. Results go to bench/results.
# The archives stay in the volume `drillcore-bench` for the next run, remove it with
# `docker volume rm drillcore-bench`. Nothing else should run at the same time.
set -eu
cd "$(dirname "$0")/.."
real=golang:1.27.5-trixie
# Git Bash on Windows would otherwise rewrite the paths in the containers.
export MSYS_NO_PATHCONV=1
here=$(pwd -W 2> /dev/null || pwd)

docker build -q -t drillcore-bench-image -f bench/image.Dockerfile bench
docker pull -q "$real"
docker build -q -t drillcore-bench -f bench/Dockerfile .

in_volume() {
    docker run -i --rm -v drillcore-bench:/data --entrypoint sh drillcore-bench -c "$1"
}
# Written through a container, so that no slow shared folder is involved.
save() {
    in_volume "test -f /data/$2.tar" && return
    docker save "$1" | in_volume "cat > /data/$2.part && mv /data/$2.part /data/$2.tar"
}
save drillcore-bench-image synthetic
save "$real" golang

mkdir -p bench/results
docker run --rm --entrypoint sh drillcore-bench -c '
    grep -m1 "model name" /proc/cpuinfo; echo "threads: $(nproc)"; grep MemTotal /proc/meminfo; uname -sr
    drillcore --version; dive --version; layerx --version; hyperfine --version' > bench/results/system.txt
for name in synthetic golang; do
    docker run --rm -v drillcore-bench:/data -v "$here/bench/results:/results" drillcore-bench "$name"
done
