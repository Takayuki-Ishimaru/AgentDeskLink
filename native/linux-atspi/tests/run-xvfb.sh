#!/bin/bash
# Run one command inside a headless accessibility desktop: a private Xvfb display, a private D-Bus
# session and its own AT-SPI bus. Only processes started here are stopped afterwards.
# usage: native/linux-atspi/tests/run-xvfb.sh <command...>
set -u
requested="${ADL_XVFB_DISPLAY:-}"
display_args=()
if [ -n "$requested" ]; then
  if [[ ! "$requested" =~ ^[0-9]{1,5}$ ]]; then
    echo 'ADL_XVFB_DISPLAY must be a decimal display number' >&2
    exit 2
  fi
  if [ -S "/tmp/.X11-unix/X$requested" ] || [ -e "/tmp/.X$requested-lock" ]; then
    echo "Display :$requested is already occupied" >&2
    exit 2
  fi
  display_args+=(":$requested")
fi
scratch="$(mktemp -d)" || exit 1
: >"$scratch/display"
Xvfb "${display_args[@]}" -displayfd 3 -screen 0 1280x800x24 -nolisten tcp \
  >"$scratch/xvfb.log" 2>&1 3>"$scratch/display" &
XVFB_PID=$!
trap 'kill "$XVFB_PID" 2>/dev/null; wait "$XVFB_PID" 2>/dev/null; rm -rf -- "$scratch"' EXIT
display=
for _ in $(seq 1 150); do
  if ! kill -0 "$XVFB_PID" 2>/dev/null; then break; fi
  if IFS= read -r number <"$scratch/display" && [[ "$number" =~ ^[0-9]+$ ]]; then
    display="$number"
    break
  fi
  sleep 0.1
done
if [ -z "$display" ] || ! kill -0 "$XVFB_PID" 2>/dev/null; then
  tail -n 20 "$scratch/xvfb.log" >&2
  echo 'Private Xvfb did not become ready' >&2
  exit 1
fi
export DISPLAY=":$display"
export ADL_XVFB_LOG_DIR="$scratch"
export ADL_LINUX_ATSPI_E2E=1
export NO_AT_BRIDGE=0
unset WAYLAND_DISPLAY
# Toolkits also find a compositor through the default socket name in the runtime directory
# (wayland-0, as on WSLg or a Wayland desktop) and would then open their windows there
# instead of on the private display. A private, empty runtime directory prevents that.
mkdir -m 700 "$scratch/runtime" || exit 1
export XDG_RUNTIME_DIR="$scratch/runtime"
# The inner shell owns the a11y bus launcher; the session bus dies with dbus-run-session.
timeout --kill-after=10 "${ADL_XVFB_TIMEOUT:-600}" dbus-run-session -- bash -c '
  /usr/libexec/at-spi-bus-launcher --launch-immediately >"$ADL_XVFB_LOG_DIR/at-spi.log" 2>&1 &
  BUS_PID=$!
  sleep 1
  # Optional real X11 window manager (ADL_WM=openbox): windows then get STATE_ACTIVE/FOCUSED like on a desktop session.
  WM_PID=
  if [ -n "${ADL_WM:-}" ]; then
    "$ADL_WM" >"$ADL_XVFB_LOG_DIR/wm.log" 2>&1 &
    WM_PID=$!
    sleep 1
  fi
  "$@"
  rc=$?
  if [ "$rc" -ne 0 ]; then
    cat "$ADL_XVFB_LOG_DIR/at-spi.log" >&2
    if [ -n "$WM_PID" ]; then cat "$ADL_XVFB_LOG_DIR/wm.log" >&2; fi
  fi
  kill "$BUS_PID" $WM_PID 2>/dev/null
  exit $rc
' _ "$@"
exit $?
