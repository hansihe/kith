# Runs the project's Android emulator, for `nix run .#emulator`.
#
#   nix run .#emulator [-- start] [--window] [--wipe]
#   nix run .#emulator -- stop | status
#   nix run .#emulator -- adb <adb arguments>   # adb, at this emulator
#
# start boots it (headless unless --window), waits for sys.boot_completed and
# prints the adb serial; if it's already running it just prints the serial.
# --wipe resets the user data. Every boot is a cold boot (about 8 s): after
# a snapshot load, emulator 37.3.4 crashed within a minute in 2 of 5 runs.
#
# All state lives in .emulator/ at the repository root (KITH_EMULATOR_DIR
# overrides): the AVD and the emulator's own home, so nothing
# goes to ~/.android or ~. The flake sets ANDROID_SDK_ROOT (emulator, system
# image and the same adb as the dev shell) and KITH_SYSTEM_IMAGE.

port=5554
serial="emulator-$port"
avd=kith

usage="usage: emulator [start [--window] [--wipe] | stop | status | adb ...]"

if [[ ${1:-} == adb ]]; then
  shift
  exec adb -s "$serial" "$@"
fi

cmd=start window=0 wipe=0
for arg in "$@"; do
  case $arg in
    start | stop | status) cmd=$arg ;;
    --window) window=1 ;;
    --wipe) wipe=1 ;;
    -h | --help)
      echo "$usage"
      exit 0
      ;;
    *)
      echo "unknown argument: $arg; $usage" >&2
      exit 2
      ;;
  esac
done

root=$(git rev-parse --show-toplevel 2>/dev/null || pwd)
state=${KITH_EMULATOR_DIR:-$root/.emulator}
home=$state/home
pidfile=$state/emulator.pid
log=$state/emulator.log

# Only the emulator and avdmanager get the project-local home. adb keeps the
# user's, so its server (shared with the device checks and a USB phone)
# keeps its usual key.
emu_env() {
  env HOME="$home" ANDROID_USER_HOME="$home" ANDROID_EMULATOR_HOME="$home" \
    ANDROID_AVD_HOME="$home/avd" "$@"
}

running() {
  [[ -f $pidfile ]] && kill -0 "$(cat "$pidfile")" 2>/dev/null
}

booted() {
  [[ $(adb -s "$serial" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r') == 1 ]]
}

# The emulator starts a netsimd (Wi-Fi, Bluetooth and UWB simulation, with
# its own NAT for the guest's Wi-Fi) that outlives it: it was left behind
# after crashes and after some clean stops, holding sockets, and ignored
# SIGTERM. Reap the orphans (parent 1) of this emulator's netsimd, so one
# belonging to a running emulator is never touched.
reap_netsimd() {
  local netsimd pids
  netsimd=$(readlink -f "$ANDROID_SDK_ROOT/emulator/netsimd")
  mapfile -t pids < <(ps -axo pid=,ppid=,command= |
    awk -v exe="$netsimd" '$2 == 1 && $3 == exe { print $1 }')
  ((${#pids[@]})) || return 0
  kill "${pids[@]}" 2>/dev/null || true
  sleep 2
  kill -9 "${pids[@]}" 2>/dev/null || true
  echo "stopped leftover netsimd (${pids[*]})" >&2
}

# A validated default network: right after boot, mobile data comes up first
# and Wi-Fi replaces it a few seconds later, which broke the first dial.
network_ready() {
  # shellcheck disable=SC2016
  adb -s "$serial" shell '
    d=$(dumpsys connectivity)
    id=$(echo "$d" | sed -n "s/^Active default network: \([0-9]*\)$/\1/p")
    [ -n "$id" ] || exit 1
    agent=$(echo "$d" | grep "^  NetworkAgentInfo{network{$id}")
    echo "$agent" | grep -q "&VALIDATED" || exit 1
    [ "$(settings get global wifi_on)" = 0 ] || echo "$agent" | grep -q "ni{WIFI"' \
    >/dev/null 2>&1
}

case $cmd in
  status)
    if running; then
      booted && echo "$serial: booted" || echo "$serial: booting"
    elif [[ -f $pidfile ]]; then
      echo "not running (it exited without stop; see $log)"
    else
      echo "not running"
    fi
    exit 0
    ;;
  stop)
    if ! running; then
      rm -f "$pidfile"
      reap_netsimd
      echo "not running"
      exit 0
    fi
    pid=$(cat "$pidfile")
    adb -s "$serial" emu kill >/dev/null || kill "$pid"
    for _ in $(seq 60); do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.5
    done
    if kill -0 "$pid" 2>/dev/null; then
      echo "still running after 30 s; killing it" >&2
      kill -9 "$pid"
    fi
    rm -f "$pidfile"
    reap_netsimd
    # adb lists it as offline for a few seconds after.
    for _ in $(seq 20); do
      adb devices | grep -q "^${serial}[[:space:]]" || break
      sleep 0.5
    done
    echo "stopped"
    exit 0
    ;;
esac

started=$SECONDS
if running; then
  echo "already running" >&2
elif adb devices | grep -q "^${serial}[[:space:]]*device"; then
  echo "$serial is taken by an emulator this script didn't start" >&2
  exit 1
else
  reap_netsimd
  mkdir -p "$home"
  # An empty token turns console auth off, so `adb emu …` works without the
  # token file in ~. (adb then prints nothing back, but the commands work.)
  [[ -e $home/.emulator_console_auth_token ]] || : >"$home/.emulator_console_auth_token"

  # A different system image means a new AVD.
  if [[ $(cat "$state/image" 2>/dev/null) != "$KITH_SYSTEM_IMAGE" ]]; then
    rm -rf "$home/avd"
  fi
  config=$home/avd/$avd.avd/config.ini
  if [[ ! -f $config ]]; then
    echo "creating AVD $avd ($KITH_SYSTEM_IMAGE, Pixel 8 profile)" >&2
    echo no | emu_env avdmanager create avd -n "$avd" -k "$KITH_SYSTEM_IMAGE" -d pixel_8 >/dev/null
    # GeckoView wants more than the default 2 GB. 1080x2400 at 420 dpi is
    # close to many current phones (e.g. 1080x2340 at 416 dpi). The Pixel 8
    # profile's 12 GB of user data is more than the checks need and than a
    # CI runner has free; 4 cores, as CI's runners have.
    sed -i.orig \
      -e 's/^hw.ramSize=.*/hw.ramSize=4096/' \
      -e 's/^disk.dataPartition.size=.*/disk.dataPartition.size=6G/' \
      -e 's/^hw.cpu.ncore=.*/hw.cpu.ncore=4/' \
      -e 's/^hw.audioInput=.*/hw.audioInput=no/' \
      -e 's/^hw.audioOutput=.*/hw.audioOutput=no/' \
      -e 's/^showDeviceFrame=.*/showDeviceFrame=no/' \
      "$config"
    rm -f "$config.orig"
    echo "$KITH_SYSTEM_IMAGE" >"$state/image"
  fi

  args=(-avd "$avd" -port "$port" -no-snapshot -no-audio -no-boot-anim
    -no-metrics -gpu swiftshader_indirect)
  ((window)) || args+=(-no-window)
  ((wipe)) && args+=(-wipe-data)
  rm -rf "$home/avd/$avd.avd/snapshots"
  adb start-server >/dev/null 2>&1
  # Not through emu_env: $! must be the launcher, which runs qemu as a
  # child. The pid file tracks qemu.
  env HOME="$home" ANDROID_USER_HOME="$home" ANDROID_EMULATOR_HOME="$home" \
    ANDROID_AVD_HOME="$home/avd" nohup emulator "${args[@]}" >"$log" 2>&1 </dev/null &
  launcher=$! qemu=
  for _ in $(seq 100); do
    qemu=$(pgrep -P "$launcher" -f qemu-system || true)
    if [[ -n $qemu ]] || ! kill -0 "$launcher" 2>/dev/null; then
      break
    fi
    sleep 0.1
  done
  echo "${qemu:-$launcher}" >"$pidfile"
  echo "starting (log: $log)" >&2
fi

until booted; do
  if ! running; then
    tail -20 "$log" >&2
    echo "the emulator exited (see $log)" >&2
    rm -f "$pidfile"
    reap_netsimd
    exit 1
  fi
  if ((SECONDS - started > 300)); then
    echo "not booted after 300 s (see $log)" >&2
    exit 1
  fi
  sleep 0.5
done
echo "booted in $((SECONDS - started)) s" >&2

# Device settings for the checks (kept in user data, so cheap to repeat): no
# animations (dialogs and screens appear at once, so UI dumps don't catch
# them mid-transition), no lock screen, a screen that stays on, and no
# Private DNS (its DNS-over-TLS probes to 10.0.2.3:853 left the host from its
# real address instead of being answered by the emulator's NAT).
adb -s "$serial" shell '
  settings put global private_dns_mode off
  settings put global window_animation_scale 0
  settings put global transition_animation_scale 0
  settings put global animator_duration_scale 0
  settings put system screen_off_timeout 2147483647
  locksettings set-disabled true
  svc power stayon true
  input keyevent KEYCODE_WAKEUP
  wm dismiss-keyguard' >/dev/null 2>&1 || true

until network_ready; do
  if ((SECONDS - started > 120)); then
    echo "warning: no validated default network after 120 s" >&2
    break
  fi
  sleep 0.5
done
echo "network ready after $((SECONDS - started)) s" >&2
echo "$serial"
