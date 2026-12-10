#!/bin/sh
# 在容器里挂载文件系统，跑 POSIX 一致性测试（pjdfstest）。需要 Docker 和 /dev/fuse。
# 用法：tests/pjdfstest/run.sh        （先 cargo build --release -p filestore-cli）
set -e
here="$(cd "$(dirname "$0")" && pwd)"
root="$here/../.."
docker build -q -t filestore-pjdfstest "$here" >/dev/null
out="$(mktemp -d)"; chmod 777 "$out"
cat > "$out/inner.sh" <<'INNER'
#!/bin/bash
mkdir -p /data/disk1 /mnt/fs
F=/filestore
$F --db /data/fs.db fs create >/dev/null
$F --db /data/fs.db location add d1 --driver local-dir -c path=/data/disk1 >/dev/null
$F --db /data/fs.db mount /mnt/fs --allow-other >/out/mount.log 2>&1 &
sleep 2
cd /mnt/fs
prove -r /pjd/tests > /out/prove.txt 2>&1
INNER
chmod +x "$out/inner.sh"
docker run --rm --device /dev/fuse --cap-add SYS_ADMIN --security-opt apparmor:unconfined \
  -v "$root/target/release/filestore":/filestore:ro -v "$out":/out filestore-pjdfstest /out/inner.sh || true
tail -3 "$out/prove.txt"
echo "完整输出：$out/prove.txt"
