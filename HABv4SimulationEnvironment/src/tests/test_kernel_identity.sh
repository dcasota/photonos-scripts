#!/bin/bash
# test_kernel_identity.sh - run the linux-mok / linux-esx-mok kernel identity
# check (rpm_kernel_identity_check_sh(), emitted into both specs) against
# fixtures that model a correct package and the iter138 defect.
#
#   test_kernel_identity.sh <test_kernel_identity binary>
#       fixture tests (no root, no rpm needed)
#   test_kernel_identity.sh <binary> --rpm <file.rpm>
#       extract a real kernel RPM and check it; exits 0 only if the payload
#       is the kernel its name-version-release claims
set -u

BIN="${1:?usage: $0 <test_kernel_identity binary> [--rpm file.rpm]}"
shift
WORK=$(mktemp -d "${TMPDIR:-/tmp}/habv4-ki-XXXXXX") || exit 2
trap 'rm -rf -- "$WORK"' EXIT

"$BIN" --dump-check-sh > "$WORK/check.sh" || { echo "cannot dump check fragment" >&2; exit 2; }
# shellcheck source=/dev/null
. "$WORK/check.sh"

if [ "${1:-}" = "--rpm" ]; then
    RPM="${2:?--rpm needs a file}"
    case "$RPM" in /*) ;; *) RPM="$PWD/$RPM" ;; esac
    NVR=$(rpm -qp --nosignature --nodigest --qf '%{NAME} %{VERSION} %{RELEASE}\n' "$RPM") || exit 2
    set -- $NVR
    NAME=$1 VER=$2 REL=$3
    case "$NAME" in
        linux-mok|linux-esx-mok|linux-esx) FLAVOR=esx ;;
        linux) FLAVOR= ;;
        *) echo "not a kernel package: $NAME" >&2; exit 2 ;;
    esac
    KREL="$VER-$REL${FLAVOR:+-$FLAVOR}"
    mkdir -p "$WORK/root"
    (cd "$WORK/root" && rpm2cpio "$RPM" | cpio -idm --quiet --no-absolute-filenames \
        './boot/vmlinuz-*' './boot/System.map-*' './boot/config-*' './boot/*.cfg' './lib/modules/*') || exit 2
    echo "== $NAME-$VER-$REL: claims kernel release $KREL"
    habv4_check_kernel_identity "$WORK/root" "$KREL" "$VER"
    exit $?
fi

PASS=0
FAIL=0

# make_bzimage <file> <kernel release>: minimal x86 bzImage setup header:
# "HdrS" at 0x202, le16 kernel_version = 0x0300 at 0x20e, string at 0x500.
make_bzimage() {
    dd if=/dev/zero of="$1" bs=4096 count=1 2>/dev/null
    printf 'HdrS' | dd of="$1" bs=1 seek=514 conv=notrunc 2>/dev/null
    printf '\000\003' | dd of="$1" bs=1 seek=526 conv=notrunc 2>/dev/null
    printf '%s (root@fixture) #1 SMP PREEMPT_DYNAMIC\000' "$2" | dd of="$1" bs=1 seek=1280 conv=notrunc 2>/dev/null
}

# make_tree <dir> <file release> <image release> <modules release> <config version> <initrd release>
make_tree() {
    local d=$1 frel=$2 irel=$3 mrel=$4 cver=$5 initrel=$6
    mkdir -p "$d/boot" "$d/lib/modules/$mrel/kernel"
    make_bzimage "$d/boot/vmlinuz-$frel" "$irel"
    printf '#\n# Automatically generated file; DO NOT EDIT.\n# Linux/x86 %s Kernel Configuration\n#\n' "$cver" > "$d/boot/config-$frel"
    : > "$d/boot/System.map-$frel"
    printf 'photon_cmdline=init=/lib/systemd/systemd ro loglevel=3\nphoton_linux=vmlinuz-%s\nphoton_initrd=initrd.img-%s\n' \
        "$frel" "$initrel" > "$d/boot/linux-$frel.cfg"
}

expect() {   # expect <pass|fail> <name> <dir> <kernel release> <version> [stderr pattern]
    local want=$1 name=$2 dir=$3 krel=$4 kver=$5 pat=${6:-}
    local out rc
    out=$(habv4_check_kernel_identity "$dir" "$krel" "$kver" 2>&1)
    rc=$?
    if { [ "$want" = pass ] && [ $rc -eq 0 ]; } || \
       { [ "$want" = fail ] && [ $rc -ne 0 ] && { [ -z "$pat" ] || printf '%s\n' "$out" | grep -qF -- "$pat"; }; }; then
        PASS=$((PASS + 1)); echo "ok   - $name"
    else
        FAIL=$((FAIL + 1)); echo "FAIL - $name (rc=$rc)"; printf '%s\n' "$out" | sed 's/^/       /'
    fi
}

K=6.12.109-3.ph5-esx

# 1. a package that is what it claims
make_tree "$WORK/good" "$K" "$K" "$K" 6.12.109 "$K"
expect pass "consistent $K package" "$WORK/good" "$K" 6.12.109

# 2. the iter138 linux-mok-6.12.109-3.ph5 layout: a 6.1.183-esx kernel,
#    6.1.183 config and module tree under 6.12.109-3.ph5-esx file names
make_tree "$WORK/iter138" "$K" 6.1.183-esx 6.1.183-esx 6.1.183 "$K"
expect fail "iter138: 6.1.183-esx image in a $K package" "$WORK/iter138" "$K" 6.12.109 \
    "holds a '6.1.183-esx' kernel, the package claims $K"
expect fail "iter138: module tree 6.1.183-esx" "$WORK/iter138" "$K" 6.12.109 \
    "module tree lib/modules/6.1.183-esx does not belong to kernel $K"
expect fail "iter138: 6.1.183 config" "$WORK/iter138" "$K" 6.12.109 \
    "is a Linux '6.1.183' config, the package claims 6.12.109"

# 3. right kernel, but the boot cfg names an initrd that will not exist
make_tree "$WORK/initrd" "$K" "$K" "$K" 6.12.109 6.1.183-esx
expect fail "photon_initrd names another release" "$WORK/initrd" "$K" 6.12.109 \
    "does not set photon_initrd=initrd.img-$K"

# 4. a second, stale module tree (reused BUILD/ directory)
make_tree "$WORK/stale" "$K" "$K" "$K" 6.12.109 "$K"
mkdir -p "$WORK/stale/lib/modules/6.1.183-esx"
expect fail "stale second module tree" "$WORK/stale" "$K" 6.12.109 "module tree lib/modules/6.1.183-esx"

# 5. a second kernel image
make_tree "$WORK/twoimg" "$K" "$K" "$K" 6.12.109 "$K"
make_bzimage "$WORK/twoimg/boot/vmlinuz-6.1.183-esx" 6.1.183-esx
expect fail "second kernel image" "$WORK/twoimg" "$K" 6.12.109 "unexpected kernel image boot/vmlinuz-6.1.183-esx"

# 6. modules missing entirely
make_tree "$WORK/nomods" "$K" "$K" "$K" 6.12.109 "$K"
rm -rf "$WORK/nomods/lib/modules/$K"
expect fail "no module tree" "$WORK/nomods" "$K" 6.12.109 "lib/modules/$K missing"

# 7. kernel release not of the claimed version
expect fail "release/version mismatch" "$WORK/good" "$K" 6.12.111 "is not a 6.12.111 release"

# 8. unreadable image (not a bzImage, no banner)
make_tree "$WORK/garbage" "$K" "$K" "$K" 6.12.109 "$K"
head -c 4096 /dev/zero > "$WORK/garbage/boot/vmlinuz-$K"
expect fail "unreadable image" "$WORK/garbage" "$K" 6.12.109 "holds a 'unreadable' kernel"

# 9. uncompressed Image (aarch64 style): "Linux version" banner fallback
make_tree "$WORK/image" "$K" "$K" "$K" 6.12.109 "$K"
{ head -c 1024 /dev/zero; printf 'Linux version %s (root@fixture) #1 SMP\n' "$K"; } > "$WORK/image/boot/vmlinuz-$K"
expect pass "uncompressed Image banner" "$WORK/image" "$K" 6.12.109

# 10. Photon's own config header ("### Linux/x86_64 <version> ...", from its
#     confdata format patch) is read like the kernel.org one
make_tree "$WORK/photoncfg" "$K" "$K" "$K" 6.12.109 "$K"
printf '#\n### Automatically generated file; DO NOT EDIT.\n### Linux/x86_64 6.12.109 Kernel Configuration\n#\n' > "$WORK/photoncfg/boot/config-$K"
expect pass "Photon ### config header" "$WORK/photoncfg" "$K" 6.12.109
printf '#\n### Automatically generated file; DO NOT EDIT.\n### Linux/x86_64 6.1.183 Kernel Configuration\n#\n' > "$WORK/photoncfg/boot/config-$K"
expect fail "Photon ### config header, wrong version" "$WORK/photoncfg" "$K" 6.12.109 "is a Linux '6.1.183' config"

echo "test_kernel_identity.sh: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
