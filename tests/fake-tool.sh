#!/bin/sh
# Imitates the libimobiledevice tools for cli.rs. The folder $FAKE holds the
# state of the only device: `mode`, `restores` with how the next attempts to
# flash it end, and optionally `locked`, `find-my` and `backup`.

tool=${0##*/}
udid=00008120-0000000000001234
echo "$tool $*" >>"$FAKE/calls"
if [ "$1" = --version ]; then
    echo "$tool 1.0"
    exit 0
fi
mode=$(cat "$FAKE/mode")

fail() {
    echo "ERROR: $1" >&2
    exit 255
}

case "$tool" in
idevice_id)
    [ "$mode" = normal ] && echo "$udid"
    exit 0
    ;;
ideviceinfo)
    [ "$mode" = normal ] || fail "No device found with udid $udid."
    case "$*" in
    *" -s") ;;
    *) [ -e "$FAKE/locked" ] && fail "Could not connect to lockdownd: Password protected (-17)" ;;
    esac
    case "$*" in
    *IsAssociated*) cat "$FAKE/find-my" ;;
    *" -k "*) echo 80 ;;
    *) cat "$FAKE/info" ;;
    esac
    ;;
irecovery)
    [ "$mode" = recovery ] || fail "Unable to connect to device"
    case "$*" in
    *-q) cat "$FAKE/recovery-info" ;;
    *-n) echo normal >"$FAKE/mode" ;;
    esac
    ;;
ideviceenterrecovery)
    echo recovery >"$FAKE/mode"
    ;;
idevicebackup2)
    # ... backup <folder>
    for folder; do :; done
    mkdir -p "$folder/$udid"
    cp "$FAKE/backup" "$folder/$udid/Status.plist"
    [ -e "$FAKE/backup-output" ] && cat "$FAKE/backup-output"
    exit 0
    ;;
idevicerestore)
    end=$(head -n 1 "$FAKE/restores")
    sed 1d "$FAKE/restores" >"$FAKE/restores.new"
    mv "$FAKE/restores.new" "$FAKE/restores"
    echo recovery >"$FAKE/mode"
    echo "Found device in Recovery mode"
    case "$end" in
    refused)
        fail "TSS server returned: STATUS=94&MESSAGE=This device isn't eligible for the requested build."
        ;;
    esac
    echo "About to restore device..."
    case "$end" in
    finished)
        echo "Sending filesystem now..."
        printf 'Sending:  50.0%%\rSending: 100.0%%\r\n'
        echo "Status: Restore Finished"
        echo normal >"$FAKE/mode"
        echo "DONE"
        ;;
    # the real tool says and returns the same after it was interrupted
    interrupted) echo "DONE" ;;
    # newer versions write errors only into a log file
    unplugged)
        echo "20:45:10.312   <Error> Could not read data (-4). Aborting." >"restore_1234_$$.log"
        exit 255
        ;;
    endless)
        trap 'echo stopped >"$FAKE/stopped"; echo DONE; exit 0' TERM
        echo $$ >"$FAKE/pid"
        while [ ! -e "$FAKE/enough" ]; do sleep 0.1; done
        ;;
    esac
    ;;
esac
