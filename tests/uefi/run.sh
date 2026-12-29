#!/usr/bin/env bash
# Builds this program, boots it in QEMU on real UEFI firmware (EDK II) and
# checks that it reaches its last line.
#
#   tests/uefi/run.sh [x86_64|aarch64]...      (both by default)
#
# Needs the Rust targets x86_64-unknown-uefi and aarch64-unknown-uefi, QEMU
# and the firmware; on Debian and Ubuntu:
#   apt-get install qemu-system-x86 ovmf qemu-system-arm qemu-efi-aarch64
set -euo pipefail
cd "$(dirname "$0")"

boot() {
    local arch=$1 name qemu code vars dir
    case $arch in
        x86_64)
            name=BOOTX64.EFI
            code=/usr/share/OVMF/OVMF_CODE_4M.fd
            vars=/usr/share/OVMF/OVMF_VARS_4M.fd
            # The random number device gives the firmware random numbers to
            # offer, which std needs for an isolate's hash seed.
            qemu=(qemu-system-x86_64 -machine q35 -device virtio-rng-pci)
            ;;
        aarch64)
            name=BOOTAA64.EFI
            code=/usr/share/AAVMF/AAVMF_CODE.no-secboot.fd
            vars=/usr/share/AAVMF/AAVMF_VARS.fd
            # No random numbers here, to check that a host can do without
            # them by choosing the seed (`Config::fixed_hash_seed`).
            qemu=(qemu-system-aarch64 -machine virt -cpu cortex-a72)
            ;;
        *)
            echo "unknown architecture '$arch' (x86_64 or aarch64)" >&2
            exit 2
            ;;
    esac

    echo "== $arch"
    # (`set -e` is off inside a function whose failure the caller handles.)
    cargo build --release --locked --target "$arch-unknown-uefi" || return 1

    # The disk the firmware boots from, and its own settings, which it writes.
    dir=target/boot-$arch
    rm -rf "$dir"
    mkdir -p "$dir/disk/EFI/BOOT"
    cp -r disk/. "$dir/disk/"
    cp "target/$arch-unknown-uefi/release/orbit-uefi.efi" "$dir/disk/EFI/BOOT/$name"
    cp "$vars" "$dir/vars.fd"

    # The program shuts the machine down when it is done; one that hangs
    # times out.
    local status=0
    timeout 60 "${qemu[@]}" -m 512 -display none -serial stdio -monitor none -net none -no-reboot \
        -drive "if=pflash,format=raw,readonly=on,file=$code" \
        -drive "if=pflash,format=raw,file=$dir/vars.fd" \
        -drive "if=none,id=disk,format=raw,file=fat:rw:$dir/disk" \
        -device virtio-blk-pci,drive=disk \
        </dev/null >"$dir/serial.log" 2>&1 || status=$?

    # The firmware's own output is full of terminal escapes.
    sed 's/\x1b\[[0-9;=?]*[A-Za-z]//g' "$dir/serial.log" | tr -d '\r' | grep -a . | tail -n 25
    if ! grep -aq '^orbit-uefi: passed' <(tr -d '\r' <"$dir/serial.log"); then
        echo "$arch: failed (qemu's exit status was $status)" >&2
        return 1
    fi
    # `print` ends its lines as the console needs, or they would not go back
    # to the left edge of the screen.
    if ! grep -aq $'on the console\r' "$dir/serial.log"; then
        echo "$arch: failed (print ended its line without a carriage return)" >&2
        return 1
    fi
}

if [ $# -eq 0 ]; then
    set -- x86_64 aarch64
fi
failed=0
for arch in "$@"; do
    boot "$arch" || failed=1
done
exit $failed
