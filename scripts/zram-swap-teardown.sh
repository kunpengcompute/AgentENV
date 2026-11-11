#!/usr/bin/env bash
# Tear down the zram swap tier created by scripts/zram-swap-setup.sh. By
# default only the devices recorded in the setup state file are touched
# (default /run/agentenv/zram-swap.state), so zram devices managed by the
# distribution stay intact; pass --all to tear down every zram device
# anyway (the pre-state-file behavior). With --remove, devices are
# additionally deleted via zram-control hot_remove instead of being left in
# place. Disk-backed swap areas (swapfiles/partitions) are always left
# untouched. Pages still parked in zram are dropped back to resident memory
# as each device is swapped off, so make sure the host has room before
# running under memory pressure.
#
# Usage:
#   sudo bash scripts/zram-swap-teardown.sh [--remove] [--all]

set -euo pipefail

# Overridable roots so tests can drive the script against fake trees.
SYSFS_ROOT="${AENV_SYSFS_ROOT:-/sys}"
DEV_ROOT="${AENV_DEV_ROOT:-/dev}"
STATE_FILE="${AENV_ZRAM_STATE_FILE:-/run/agentenv/zram-swap.state}"

REMOVE=0
ALL=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --remove) REMOVE=1; shift ;;
        --all) ALL=1; shift ;;
        -h|--help)
            grep '^#' "$0" | tail -n +2 | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "error: unknown argument: $1 (see --help)" >&2
            exit 1
            ;;
    esac
done

if [[ $EUID -ne 0 ]]; then
    echo "error: this script requires root (run with sudo)" >&2
    exit 1
fi

active_swap() {
    swapon --show=NAME --noheadings 2>/dev/null || true
}

# Resolve the device list this run may touch. With --all (or with no state
# file and --all requested) that is every zram swap; otherwise it is exactly
# what setup recorded, and a missing state file is refused rather than
# guessed at.
declare -A targets=()
if [[ $ALL -eq 1 ]]; then
    while read -r dev; do
        [[ -n "$dev" ]] && targets["$dev"]=1
    done < <(active_swap | grep -E "^$DEV_ROOT/zram[0-9]+$" || true)
    # --all also resets initialized-but-idle devices (legacy behavior).
    for zdisk in "$SYSFS_ROOT"/block/zram*; do
        [[ -e "$zdisk/disksize" ]] || continue
        targets["$DEV_ROOT/${zdisk##*/}"]=1
    done
elif [[ -f "$STATE_FILE" ]]; then
    while read -r dev; do
        [[ -n "$dev" ]] || continue
        targets["$dev"]=1
    done < "$STATE_FILE"
else
    echo "error: $STATE_FILE not found, so no zram device is known to be ours." >&2
    echo "       Run zram-swap-setup.sh first, or pass --all to tear down every" >&2
    echo "       zram device (including distribution-managed ones)." >&2
    exit 1
fi

# Swap off active owned zram swaps first: reset and hot_remove refuse while
# in use.
swapped_off=0
for dev in "${!targets[@]}"; do
    if active_swap | grep -q "^$dev$"; then
        echo "zram: swapping off $dev"
        swapoff "$dev"
        swapped_off=$((swapped_off + 1))
    fi
done
if [[ $swapped_off -eq 0 ]]; then
    echo "no active owned zram swap devices"
fi

# Reset initialized owned devices. Idle ones with a stale disksize count too:
# setup's comp_algorithm/disksize writes fail with EBUSY on those otherwise.
for dev in "${!targets[@]}"; do
    disk="${dev#$DEV_ROOT/}"
    zdisk="$SYSFS_ROOT/block/$disk"
    [[ -e "$zdisk/disksize" ]] || continue
    if [[ "$(cat "$zdisk/disksize")" -ne 0 ]]; then
        echo "zram: resetting $disk"
        if ! echo 1 > "$zdisk/reset"; then
            echo "warning: could not reset $disk (held open by another process?)" >&2
        fi
    fi
done

if [[ $REMOVE -eq 1 ]]; then
    if [[ ! -e "$SYSFS_ROOT/class/zram-control/hot_remove" ]]; then
        echo "warning: zram-control/hot_remove unavailable; devices left in place" >&2
    else
        for dev in "${!targets[@]}"; do
            disk="${dev#$DEV_ROOT/}"
            [[ -e "$SYSFS_ROOT/block/$disk" ]] || continue
            echo "zram: removing $disk"
            if ! echo "${disk#zram}" > "$SYSFS_ROOT/class/zram-control/hot_remove"; then
                echo "warning: could not remove $disk (still in use)" >&2
            fi
        done
    fi
fi

if [[ -f "$STATE_FILE" ]]; then
    rm -f "$STATE_FILE"
fi

echo
echo "remaining swap layout:"
swapon --show || true
