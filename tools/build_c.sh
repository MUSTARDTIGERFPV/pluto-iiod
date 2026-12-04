#!/bin/bash
# cross-build the C pieces for the PlutoSky (armv7 hard-float, board glibc; libiio via dlopen)
set -e
cd "$(dirname "$0")/.."
mkdir -p out
for f in board/*.c; do [ -e "$f" ] && arm-linux-gnueabihf-gcc -O2 -Wall -mfpu=neon -pthread "$f" -o "out/$(basename "${f%.c}")" -ldl; done
ls -la out
