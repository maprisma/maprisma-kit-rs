#!/usr/bin/env bash
# Optional: free the shared debug build cache of the Maprisma Rust apps.
#
# All Maprisma crates under /mnt/Data/Projects build into one shared cargo
# build-dir (/mnt/Data/Projects/.cargo/config.toml: build-dir =
# "/mnt/Data/Build/cargo"). Its debug/ part only grows; emptying it is safe
# (the next debug build or test run compiles again, slower) but must not
# happen while cargo builds. Release intermediates (release/) and every
# repo's own target/ (final binaries the install scripts use) stay.
#
# Never use a plain `cargo clean` for this: in one repo it wipes the shared
# dir for every repo. `cargo clean -p <pkg>` is fine.
#
#   tools/prune-build.sh          # show the size, change nothing
#   tools/prune-build.sh --yes    # empty <build-dir>/debug when no cargo/rustc runs
#
# MAPRISMA_CARGO_BUILD_DIR overrides the build-dir (default /mnt/Data/Build/cargo).
set -euo pipefail

build_dir=${MAPRISMA_CARGO_BUILD_DIR-/mnt/Data/Build/cargo}
# "/x/link/" would make the symlink test follow the link: drop trailing slashes
while [[ $build_dir == */ ]]; do build_dir=${build_dir%/}; done
if [[ -z $build_dir || $build_dir != /* ]]; then
    echo "Refusing: the build-dir must be an absolute path other than / (got '${MAPRISMA_CARGO_BUILD_DIR-}')." >&2
    exit 2
fi
target="$build_dir/debug"
lock="$target/.cargo-build-lock"
yes=0
for arg in "$@"; do
    case $arg in
        --yes) yes=1 ;;
        -h | --help) sed -n '2,18s/^# \{0,1\}//p' "$0"; exit 0 ;;
        *) echo "Unknown argument: $arg (use --yes or --help)" >&2; exit 2 ;;
    esac
done

if [[ -L $build_dir || -L $target || -L $lock ]]; then
    echo "Refusing: $build_dir, $target or its .cargo-build-lock is a symlink." >&2
    exit 1
fi
if [[ ! -d $target ]]; then
    echo "Nothing to prune: $target does not exist."
    exit 0
fi

# Prints the pids of cargo and the compilers it starts (rust-analyzer's checks run cargo too).
# pgrep: 0 = found, 1 = none; anything else (error, not installed) means "cannot tell" -> refuse.
running() {
    local out status=0
    out=$(pgrep -u "$(id -u)" -x 'cargo|rustc|clippy-driver|rustdoc') || status=$?
    if ((status > 1)); then
        echo "Not removing: cannot check for running cargo/rustc (pgrep failed with $status)." >&2
        exit 1
    fi
    printf '%s' "$out" | tr '\n' ' '  # $(...) already dropped the last newline
}

if ! size=$(du -sh -- "$target" 2>/dev/null | cut -f1) || [[ -z $size ]]; then
    size="size unknown (du failed)"
fi
echo "$target: $size"

busy=$(running)
if [[ -n $busy ]]; then
    echo "Not removing: cargo/rustc is running (pids: $busy)." >&2
    exit 1
fi
if [[ $yes -ne 1 ]]; then
    echo "Dry run. Add --yes to empty it (only while no cargo/rustc runs)."
    exit 0
fi

# Hold cargo's own build lock while deleting, and keep the lock file itself: a
# cargo that starts now opens the same (locked) file and waits until we are done.
exec 9>>"$lock"
if ! flock -n 9; then
    echo "Not removing: a cargo build holds $lock." >&2
    exit 1
fi
busy=$(running)
if [[ -n $busy ]]; then
    echo "Not removing: cargo/rustc started meanwhile (pids: $busy)." >&2
    exit 1
fi
find "$target" -mindepth 1 -maxdepth 1 ! -name .cargo-build-lock -exec rm -rf --one-file-system -- {} +
echo "Emptied $target ($size); kept .cargo-build-lock."
