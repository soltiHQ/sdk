#!/bin/sh
set -eu
cd "$TEST_DIR"
printf '%s\n' "$*" >>calls
[ "$1" = container ] || exit 91
id=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
case "$2" in
    create)
        [ "$3" = --name ] || exit 92
        if [ ! -f attempted-create ]; then
            : >attempted-create
            if [ "$TEST_MODE" = invalid ]; then echo '--bad-id'; exit 0; fi
            if [ "$TEST_MODE" = refused ]; then exit 1; fi
        fi
        if [ "$TEST_MODE" = slow-create ]; then
            echo ready >ready
            /bin/sleep 0.3
        fi
        echo "$id" ;;
    start)
        [ "$3" = --attach ] && [ "$4" = "$id" ] || exit 93
        if [ "$TEST_MODE" = block ]; then
            trap 'echo caught >caught; exit 0' TERM
            /bin/sleep 20 &
            echo ready >ready
            wait
        fi
        echo normal
        echo "hide credential" >&2
        if [ "$TEST_MODE" = bad-status ]; then exit 45; fi
        ;;
    inspect)
        [ "$5" = "$id" ] || exit 94
        if [ "$TEST_MODE" = nonzero ]; then echo exited:24
        elif [ "$TEST_MODE" = bad-status ]; then echo running:0
        else echo exited:0; fi ;;
    stop)
        [ "$4" = "$id" ] || exit 95
        if [ "$TEST_MODE" = bad-status ]; then exit 1; fi
        ;;
    rm)
        [ "$3" = --force ] && [ "$4" = --volumes ] && [ "$5" = "$id" ] || exit 96
        if [ "$TEST_MODE" = leak ]; then exit 99; fi
        if [ "$TEST_MODE" = retry ] && [ ! -f attempted ]; then
            : >attempted
            exit 99
        fi
        echo yes >removed ;;
    *) exit 97 ;;
esac
