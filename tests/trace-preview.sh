#!/bin/bash
# Optional Linux syscall check. Run as the build user with ptrace available.
set -eu
umask 077
test "$(id -u)" -ne 0
dir="$(mktemp -d)"
trap 'rm -rf -- "$dir"' EXIT
mkdir "$dir/10:20:30:40:50:60"
cat > "$dir/policy" <<'TOML'
[[device]]
adapter="102030405060"
peer="223344556688"
classic_type=5
pin_length=0
evidence="Synthetic test device"
TOML
for mode in plan apply devices inspect add; do
    args=("$mode" --hive tests/fixtures/SYSTEM --bluez-dir "$dir" --config "$dir/policy"
          --adapter 102030405060 --device 223344556688 --create)
    if [ "$mode" = apply ]; then args+=(--dry-run); fi
    if [ "$mode" = devices ]; then args=(devices tests/fixtures/SYSTEM); fi
    if [ "$mode" = inspect ]; then args=(inspect --hive tests/fixtures/SYSTEM --bluez-dir "$dir"); fi
    if [ "$mode" = add ]; then args=(add tests/fixtures/SYSTEM 1 --dry-run --bluez-dir "$dir"); fi
    strace -f -qq -e trace=execve,mount,umount2,unshare -o "$dir/$mode.trace" \
        target/debug/bt-bond-sync "${args[@]}" > "$dir/$mode.out" 2> "$dir/$mode.err"
    if grep -Eq '(systemctl|busctl|bluetoothctl|/mount"|/umount"|mount\(|umount2\(|unshare\()' "$dir/$mode.trace"; then
        echo "Unexpected service or mount operation" >&2
        exit 1
    fi
done
cmp "$dir/plan.out" "$dir/apply.out"
cmp "$dir/plan.err" "$dir/apply.err"
echo "Strict previews match. All five fixture commands have zero service, D-Bus or mount operations."
