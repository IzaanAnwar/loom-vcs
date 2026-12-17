#!/usr/bin/env bash
# Spike S7: how much a second working copy of a Rust workspace rebuilds, by path strategy. Sets CC-T1's Cargo figure.
#
#   scripts/spike-s7-cargo-slots.sh <rust-workspace> <scratch-dir> [cargo args...]
#
# <rust-workspace> is only read; its top-level `target` and `.git` are left out of every copy. Measures:
#   cold      first build of copy 1 at slots/1
#   noop      the same build again in copy 1 (the gate's baseline)
#   moved     copy 2 at a new path with copy 1's target/ cloned in (what a fresh working copy at a fresh path costs)
#   slot      copy 1's sources replaced by a fresh clone of the same commit at the same path, target/ kept (macOS
#             slots: a new copy lands at a path whose target/ is warm)
#   bind      on Linux with bubblewrap: copy 2 bind-mounted at one fixed path with copy 1's target/ (the Linux and
#             VM strategy); copy 1 is built at that path first so its fingerprints name it
# Each figure is printed with the gate CC-T1 (second copy <= 110% of noop). Run from anywhere, under the heavy lock.
# Removes only what it made under <scratch-dir>.
set -euo pipefail
src="${1:?rust workspace}"
scratch="${2:?scratch directory}"
shift 2
args=("$@")
[ ${#args[@]} -gt 0 ] || args=(build)

mkdir "$scratch"
scratch="$(cd "$scratch" && pwd -P)"
copy() {
  mkdir -p "$1"
  for entry in "$src"/* "$src"/.[!.]*; do
    [ -e "$entry" ] || continue
    case "$(basename "$entry")" in target|.git) continue ;; esac
    if [ "$(uname -s)" = Darwin ]; then cp -c -R "$entry" "$1/"; else cp -a --reflink=auto "$entry" "$1/"; fi
  done
}
clone_dir() {
  if [ "$(uname -s)" = Darwin ]; then cp -c -R "$1" "$2"; else cp -a --reflink=auto "$1" "$2"; fi
}
now() { python3 -I -c 'import time; print(time.monotonic())'; }
timed() {
  local label="$1" dir="$2" start end
  shift 2
  start=$(now)
  (cd "$dir" && "$@") > "$scratch/$label.log" 2>&1
  end=$(now)
  local secs units
  secs=$(python3 -I -c "print(f'{$end - $start:.1f}')")
  units=$(awk '/^ *Compiling /{n++} END{print n+0}' "$scratch/$label.log")
  echo "$label $secs $units"
}
row() { echo "| $1 | $2 s | $3 crates compiled |"; }

echo "workspace: $src; cargo ${args[*]}; $(cargo --version)"
copy "$scratch/slots/1"
read -r _ cold cold_n < <(timed cold "$scratch/slots/1" cargo "${args[@]}")
row cold "$cold" "$cold_n"
read -r _ noop noop_n < <(timed noop "$scratch/slots/1" cargo "${args[@]}")
row noop "$noop" "$noop_n"

copy "$scratch/fresh/2"
clone_dir "$scratch/slots/1/target" "$scratch/fresh/2/target"
read -r _ moved moved_n < <(timed moved "$scratch/fresh/2" cargo "${args[@]}")
row "moved (new path, warm target cloned)" "$moved" "$moved_n"

# A slot keeps its target/ and gets a fresh clone of the sources. Clones keep the seed's mtimes, which is what
# Cargo's fingerprints compare for path dependencies.
mv "$scratch/slots/1/target" "$scratch/slot-target"
mv "$scratch/slots/1" "$scratch/closed-1"
copy "$scratch/slots/1"
mv "$scratch/slot-target" "$scratch/slots/1/target"
read -r _ slot slot_n < <(timed slot "$scratch/slots/1" cargo "${args[@]}")
row "slot (same path, fresh sources, kept target)" "$slot" "$slot_n"

python3 -I -c "
noop = $noop
for name, t in [('moved', $moved), ('slot', $slot)]:
    print(f'| {name} / noop | {t / noop:.2f}x | gate 1.10x: {\"pass\" if t <= 1.10 * noop else \"fail\"} |')
"

if [ "$(uname -s)" = Linux ] && command -v bwrap >/dev/null; then
  copy "$scratch/bind/1"
  copy "$scratch/bind/2"
  # The fixed path must already exist on the host for bwrap to mount over it; the design's /wc is any fixed path.
  fixed="$scratch/wc"
  mkdir "$fixed"
  bw() { bwrap --dev-bind / / --bind "$1" "$fixed" --chdir "$fixed" cargo "${args[@]}"; }
  read -r _ bcold bcold_n < <(timed bind-cold "$scratch" bw "$scratch/bind/1")
  row "bind cold at the fixed path" "$bcold" "$bcold_n"
  read -r _ bnoop bnoop_n < <(timed bind-noop "$scratch" bw "$scratch/bind/1")
  row "bind noop at the fixed path" "$bnoop" "$bnoop_n"
  clone_dir "$scratch/bind/1/target" "$scratch/bind/2/target"
  read -r _ bsecond bsecond_n < <(timed bind-second "$scratch" bw "$scratch/bind/2")
  row "bind second copy at the fixed path, warm target" "$bsecond" "$bsecond_n"
  python3 -I -c "print(f'| bind second / noop | {$bsecond / $bnoop:.2f}x | gate 1.10x: {\"pass\" if $bsecond <= 1.10 * $bnoop else \"fail\"} |')"
fi
rm -rf "$scratch"
