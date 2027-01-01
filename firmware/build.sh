#!/bin/bash
# Builds AetherVM's UEFI firmware in Ubuntu 24.04 (also in WSL): EDK II with Ubuntu's fixes, with
# Secure Boot, AetherVM's logo, and without the SMM that Windows' hypervisor does not offer.
#
#     wsl -d Ubuntu -- bash firmware/build.sh
#
# Needs gcc, g++, make and python3. Downloads about 23 MB into ~/aethervm-firmware, which can be
# deleted afterwards, and installs nothing.
set -e
here=$(cd "$(dirname "$0")" && pwd)
images=$here/../images/firmware
version=2024.02-2ubuntu0.10
site=https://launchpad.net/ubuntu/+archive/primary/+sourcefiles/edk2/$version
work=$HOME/aethervm-firmware
mkdir -p "$work/download" "$work/tools"
cd "$work/download"

cat > checksums <<X
590bbf0244e81e689ce325304c45fe20ac2d5ad9682470e3bc84352e2b1970fd  edk2_$version.debian.tar.xz
3986e42620845cf799ed2cc863fe97603a433e64842e335fe8f4746d9b3b5b21  edk2_2024.02.orig.tar.xz
X
if ! sha256sum --quiet -c checksums 2> /dev/null; then
    curl -fL --remote-name-all "$site/edk2_$version.debian.tar.xz" "$site/edk2_2024.02.orig.tar.xz"
    sha256sum -c checksums
fi
# apt-get checks these against Ubuntu's signed lists.
for package in nasm acpica-tools uuid-dev; do
    ls ${package}_*.deb > /dev/null 2>&1 || apt-get download $package
    dpkg -x ${package}_*.deb ../tools
done

cd "$work"
if [ ! -f source/patched ]; then
    rm -rf source
    mkdir source
    tar xf download/edk2_2024.02.orig.tar.xz -C source --strip-components=1
    tar xf download/edk2_$version.debian.tar.xz -C source
    cd source
    sed 's/#.*//' debian/patches/series | while read -r patch _; do
        [ -z "$patch" ] || patch -p1 -s < "debian/patches/$patch"
    done
    touch patched
fi

cd "$work/source"
cp "$here/logo.bmp" MdeModulePkg/Logo/Logo.bmp
tools=$work/tools/usr
export NASM_PREFIX=$tools/bin/ IASL_PREFIX=$tools/bin/ PYTHON3_ENABLE=TRUE PYTHON_COMMAND=python3
export CPATH=$tools/include
# libuuid itself is there; only the name the linker looks for comes from uuid-dev.
mkdir -p "$work/lib"
ln -sf /usr/lib/x86_64-linux-gnu/libuuid.so.1 "$work/lib/libuuid.so"
export LIBRARY_PATH=$work/lib
threads=${THREADS:-6}
make -s -C BaseTools -j "$threads" > "$work/tools.log" 2>&1 || { tail -40 "$work/tools.log"; exit 1; }
set +e
. ./edksetup.sh > /dev/null
set -e
build -q -n "$threads" -a X64 -t GCC5 -b RELEASE -p OvmfPkg/OvmfPkgX64.dsc \
    -D FD_SIZE_4MB -D TPM2_ENABLE=TRUE -D SECURE_BOOT_ENABLE=TRUE \
    -D CC_MEASUREMENT_ENABLE=TRUE -D NETWORK_HTTP_BOOT_ENABLE=TRUE -D NETWORK_IP6_ENABLE=TRUE \
    -D NETWORK_TLS_ENABLE \
    --pcd 'PcdFirmwareVendor=LAetherVM, EDK II\0' \
    --pcd "PcdFirmwareVersionString=L$version\\0" \
    --pcd 'PcdFirmwareReleaseDateString=L01/01/2027\0'
mkdir -p "$images"
cp Build/OvmfX64/RELEASE_GCC5/FV/OVMF_CODE.fd "$images/aethervm-uefi.fd"
ls -l "$images/aethervm-uefi.fd"
