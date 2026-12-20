#!/bin/sh
# 在开发机上编译静态程序（仅 amd64），传到目标机器上打本地镜像。
# 正式版的多架构镜像由 GitHub Actions 在推送 vX.Y.Z 标签时自动构建发布，见 docker/发布镜像.md。
# 用法：docker/build.sh [ssh 目标]
# 默认目标和私钥写在 docker/build.local（不进版本库），例如：
#   BANRI_HOST=root@docker-host
#   SSH_KEY=$HOME/.ssh/id_ed25519
set -eu
export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."
[ -f docker/build.local ] && . docker/build.local
HOST=${1:-${BANRI_HOST:?用法：docker/build.sh user@host，或在 docker/build.local 里设 BANRI_HOST}}
KEY=${SSH_KEY:-$HOME/.ssh/id_ed25519}
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
TAG=$(git rev-parse --short HEAD)
git diff --quiet HEAD || TAG="$TAG-dirty"
cargo build --release --target x86_64-unknown-linux-musl
TARGET_DIR=$(cargo metadata --format-version 1 --no-deps | sed 's/.*"target_directory":"\([^"]*\)".*/\1/')
CTX=$(mktemp -d)
trap 'rm -rf "$CTX"' EXIT
cp docker/Dockerfile LICENSE "$CTX/"
mkdir -p "$CTX/bin/amd64"
cp "$TARGET_DIR/x86_64-unknown-linux-musl/release/banri" "$CTX/bin/amd64/"
cp /usr/share/zoneinfo/Asia/Tokyo "$CTX/localtime"
REMOTE=/tmp/banri-build-$TAG
ssh -i "$KEY" "$HOST" "rm -rf $REMOTE && mkdir -p $REMOTE"
scp -q -r -i "$KEY" "$CTX"/* "$HOST:$REMOTE/"
# 干净的提交才打版本号标签，防止带着没提交的改动冒充正式版
VTAG=""
case "$TAG" in *-dirty) ;; *) VTAG="-t banri:$VERSION" ;; esac
ssh -i "$KEY" "$HOST" "docker build -q -t banri:$TAG $VTAG -t banri:latest $REMOTE && rm -rf $REMOTE"
echo "镜像 banri:$TAG（版本 $VERSION）已在 $HOST 上打好"
