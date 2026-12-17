#!/usr/bin/env bash
# Spike S6 (macOS): a full build in an NFS-loopback mount against the same build in a clone copy (WC-T2's build
# ratio, gate 1.2x), and WC-T3's locks on the mount.
#
#   scripts/spike-s6-lazy-build.sh <source-dir> <scratch-dir> <exclude,list> -- <build command...>
#
# <source-dir> is only read. Two clone copies of it are made under <scratch-dir> (top-level entries in <exclude,list>,
# such as .git or target, are left out): `direct` is built in place, `backing` is served by nfs_passthrough and
# built through the mount. Both builds start cold. Run from the repository root, under the heavy lock. Removes only
# what it made under <scratch-dir>.
set -euo pipefail
src="${1:?source directory}"
scratch="${2:?scratch directory}"
excludes="${3:?comma-separated top-level entries to leave out, or none}"
shift 3
[ "${1:-}" = "--" ] && shift
[ $# -gt 0 ] || { echo "a build command is needed after --" >&2; exit 2; }
build=("$@")
port="${S6_PORT:-47112}"

mkdir "$scratch"
scratch="$(cd "$scratch" && pwd -P)"
copy() {
  mkdir "$1"
  for entry in "$src"/* "$src"/.[!.]*; do
    [ -e "$entry" ] || continue
    name="$(basename "$entry")"
    case ",$excludes," in *",$name,"*) continue ;; esac
    cp -c -R "$entry" "$1/$name"
  done
}
copy "$scratch/direct"
copy "$scratch/backing"
mkdir "$scratch/mnt"

cargo build --release -p loom-vcs-fs --features spike-nfs --example nfs_passthrough
target_dir="${CARGO_TARGET_DIR:-target}"
"$target_dir/release/examples/nfs_passthrough" "$scratch/backing" "$port" > "$scratch/server.log" 2>&1 &
server=$!
cleanup() {
  if mount | grep -q " on $scratch/mnt "; then umount "$scratch/mnt"; fi
  if kill -0 "$server" 2>/dev/null; then kill "$server"; fi
}
trap cleanup EXIT
for _ in $(seq 50); do grep -q serving "$scratch/server.log" && break; sleep 0.1; done
/sbin/mount_nfs -o "vers=3,tcp,port=$port,mountport=$port,locallocks,rsize=1048576,wsize=1048576,soft,timeo=600" \
  127.0.0.1:/ "$scratch/mnt"
mount | grep "$scratch/mnt"

echo "== WC-T3 on the mount"
python3 -I scripts/wc-t3-locks.py "$scratch/mnt" || echo "WC-T3: at least one lock check failed on the mount"

timed() {
  local where="$1" start end
  start=$(python3 -I -c 'import time; print(time.monotonic())')
  (cd "$where" && "${build[@]}") > "$scratch/build-$(basename "$where").log" 2>&1
  end=$(python3 -I -c 'import time; print(time.monotonic())')
  python3 -I -c "print(f'{$end - $start:.1f}')"
}
echo "== builds: ${build[*]}"
t_direct="$(timed "$scratch/direct")"
echo "| clone copy | $t_direct s |"
t_nfs="$(timed "$scratch/mnt")"
echo "| NFS-loopback mount | $t_nfs s |"
python3 -I -c "print(f'| ratio (gate 1.2x) | {$t_nfs / $t_direct:.2f}x |')"
echo "private bytes are not measured here; see clone_bench"

umount "$scratch/mnt"
kill "$server"
trap - EXIT
rm -rf "$scratch"
