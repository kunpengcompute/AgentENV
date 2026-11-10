#!/usr/bin/env bash
# Drives zram-swap-setup.sh / zram-swap-teardown.sh against a fake sysfs/dev
# tree with mocked swapon/swapoff/mkswap/modprobe, proving that teardown
# only touches the devices setup recorded: a distribution-managed zram
# device (active, or initialized-but-idle) survives both scripts.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
setup_script="$repo_root/scripts/zram-swap-setup.sh"
teardown_script="$repo_root/scripts/zram-swap-teardown.sh"
tmp_dir="$(mktemp -d)"

if [[ ${EUID} -eq 0 ]]; then
    as_root=()
else
    as_root=(sudo)
fi

cleanup() {
    "${as_root[@]}" rm -rf "$tmp_dir"
}
trap cleanup EXIT

# --- fake tree ---------------------------------------------------------------
sys="$tmp_dir/sys"
dev="$tmp_dir/dev"
bin="$tmp_dir/bin"
state_file="$tmp_dir/run/zram-swap.state"
swap_tracker="$tmp_dir/run/swap-tracker"
mkdir -p "$sys/devices/system/node/node0" "$sys/module/zram" \
    "$sys/class/zram-control" "$dev" "$bin" "$(dirname "$state_file")"

# zram0/zram2: idle (disksize 0). zram1: initialized but idle, as a
# distribution experiment or an aborted foreign run would leave it.
# zram9: active distribution swap.
for z in 0 1 2 9; do
    mkdir -p "$sys/block/zram$z"
    : > "$sys/block/zram$z/reset"
    : > "$dev/zram$z"
done
echo 0 > "$sys/block/zram0/disksize"
echo 4096 > "$sys/block/zram1/disksize"
echo 0 > "$sys/block/zram2/disksize"
echo 4096 > "$sys/block/zram9/disksize"
echo 3 > "$sys/class/zram-control/hot_add"
echo "$dev/zram9" > "$swap_tracker"

# --- mocked commands ---------------------------------------------------------
cat > "$bin/swapon" <<EOF
#!/usr/bin/env bash
tracker="$swap_tracker"
if [[ "\$1" == "--show=NAME" ]]; then
    [[ -f "\$tracker" ]] && cat "\$tracker"
    exit 0
fi
if [[ "\$1" == "--show=PRIO" ]]; then
    [[ -f "\$tracker" ]] && sed 's|.*/zram|100|' "\$tracker"
    exit 0
fi
if [[ "\$1" == "-p" ]]; then
    # swapon -p PRIORITY DEVICE
    echo "\$3" >> "\$tracker"
    exit 0
fi
# Plain swapon / swapon --show table for the reports.
exit 0
EOF
cat > "$bin/swapoff" <<EOF
#!/usr/bin/env bash
tracker="$swap_tracker"
device="\$1"
# grep -v exits 1 when nothing remains; a successful swapoff always exits 0.
grep -v "^\$device\$" "\$tracker" > "\$tracker.tmp" || true
mv "\$tracker.tmp" "\$tracker"
exit 0
EOF
printf '#!/usr/bin/env bash\nexit 0\n' > "$bin/mkswap"
printf '#!/usr/bin/env bash\nexit 0\n' > "$bin/modprobe"
chmod +x "$bin/swapon" "$bin/swapoff" "$bin/mkswap" "$bin/modprobe"

run_script() {
    PATH="$bin:$PATH" \
    AENV_SYSFS_ROOT="$sys" AENV_DEV_ROOT="$dev" AENV_ZRAM_STATE_FILE="$state_file" \
        "${as_root[@]}" bash "$@"
}

failures=0
check() {
    if [[ "$2" == "$3" ]]; then
        echo "ok: $1"
    else
        echo "FAIL: $1 (expected [$3], got [$2])" >&2
        failures=$((failures + 1))
    fi
}

# --- setup: activates the first idle device, never touches foreign ones ------
run_script "$setup_script" --per-node 1 --size-mib 8 > "$tmp_dir/setup.log"

check "setup activated exactly zram0" \
    "$(sort "$swap_tracker" | tr '\n' ' ')" \
    "$dev/zram0 $dev/zram9 "
check "state file records only zram0" \
    "$(grep -v '^#' "$state_file")" \
    "$dev/zram0"
check "foreign idle zram1 was not reset" \
    "$(cat "$sys/block/zram1/reset")" ""
check "foreign idle zram1 keeps its disksize" \
    "$(cat "$sys/block/zram1/disksize")" "4096"

# --- teardown: only the recorded device is touched ---------------------------
run_script "$teardown_script" > "$tmp_dir/teardown.log"

check "zram0 was swapped off" \
    "$(cat "$swap_tracker")" "$dev/zram9"
check "zram0 was reset" "$(cat "$sys/block/zram0/reset")" "1"
check "distro zram9 stays initialized" "$(cat "$sys/block/zram9/disksize")" "4096"
check "distro zram9 was not reset" "$(cat "$sys/block/zram9/reset")" ""
check "state file was removed" "$([[ -f "$state_file" ]] && echo yes || echo no)" "no"

# --- teardown without a state file refuses instead of guessing ----------------
if run_script "$teardown_script" > "$tmp_dir/teardown-refused.log" 2>&1; then
    echo "FAIL: teardown without state file should refuse" >&2
    failures=$((failures + 1))
else
    echo "ok: teardown without state file refuses"
fi
check "refusal keeps distro swap active" "$(cat "$swap_tracker")" "$dev/zram9"

# --- teardown --all is the explicit full-sweep escape hatch -------------------
run_script "$teardown_script" --all > "$tmp_dir/teardown-all.log"
check "--all swaps off every zram device" "$(cat "$swap_tracker")" ""
check "--all resets the distro device" "$(cat "$sys/block/zram9/reset")" "1"

if [[ $failures -ne 0 ]]; then
    echo "$failures check(s) failed" >&2
    exit 1
fi
echo "zram swap scripts verified"
