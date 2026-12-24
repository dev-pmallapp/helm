#!/usr/bin/env bash
# Cross-build static aarch64 lmbench3 with host clang + an Alpine musl sysroot.
#
# Usage: build-lmbench.sh [OUT_DIR]       (default: <main checkout>/tmp/bench)
#
# Fetches the pinned lmbench-3.0-a9 tarball (SourceForge) and Alpine v3.25
# aarch64 packages (musl, musl-dev, linux-headers, libtirpc, compiler-rt), unpacks the
# packages into OUT_DIR/cache/sysroot-aarch64, and builds with
#   clang --target=aarch64-linux-musl --sysroot=... -static -fuse-ld=lld
# Writes OUT_DIR/lmbench/bin/<benchmark>. Needs clang, ld.lld, llvm-ar, make,
# curl, tar. No root; nothing third-party is committed (OUT_DIR is gitignored).
set -euo pipefail

LMBENCH_URL=https://downloads.sourceforge.net/project/lmbench/development/lmbench-3.0-a9/lmbench-3.0-a9.tgz
LMBENCH_SHA=cbd5777d15f44eab7666dcac418054c3c09df99826961a397d9acf43d8a2a551
ALPINE=https://dl-cdn.alpinelinux.org/alpine/v3.25
# repo/name-version sha256
APKS=(
  "main/musl-1.2.6-r7 1940044c6e276d36caa76b930eed6b091509c0e016c8bad63ca7f39937bc25ec"
  "main/musl-dev-1.2.6-r7 65ae46cabebe8c72e99a81ffcdff53529b4850877dc362e4571f4879e9693cd7"
  "main/linux-headers-7.2.1-r0 cd00f781bfefe8d3d54c68231392e7c3d73adeb9bfa6c18a78ff6f9cb0f7f04c"
  "main/libtirpc-dev-1.3.5-r1 88ce2d9d913be58e9f0d7229ab136dc8bd962a35eb7611f956ba89149c84ac8e"
  "main/libtirpc-static-1.3.5-r1 421d733e8cb30d97746459c9c27f9313bf809a637a44ffca375902743d844fbe"
  "main/compiler-rt-23.1.6-r0 0b50528abb528635135e91d184bbe7e5a633cea42e5d3399dfb6d261c624c382"
)
RT_DIR=usr/lib/llvm23/lib/clang/23/lib/aarch64-alpine-linux-musl

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
if [ $# -ge 1 ]; then
  out=$1
else
  common=$(git -C "$here" rev-parse --path-format=absolute --git-common-dir)
  out=$(dirname "$common")/tmp/bench
fi
mkdir -p "$out/cache/dl"
out=$(cd "$out" && pwd)
dl=$out/cache/dl
sysroot=$out/cache/sysroot-aarch64

for t in clang ld.lld llvm-ar make curl tar; do
  command -v "$t" >/dev/null || { echo "missing host tool: $t" >&2; exit 1; }
done

fetch() { # url file sha
  local f=$dl/$2
  if [ -f "$f" ] && echo "$3  $f" | sha256sum -c --status; then return; fi
  echo "fetching $1"
  curl -fsSL -o "$f.part" "$1"
  echo "$3  $f.part" | sha256sum -c --status || { echo "sha256 mismatch for $2" >&2; rm -f "$f.part"; exit 1; }
  mv "$f.part" "$f"
}

fetch "$LMBENCH_URL" lmbench-3.0-a9.tgz "$LMBENCH_SHA"
rm -rf "$sysroot.new"; mkdir -p "$sysroot.new"
for e in "${APKS[@]}"; do
  set -- $e
  fetch "$ALPINE/${1%%/*}/aarch64/${1##*/}.apk" "${1##*/}.apk" "$2"
  tar xzf "$dl/${1##*/}.apk" -C "$sysroot.new" --exclude='.PKGINFO' --exclude='.SIGN*' --exclude='.post-*' 2>/dev/null
done
rm -rf "$sysroot"; mv "$sysroot.new" "$sysroot"
rt=$sysroot/$RT_DIR
[ -f "$rt/libclang_rt.builtins-aarch64.a" ] || { echo "compiler-rt builtins missing" >&2; exit 1; }

# Source tree, rebuilt from scratch each run.
src=$out/lmbench/src-tree
rm -rf "$out/lmbench"; mkdir -p "$out/lmbench"
tar xzf "$dl/lmbench-3.0-a9.tgz" -C "$out/lmbench"
mv "$out/lmbench/lmbench-3.0-a9" "$src"
chmod +x "$src"/scripts/*

# lmbench's own scripts probe the host; bypass them by giving scripts/build
# the compiler, OS name and flags directly. The sources are K&R-era C.
CC="clang --target=aarch64-linux-musl --sysroot=$sysroot -static -fuse-ld=lld -rtlib=compiler-rt -resource-dir=$sysroot/usr/lib/llvm23/lib/clang/23 -std=gnu89 -w -Wno-error -Wno-implicit-int -Wno-implicit-function-declaration -I$sysroot/usr/include/tirpc -D_GNU_SOURCE -DHAVE_socklen_t -DHAVE_uint -DHAVE_uint64_t -DHAVE_int64_t"
OS=aarch64-linux-musl
# 'make' with the lmbench Makefile's shell-expanded CC/OS would re-probe, so
# pass them on the command line.
cd "$src/src"
mkdir -p "../bin/$OS"
rc=0
make -k CC="$CC" OS="$OS" AR=llvm-ar O=../bin/$OS CFLAGS=-O LDLIBS="-ltirpc-nokrb -lm" "../bin/$OS/lmbench.a" >"$out/lmbench/build.log" 2>&1 || rc=$?
exes=$(sed -n '/^EXES *=/,/^OPT_EXES/p' Makefile | tr -d '\\' | tr ' \t' '\n\n' | sed -n 's|^\$O/||p' | sort -u)
built=(); skipped=()
for e in $exes; do
  if make CC="$CC" OS="$OS" AR=llvm-ar O=../bin/$OS CFLAGS=-O LDLIBS="-ltirpc-nokrb -lm" "../bin/$OS/$e" >>"$out/lmbench/build.log" 2>&1; then
    built+=("$e")
  else
    skipped+=("$e")
  fi
done
mkdir -p "$out/lmbench/bin"
for e in "${built[@]}"; do cp "../bin/$OS/$e" "$out/lmbench/bin/$e"; done
echo "built ${#built[@]}: ${built[*]}"
echo "left out ${#skipped[@]}: ${skipped[*]:-none} (see $out/lmbench/build.log)"
