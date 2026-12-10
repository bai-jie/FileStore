#!/bin/sh
# 在 Docker 里构建前端，并把自包含的 index.html 复制到服务端内嵌的位置。
# 平时 cargo build 不需要它：构建产物已经提交在 crates/web/assets/index.html。
set -e
cd "$(dirname "$0")/ui"
docker run --rm --user "$(id -u):$(id -g)" -e HOME=/tmp -v "$PWD":/app -w /app node:lts \
  sh -c "npm ci --no-audit --no-fund && npm run build"
cp dist/index.html ../../crates/web/assets/index.html
