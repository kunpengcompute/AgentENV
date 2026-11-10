#!/usr/bin/env bash
# Configure the host swap layout AgentENV's vPause expects: disable zswap and
# set up same-priority zram devices as the primary swap tier, with any
# existing lower-priority swapfile kept as overflow.
#
# Why: vPause funnels `process_madvise(MADV_PAGEOUT)` into the swap subsystem.
# One swap area serializes that traffic on a single lock domain (per-device
# si->lock plus zswap's per-device tree and global pool locks). zram removes
# the zswap locks entirely and more devices shard the remaining per-device
# locks further. zswap must be disabled explicitly: mainline zswap (checked on
# 6.6) happily fronts zram devices and would compress every page twice.
#
# Sizing note: the kernel hard-caps swap areas at MAX_SWAPFILES = 32, and
# every zram device joins every NUMA node's per-priority rotation list
# (swap_avail_heads[] + plist_requeue), so devices cannot be bound to a node.
# The useful lever is the device COUNT: --per-node N creates N devices per
# online NUMA node and the script clamps the total to 31, leaving one slot
# for the disk swapfile. Compressed pages are allocated on the writer's local
# node by zsmalloc, so pageout workers already get node-local memory.
#
# Ownership: every device this script activates is recorded in a state file
# (default /run/agentenv/zram-swap.state). zram-swap-teardown.sh only touches
# recorded devices, so zram devices managed by the distribution stay intact.
# Only fully idle devices (disksize = 0) are reused; an initialized-but-idle
# device is treated as foreign and left alone.
#
# Usage:
#   sudo bash scripts/zram-swap-setup.sh [--per-node N] [--size-mib M]
#                                        [--algorithm lz4] [--priority P]
#
# Defaults: 4 devices per NUMA node x 8192 MiB each, lz4, priority 100.
# Budget = per-node count x nodes x size (e.g. 4 nodes -> 16 devices -> 128 GiB).
#
# Cleanup: scripts/zram-swap-teardown.sh (--remove also deletes the devices)

set -euo pipefail

if [[ $EUID -ne 0 ]]; then
    echo "error: this script requires root (run with sudo)" >&2
    exit 1
fi

# Overridable roots so tests can drive the script against fake trees.
SYSFS_ROOT="${AENV_SYSFS_ROOT:-/sys}"
DEV_ROOT="${AENV_DEV_ROOT:-/dev}"
STATE_FILE="${AENV_ZRAM_STATE_FILE:-/run/agentenv/zram-swap.state}"

PER_NODE=4
SIZE_MIB=8192
ALGORITHM=lz4
PRIORITY=100
# MAX_SWAPFILES (5-bit swap type) minus one slot for the disk swapfile.
MAX_AREAS=31

while [[ $# -gt 0 ]]; do
    case "$1" in
        --per-node) PER_NODE="$2"; shift 2 ;;
        --size-mib) SIZE_MIB="$2"; shift 2 ;;
        --algorithm) ALGORITHM="$2"; shift 2 ;;
        --priority) PRIORITY="$2"; shift 2 ;;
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

if ! [[ "$PER_NODE" =~ ^[1-9][0-9]*$ ]] || ! [[ "$SIZE_MIB" =~ ^[1-9][0-9]*$ ]]; then
    echo "error: --per-node and --size-mib must be positive integers" >&2
    exit 1
fi

active_swap() {
    swapon --show=NAME --noheadings 2>/dev/null || true
}

NODES=$(ls "$SYSFS_ROOT/devices/system/node/" 2>/dev/null | grep -c '^node[0-9]*$')
if [[ "$NODES" -eq 0 ]]; then
    NODES=1
fi

WANT=$((PER_NODE * NODES))
if [[ $WANT -gt $MAX_AREAS ]]; then
    WANT=$MAX_AREAS
    echo "note: clamped to $MAX_AREAS devices (kernel MAX_SWAPFILES=32, one slot"
    echo "      reserved for the disk swapfile)"
fi
EXISTING=$(active_swap | wc -l)
LIMIT=$((MAX_AREAS + 1))
if [[ $((WANT + EXISTING)) -gt $LIMIT ]]; then
    WANT=$((LIMIT - EXISTING))
    echo "note: $EXISTING swap area(s) already active; reduced to $WANT new devices"
fi
if [[ $WANT -le 0 ]]; then
    echo "error: no swap-area slots left for zram devices" >&2
    exit 1
fi

# ---------------------------------------------------------------------------
# 1. Disable zswap
# ---------------------------------------------------------------------------
if [[ -w "$SYSFS_ROOT/module/zswap/parameters/enabled" ]]; then
    echo "zswap: disabling"
    echo 0 > "$SYSFS_ROOT/module/zswap/parameters/enabled"
fi
ZSWAP_CMDLINE_NOTE=0
if grep -qE '\bzswap\.enabled=1\b' /proc/cmdline 2>/dev/null; then
    ZSWAP_CMDLINE_NOTE=1
fi

# ---------------------------------------------------------------------------
# 2. Load the zram module with room for the devices
# ---------------------------------------------------------------------------
if [[ ! -d "$SYSFS_ROOT/module/zram" ]]; then
    echo "zram: loading module (num_devices=$WANT)"
    modprobe zram num_devices="$WANT"
elif [[ ! -e "$SYSFS_ROOT/class/zram-control/hot_add" ]]; then
    echo "error: zram is loaded without zram-control; reboot with the module unloaded first" >&2
    exit 1
fi

# ---------------------------------------------------------------------------
# 3. Create and activate the devices, tracking ownership
# ---------------------------------------------------------------------------
# Devices still active from a previous run of this script stay owned; the
# state file is rewritten after every activation so an aborted run leaves an
# accurate record for teardown. Only fully idle devices (disksize = 0) are
# reused; an initialized-but-idle device may belong to the distribution, so
# it is skipped, never reset.

declare -A owned=()
if [[ -f "$STATE_FILE" ]]; then
    while read -r dev; do
        [[ -n "$dev" ]] || continue
        if active_swap | grep -q "^$dev$"; then
            owned["$dev"]=1
        fi
    done < "$STATE_FILE"
fi

write_state() {
    local tmp="$STATE_FILE.tmp"
    mkdir -p "$(dirname "$STATE_FILE")"
    {
        echo "# zram devices activated by zram-swap-setup.sh; teardown only touches these"
        for dev in $(printf '%s\n' "${!owned[@]}" | sort); do
            [[ -n "$dev" ]] && echo "$dev"
        done
    } > "$tmp"
    mv "$tmp" "$STATE_FILE"
}

# zram sysfs writes fail with a bare "write error" while a device is not
# resettable or is held open; name the file and the likely cause instead.
sys_write() {
    if ! printf '%s' "$2" > "$1"; then
        echo "error: writing $1 failed (is the device initialized or held open?)" >&2
        exit 1
    fi
}

created=0
index=0
while [[ $created -lt $WANT ]]; do
    dev="$DEV_ROOT/zram$index"
    if [[ ! -e "$dev" ]]; then
        new_index=$(cat "$SYSFS_ROOT/class/zram-control/hot_add")
        dev="$DEV_ROOT/zram$new_index"
        index=$new_index
    fi
    disk="${dev#$DEV_ROOT/}"
    if [[ ! -e "$SYSFS_ROOT/block/$disk" ]]; then
        index=$((index + 1))
        continue
    fi
    if active_swap | grep -q "^$dev$"; then
        index=$((index + 1))
        continue
    fi
    if [[ "$(cat "$SYSFS_ROOT/block/$disk/disksize")" -ne 0 ]]; then
        echo "note: skipping initialized-but-idle $disk (not ours to reset)"
        index=$((index + 1))
        continue
    fi
    sys_write "$SYSFS_ROOT/block/$disk/comp_algorithm" "$ALGORITHM"
    sys_write "$SYSFS_ROOT/block/$disk/disksize" "$((SIZE_MIB * 1024 * 1024))"
    mkswap "$dev" > /dev/null
    swapon -p "$PRIORITY" "$dev"
    owned["$dev"]=1
    write_state
    echo "zram: activated $dev ($SIZE_MIB MiB, $ALGORITHM, priority $PRIORITY)"
    created=$((created + 1))
    index=$((index + 1))
done

# ---------------------------------------------------------------------------
# 4. Report the resulting layout
# ---------------------------------------------------------------------------
echo
echo "swap layout:"
swapon --show
echo
total_mib=$((created * SIZE_MIB))
echo "zram tier: ${created} x ${SIZE_MIB} MiB = ${total_mib} MiB compressed RAM on ${NODES} NUMA node(s)"
echo "owned devices recorded in $STATE_FILE (teardown only touches those)"
if [[ $ZSWAP_CMDLINE_NOTE -eq 1 ]]; then
    echo "warning: zswap.enabled=1 is on the kernel command line; it will re-enable"
    echo "         zswap on the next boot. Remove it from the bootloader config."
fi
if ! swapon --show=PRIO --noheadings 2>/dev/null | grep -qv "^$PRIORITY$"; then
    echo "note: no lower-priority disk swap found. Keep a low-priority swapfile"
    echo "      (e.g. swapon -p 10) so cold pages overflow to disk instead of"
    echo "      failing when the zram tier fills."
fi
