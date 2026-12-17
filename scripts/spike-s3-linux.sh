#!/usr/bin/env bash
# Spike S3: working-copy clones on Linux (btrfs, XFS, ext4 with an overlay for caches). NEEDS A REAL LINUX MACHINE.
#
# Run on a Linux box with a scratch disk you own:
#   scripts/spike-s3-linux.sh <seed-dir> <scratch-dir-on-the-fs-under-test>
# It reads <seed-dir> only, writes only under <scratch-dir>, and removes only what it created there.
set -euo pipefail
seed="${1:?seed directory}"
scratch="${2:?scratch directory on the file system under test}"
mkdir -p "$scratch"
run="$scratch/s3-$$"
mkdir "$run"
fstype="$(stat -f -c %T "$scratch")"
echo "file system: $fstype; kernel $(uname -r); cores $(nproc)"

cargo build --release -p loom-vcs-core --example clone_bench
bench="target/release/examples/clone_bench"

case "$fstype" in
  btrfs)
    # The seed must be a subvolume for constant-time snapshots.
    btrfs subvolume create "$run/seed"
    cp -a --reflink=always "$seed/." "$run/seed/"
    "$bench" "$run/seed" "$run/out"
    # Unprivileged snapshot removal needs user_subvol_rm_allowed; record whether it works here.
    btrfs subvolume snapshot "$run/seed" "$run/snap"
    if btrfs subvolume delete "$run/snap" 2>/dev/null; then echo "unprivileged subvolume delete: yes"; else echo "unprivileged subvolume delete: no (needs user_subvol_rm_allowed)"; fi
    ;;
  xfs|bcachefs)
    "$bench" "$seed" "$run/out"
    ;;
  ext2/ext3|ext4|*)
    # No reflinks: tracked files are copied; caches come from a read-only lower layer in the session's namespace.
    "$bench" "$seed" "$run/out"
    if command -v bwrap >/dev/null && [ -d "$seed/node_modules" ]; then
      mkdir -p "$run/wc/node_modules"
      start=$(date +%s.%N)
      bwrap --dev-bind / / --overlay-src "$seed/node_modules" --tmp-overlay "$run/wc/node_modules" \
        sh -c 'ls node_modules >/dev/null; touch node_modules/.write-test' --chdir "$run/wc" || echo "overlay in bwrap failed (needs bubblewrap >= 0.11 and unprivileged user namespaces)"
      end=$(date +%s.%N)
      echo "| overlay (bwrap --tmp-overlay) | mount and first write | $(echo "$end - $start" | bc) s |"
      test ! -e "$seed/node_modules/.write-test" && echo "seed untouched by overlay writes: yes"
    else
      echo "bubblewrap or a node_modules seed missing: overlay not measured"
    fi
    ;;
esac
rm -rf "$run"
