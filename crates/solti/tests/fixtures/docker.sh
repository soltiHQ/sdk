#!/bin/sh
set -eu
cd "$TEST_DIR"
case "$2" in
    create) echo 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef ;;
    start) ;;
    inspect) echo exited:0 ;;
    rm)
        : > removing
        while [ ! -f release ]; do /bin/sleep 0.01; done
        [ ! -f fail ] || exit 1
        : > removed ;;
    *) exit 2 ;;
esac
