#!/bin/sh
set -eu

dir="$(dirname "$0")/fm1"
mkdir -p "$dir/firmware"
# The last five logs are kept: fm1.log is this launch, fm1.log.1 the one before, up to fm1.log.4
# (a session that lagged used to be overwritten by the next launch).
i=4
while [ "$i" -gt 0 ]; do
    prev=$((i - 1))
    from="$dir/fm1.log"
    [ "$prev" -gt 0 ] && from="$dir/fm1.log.$prev"
    [ -f "$from" ] && mv -f "$from" "$dir/fm1.log.$i"
    i=$prev
done
exec >"$dir/fm1.log" 2>&1
printf 'FM-1 started %s\n' "$(date '+%Y-%m-%d %H:%M:%S' 2>/dev/null)"
# KNULLI's TrimUI SDL2 build exposes its framebuffer/EGL backend as "mali".
export SDL_VIDEODRIVER="${FM1_SDL_VIDEODRIVER:-mali}"
export FM1_KNULLI_LAYOUT=1
# The engine (crates/fm1-eng) runs every firmware by default; FM1_ENGINE=upstream (or 0) runs
# upstream's emulator instead. Both run every firmware with the same settings.
export FM1_THREADED_CORE1="${FM1_THREADED_CORE1:-1}"
# Every setting below can be overridden from the environment; all of them, and the ones left at
# the binary's defaults, are described in docs/configuration.md.
# The emulator thread and the core 1 worker each on a CPU of their own (FM1_PIN=0: off;
# FM1_NICE=<n>: the nice value; FM1_RT=<1..99>: SCHED_FIFO).
export FM1_EMU_CPU="${FM1_EMU_CPU:-2}"
export FM1_CORE1_CPU="${FM1_CORE1_CPU:-3}"
# Preboot: while the picker is shown, the last firmware chosen (and one more) boots behind it,
# muted and undrawn, and parks when ready, so it plays at once when chosen (FM1_PREBOOT=seq: one
# after the other; 0: boot a firmware only when it is chosen).
export FM1_PREBOOT="${FM1_PREBOOT:-1}"
# FM1_PREBOOT_WARM=<n> also plays n muted notes to each prebooted firmware (off: the firmware
# would then have heard keys nobody pressed).
export FM1_PREBOOT_WARM="${FM1_PREBOOT_WARM:-0}"
# Controls, the picker (LOCAL and HUB tabs, The Firmware Hub client), the watchdog and MIDI:
# docs/controls.md, docs/hub.md and docs/configuration.md.
printf 'FM-1 SDL video backend: %s\n' "$SDL_VIDEODRIVER"
# While FM-1 runs, let the CPU reach its top frequency (KNULLI caps it at 1.608 of 1.8 GHz;
# SHRUB measured 8% faster). Put back as it was on the way out. FM1_CPU_MAX=0 leaves it alone.
restore=""
if [ "${FM1_CPU_MAX:-1}" != 0 ]; then
    for policy in /sys/devices/system/cpu/cpufreq/policy*; do
        [ -w "$policy/scaling_max_freq" ] && [ -r "$policy/cpuinfo_max_freq" ] || continue
        restore="$restore $policy:$(cat "$policy/scaling_max_freq")"
        cat "$policy/cpuinfo_max_freq" > "$policy/scaling_max_freq" 2>/dev/null || true
        printf 'CPU %s max: %s kHz\n' "${policy##*/}" "$(cat "$policy/scaling_max_freq")"
    done
fi
put_back() {
    for entry in $restore; do
        echo "${entry#*:}" > "${entry%%:*}/scaling_max_freq" 2>/dev/null || true
    done
    # The port pauses KNULLI's LED daemon (SIGSTOP) while it lights LEDs (leds = on) and continues
    # it on every exit it sees; this continues it in any case (a crash, SIGKILL), unconditionally.
    rgb=$(cat /var/run/knulli-rgb.pid 2>/dev/null || true)
    [ -n "$rgb" ] && kill -CONT "$rgb" 2>/dev/null || true
}
# While FM-1 runs, the Brick is also a USB MIDI instrument and audio input: plugged into a computer with a USB-C
# data cable it shows up there as "FM-1 Brick" (Linux's USB MIDI gadget, f_midi), and what the
# computer plays on it reaches the port like a USB MIDI keyboard's notes (the port reads every
# /dev/snd/midiC*D*). Set up only if the USB port is in device mode and no other gadget uses it;
# taken down again on the way out, whatever way the port ends. FM1_USB_MIDI=0: never.
gadget=/sys/kernel/config/usb_gadget/fm1brick
usb_midi_up() {
    [ "${FM1_USB_MIDI:-1}" != 0 ] || return 0
    udc=$(ls /sys/class/udc 2>/dev/null | head -1)
    [ -n "$udc" ] || return 0
    grep -qs usb_device /sys/devices/platform/soc*/*.usbc0/otg_role || { echo "USB MIDI: the USB port is not in device mode"; return 0; }
    grep -qs " /sys/kernel/config " /proc/mounts || mount -t configfs none /sys/kernel/config 2>/dev/null || return 0
    for g in /sys/kernel/config/usb_gadget/*/UDC; do
        [ -f "$g" ] && [ "$g" != "$gadget/UDC" ] && [ -n "$(cat "$g" 2>/dev/null)" ] && { echo "USB MIDI: the USB port is used by another gadget"; return 0; }
    done
    mkdir -p "$gadget" 2>/dev/null || return 0
    (
        cd "$gadget" || exit 1
        echo 0x1d6b > idVendor; echo 0x0104 > idProduct; echo 0x0100 > bcdDevice; echo 0x0200 > bcdUSB
        mkdir -p strings/0x409 configs/c.1/strings/0x409 functions/midi.usb0 || exit 1
        # (u6) and a USB audio input for the computer: what FM-1 plays (44.1 kHz, 16 bit,
        # stereo; nothing from the computer to the Brick). FM1_USB_AUDIO=0: MIDI only.
        if [ "${FM1_USB_AUDIO:-1}" != 0 ] && mkdir -p functions/uac2.usb0 2>/dev/null; then
            echo 3 > functions/uac2.usb0/p_chmask; echo 44100 > functions/uac2.usb0/p_srate; echo 2 > functions/uac2.usb0/p_ssize
            echo 0 > functions/uac2.usb0/c_chmask 2>/dev/null || { echo 3 > functions/uac2.usb0/c_chmask; echo 44100 > functions/uac2.usb0/c_srate; echo 2 > functions/uac2.usb0/c_ssize; }
            [ -f functions/uac2.usb0/function_name ] && echo "FM-1 Brick" > functions/uac2.usb0/function_name
            [ -e configs/c.1/uac2.usb0 ] || ln -s functions/uac2.usb0 configs/c.1/
        fi
        echo "fm1-brick" > strings/0x409/manufacturer
        echo "FM-1 Brick" > strings/0x409/product
        echo "fm1brick" > strings/0x409/serialnumber
        echo "MIDI and audio" > configs/c.1/strings/0x409/configuration
        echo 100 > configs/c.1/MaxPower
        echo "FM-1 Brick" > functions/midi.usb0/id
        [ -e configs/c.1/midi.usb0 ] || ln -s functions/midi.usb0 configs/c.1/
        [ -n "$(cat UDC)" ] || echo "$udc" > UDC
    ) 2>/dev/null && echo "USB MIDI: on ($udc, shows up as \"FM-1 Brick\")" || { echo "USB MIDI: could not be set up"; usb_midi_down; }
}
usb_midi_down() {
    [ -d "$gadget" ] || return 0
    echo "" > "$gadget/UDC" 2>/dev/null
    rm -f "$gadget/configs/c.1/midi.usb0" "$gadget/configs/c.1/uac2.usb0"
    rmdir "$gadget/configs/c.1/strings/0x409" "$gadget/configs/c.1" "$gadget/functions/midi.usb0" "$gadget/functions/uac2.usb0" "$gadget/strings/0x409" "$gadget" 2>/dev/null
    return 0
}
trap 'put_back; usb_midi_down' EXIT
trap 'exit 1' INT TERM
usb_midi_up
status=0
"$dir/fm1-brick" "$dir" || status=$?
printf 'FM-1 exited with status %s\n' "$status"
exit "$status"
