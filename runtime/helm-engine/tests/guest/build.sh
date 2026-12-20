#!/bin/sh
# Rebuild the checked-in guest binaries. Needs clang, lld and llvm-objcopy.
set -eu
cd "$(dirname "$0")"
flags="--target=aarch64-none-elf -O2 -ffreestanding -nostdlib -fno-pic
       -mgeneral-regs-only -mno-unaligned-access -fuse-ld=lld -Wl,-s,-z,max-page-size=4096 -T link.ld"
# shellcheck disable=SC2086 # flags are meant to split
clang $flags start.S workload.c -o workload_se.elf
# shellcheck disable=SC2086
clang $flags -DFS start.S workload.c -o workload_fs.elf
llvm-objcopy -O binary workload_fs.elf workload_fs.bin
rm workload_fs.elf
