#!/usr/bin/env bash
# Spike S3: working-copy clones on Linux (btrfs, XFS, ext4), FUSE and bubblewrap. Runs on a real Linux kernel: a
# Linux machine or a VM such as an OrbStack machine (`orb create ubuntu <name>`), never a plain container.
#
#   scripts/spike-s3-linux.sh <work-dir> [entries] [image-mb]
#
# Every file system is a loop-mounted image file of <image-mb> MB (default 400) under <work-dir>, holding a synthetic
# seed of <entries> entries (default 40000). Needs sudo for mkfs, mount and losetup. Writes only under <work-dir> and
# removes only the images, mounts and build output it made there. Run from the repository root.
set -euo pipefail
work="${1:?work directory on the Linux file system}"
entries="${2:-40000}"
image_mb="${3:-400}"
mkdir -p "$work"
work="$(cd "$work" && pwd)"
me="$(id -u):$(id -g)"

echo "kernel $(uname -r); cores $(nproc); memory $(free -m | awk '/Mem:/ {print $2}') MB"
echo "root file system: $(df -h / | tail -1)"
echo "fuse: $(test -c /dev/fuse && echo '/dev/fuse present' || echo 'no /dev/fuse'); fusermount3: $(command -v fusermount3 || echo missing)"
echo "loop devices: $(sudo losetup -f 2>/dev/null || echo 'none available')"
echo "bubblewrap: $(bwrap --version 2>/dev/null || echo missing); unprivileged user namespaces: $(cat /proc/sys/kernel/unprivileged_userns_clone 2>/dev/null || echo 'not restricted by sysctl')"

# Only the file-system crate is built: it has no engine dependency, so this takes seconds and little disk.
CARGO_TARGET_DIR="$work/target" cargo build --release -p loom-vcs-fs --example clone_bench
bench="$work/target/release/examples/clone_bench"

run_fs() {
  local fs="$1" img="$work/$1.img" mnt="$work/mnt-$1"
  truncate -s "${image_mb}M" "$img"
  case "$fs" in
    btrfs) sudo mkfs.btrfs -q -f "$img" ;;
    xfs) sudo mkfs.xfs -q -f -m reflink=1 "$img" ;;
    ext4) sudo mkfs.ext4 -q -F "$img" ;;
  esac
  mkdir -p "$mnt"
  sudo mount -o loop "$img" "$mnt"
  sudo chown "$me" "$mnt"
  echo
  echo "== $fs ($(stat -f -c %T "$mnt")), image ${image_mb} MB"
  if [ "$fs" = btrfs ]; then
    # The seed is a subvolume so the clone is a constant-time snapshot.
    btrfs subvolume create "$mnt/seed" >/dev/null
  fi
  "$bench" seed "$mnt/seed" "$entries"
  df -h "$mnt" | tail -1
  "$bench" wct1 "$mnt/seed" "$mnt/out" 3
  if [ "$fs" = btrfs ]; then
    btrfs subvolume snapshot "$mnt/seed" "$mnt/snap" >/dev/null
    if btrfs subvolume delete "$mnt/snap" >/dev/null 2>&1; then
      echo "unprivileged subvolume delete: yes"
    else
      echo "unprivileged subvolume delete: no (needs user_subvol_rm_allowed); closed copies are archived, never deleted"
      sudo btrfs subvolume delete "$mnt/snap" >/dev/null
    fi
  fi
  if [ "$fs" = ext4 ]; then
    overlay_check "$mnt"
  fi
  sudo umount "$mnt"
  rmdir "$mnt"
  rm -f "$img"
}

# ext4 cannot clone, so caches come from a read-only lower layer with copy-up, in the session's own namespace.
overlay_check() {
  local root="$1" lower="$1/seed" upper_parent="$1/wc"
  mkdir -p "$upper_parent"
  if ! command -v bwrap >/dev/null; then
    echo "bubblewrap missing: overlay not measured"
    return
  fi
  local start end
  start=$(date +%s%N)
  if bwrap --dev-bind / / --overlay-src "$lower" --tmp-overlay "$upper_parent" --chdir "$upper_parent" \
      sh -c 'ls >/dev/null && echo written > .write-test && test -f .write-test'; then
    end=$(date +%s%N)
    echo "| overlay (bwrap --tmp-overlay) | mount, list, first write | $(( (end - start) / 1000000 )) ms |"
  else
    echo "overlay in bwrap failed (needs bubblewrap >= 0.11 and unprivileged user namespaces)"
  fi
  test ! -e "$lower/.write-test" && echo "seed untouched by overlay writes: yes"
}

fuse_check() {
  echo
  echo "== FUSE"
  if ! command -v bindfs >/dev/null; then
    echo "bindfs missing: unprivileged FUSE mount not tried"
    return
  fi
  local src="$work/fuse-src" mnt="$work/fuse-mnt"
  mkdir -p "$src" "$mnt"
  echo hello > "$src/file"
  if bindfs --no-allow-other "$src" "$mnt" 2>&1; then
    echo "unprivileged FUSE mount (bindfs as $(id -un)): yes; read back: $(cat "$mnt/file")"
    if command -v flock >/dev/null; then
      flock -n "$mnt/file" true && echo "flock on the FUSE mount: yes" || echo "flock on the FUSE mount: no"
    fi
    fusermount3 -u "$mnt"
  else
    echo "unprivileged FUSE mount: no"
  fi
  rm -f "$src/file"
  rmdir "$src" "$mnt"
}

for fs in btrfs xfs ext4; do
  run_fs "$fs"
done
fuse_check
rm -rf "$work/target"
