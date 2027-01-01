#!/bin/sh
# rcS/rcK source this in a subshell. Preserve the stock firmware label step.
/bin/sh /rom/etc/init.d/S25fwlabel.sh "$@" || :

gadget=/sys/kernel/config/usb_gadget/smartvoice
ffs=/dev/usb-ffs/adb

prepare_usb() {
    if [ ! -d /sys/kernel/config/usb_gadget ]; then
        mount -t configfs none /sys/kernel/config || return 1
    fi
    mkdir -p "$gadget/strings/0x409" "$gadget/configs/b.1/strings/0x409" || return 1
    serial=$(devinfo --serial | sed -n 's/^SERIAL=//p')
    echo 0x2207 > "$gadget/idVendor" &&
    echo 0x0006 > "$gadget/idProduct" &&
    echo "${serial:-0123456789ABCDEF}" > "$gadget/strings/0x409/serialnumber" &&
    echo Prestigio > "$gadget/strings/0x409/manufacturer" &&
    echo SmartVoice > "$gadget/strings/0x409/product" &&
    echo 500 > "$gadget/configs/b.1/MaxPower" &&
    echo adb > "$gadget/configs/b.1/strings/0x409/configuration" &&
    mkdir -p "$gadget/functions/ffs.adb" "$ffs" || return 1
    if [ ! -L "$gadget/configs/b.1/ffs.adb" ]; then
        ln -s "$gadget/functions/ffs.adb" "$gadget/configs/b.1/ffs.adb" || return 1
    fi
    [ -e "$ffs/ep0" ] || mount -t functionfs adb "$ffs"
}

case "$1" in
    start)
        pidof adbd >/dev/null && exit 0
        # adbd also listens on TCP, even if USB setup is unavailable.
        prepare_usb || echo "SmartVoice: USB ADB setup failed" >&2
        /usr/bin/adbd &
        [ -e "$ffs/ep0" ] || exit 0
        # Bind only after adbd has supplied its FunctionFS descriptors.
        for delay in 1 2 3 4 5; do
            for controller in /sys/class/udc/*; do
                if [ -e "$controller" ] && [ -e "$ffs/ep2" ]; then
                    echo "${controller##*/}" > "$gadget/UDC" && exit 0
                fi
            done
            sleep 1
        done
        echo "SmartVoice: USB ADB did not start" >&2
        ;;
    stop)
        if [ -e "$gadget/UDC" ]; then
            echo "" > "$gadget/UDC"
        fi
        pkill -x adbd
        ;;
esac
