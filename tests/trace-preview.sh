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
for mode in plan apply; do
    args=("$mode" --hive tests/fixtures/SYSTEM --bluez-dir "$dir" --config "$dir/policy"
          --adapter 102030405060 --device 223344556688 --create)
    if [ "$mode" = apply ]; then args+=(--dry-run); fi
    strace -f -qq -e trace=execve,mount,umount2,unshare -o "$dir/$mode.trace" \
        target/debug/bt-bond-sync "${args[@]}" > "$dir/$mode.out" 2> "$dir/$mode.err"
    if grep -Eq '(systemctl|/mount"|/umount"|mount\(|umount2\(|unshare\()' "$dir/$mode.trace"; then
        echo "Unexpected service or mount operation" >&2
        exit 1
    fi
done
cmp "$dir/plan.out" "$dir/apply.out"
cmp "$dir/plan.err" "$dir/apply.err"
echo "Both previews have identical output and zero service or mount operations."
