#!/usr/bin/env bash
# Optional: free the shared debug build cache of the Maprisma Rust apps.
#
# All Maprisma crates under /mnt/Data/Projects build into one shared cargo
# build-dir (/mnt/Data/Projects/.cargo/config.toml: build-dir =
# "/mnt/Data/Build/cargo"). Its debug/ part only grows; deleting it is safe
# (the next debug build or test run compiles again, slower) but must not
# happen while cargo builds. Release intermediates (release/) and every
# repo's own target/ (final binaries the install scripts use) stay.
#
# Never use a plain `cargo clean` for this: in one repo it wipes the shared
# dir for every repo. `cargo clean -p <pkg>` is fine.
#
#   tools/prune-build.sh          # show the size, change nothing
#   tools/prune-build.sh --yes    # remove <build-dir>/debug when no cargo/rustc runs
#
# MAPRISMA_CARGO_BUILD_DIR overrides the build-dir (default /mnt/Data/Build/cargo).
set -euo pipefail

build_dir=${MAPRISMA_CARGO_BUILD_DIR:-/mnt/Data/Build/cargo}
target="$build_dir/debug"
yes=0
for arg in "$@"; do
    case $arg in
        --yes) yes=1 ;;
        -h | --help) sed -n '2,18s/^# \{0,1\}//p' "$0"; exit 0 ;;
        *) echo "Unknown argument: $arg (use --yes or --help)" >&2; exit 2 ;;
    esac
done

if [[ -L $build_dir || -L $target ]]; then
    echo "Refusing: $target or its build-dir is a symlink." >&2
    exit 1
fi
if [[ ! -d $target ]]; then
    echo "Nothing to prune: $target does not exist."
    exit 0
fi

running() {
    # cargo itself, the compilers it starts, and rust-analyzer's cargo check
    pgrep -u "$(id -u)" -x 'cargo|rustc|clippy-driver|rustdoc' || true
}

size=$(du -sh -- "$target" 2>/dev/null | cut -f1)
echo "$target: $size"

busy=$(running)
if [[ -n $busy ]]; then
    echo "Not removing: cargo/rustc is running (pids: $(echo $busy | tr '\n' ' '))." >&2
    exit 1
fi
if [[ $yes -ne 1 ]]; then
    echo "Dry run. Add --yes to remove it (only while no cargo/rustc runs)."
    exit 0
fi

# Hold cargo's own build lock while deleting, so a build that starts now waits.
lock="$target/.cargo-build-lock"
exec 9>>"$lock"
if ! flock -n 9; then
    echo "Not removing: a cargo build holds $lock." >&2
    exit 1
fi
busy=$(running)
if [[ -n $busy ]]; then
    echo "Not removing: cargo/rustc started meanwhile." >&2
    exit 1
fi
rm -rf --one-file-system -- "$target"
echo "Removed $target ($size)."
