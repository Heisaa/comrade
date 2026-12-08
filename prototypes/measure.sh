#!/usr/bin/env bash
# Measure the GUI prototypes: memory and CPU while idle, then while
# scrolling. See README.md.
#
#   measure.sh [--demo] [--messages N] [--seconds N] [VARIANT...]
#
# Variants: core iced-gpu iced-cpu slint-cpu slint-gpu zgui (default: all).
# core is the same core and data with no window, for comparison.
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
seconds=10
settle=3
data=()
variants=()
while [[ $# -gt 0 ]]; do
    case $1 in
        --demo) data+=(--demo) ;;
        --messages) data+=(--messages "$2"); shift ;;
        --seconds) seconds=$2; shift ;;
        -h|--help) sed -n '2,9s/^# \{0,1\}//p' "$0"; exit 0 ;;
        -*) echo "unknown option $1" >&2; exit 2 ;;
        *) variants+=("$1") ;;
    esac
    shift
done
[[ ${#variants[@]} -gt 0 ]] || variants=(core iced-gpu iced-cpu slint-cpu slint-gpu zgui)

# How to run a variant: sets program and environment.
command_for() {
    case $1 in
        iced-gpu)  program=$here/iced/target/release/comrade-iced; environment=(ICED_BACKEND=wgpu) ;;
        iced-cpu)  program=$here/iced/target/release/comrade-iced; environment=(ICED_BACKEND=tiny-skia) ;;
        slint-cpu) program=$here/slint/target/release/comrade-slint; environment=(SLINT_BACKEND=winit-software) ;;
        slint-gpu) program=$here/slint/target/release/comrade-slint; environment=(SLINT_BACKEND=winit-femtovg) ;;
        zgui)      program=$here/zgui/target/release/comrade-zgui; environment=() ;;
        core)      program=$here/common/target/release/examples/headless; environment=() ;;
        *) return 1 ;;
    esac
}

ticks_per_second=$(getconf CLK_TCK)
work=$(mktemp -d)
pid=
trap 'stop; rm -rf "$work"' EXIT
trap 'exit 130' INT TERM

stop() {
    if [[ -n $pid ]]; then
        kill "$pid" 2>/dev/null
        for _ in $(seq 20); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
        kill -9 "$pid" 2>/dev/null
        wait "$pid" 2>/dev/null
        pid=
    fi
}

# kB of a field of /proc/PID/smaps_rollup.
smaps() { awk -v k="$2:" '$1 == k { print $2 }' "/proc/$1/smaps_rollup" 2>/dev/null; }

# utime + stime of a process, all its threads included, in clock ticks.
cpu_ticks() {
    # Field 2 (the name) can contain spaces; count from after its ")".
    sed 's/.*) //' "/proc/$1/stat" 2>/dev/null | awk '{ print $12 + $13 }'
}

# Graphics memory the DRM driver reports for the process, in kB. Each
# open device file shows its client's memory; the same client can be open
# more than once, so count each client once.
gpu_kb() {
    local fd
    for fd in /proc/"$1"/fdinfo/*; do
        cat "$fd" 2>/dev/null
        echo "--"
    done | awk '
        function kb(n, unit) {
            if (unit == "MiB") return n * 1024
            if (unit == "GiB") return n * 1048576
            if (unit == "KiB") return n
            return n / 1024
        }
        /^drm-client-id:/ { client = $2 }
        /^drm-pdev:/ { dev = $2 }
        /^drm-resident-[^:]*:/ { resident += kb($2, $3); found = 1 }
        /^drm-memory-[^:]*:/ { memory += kb($2, $3); found = 1 }
        /^--$/ {
            if (found && !((dev, client) in seen)) {
                seen[dev, client] = 1
                total += resident > 0 ? resident : memory
                any = 1
            }
            client = ""; dev = ""; resident = 0; memory = 0; found = 0
        }
        END { if (any) printf "%d\n", total }'
}

mib() { [[ -n ${1:-} ]] && awk -v k="$1" 'BEGIN { printf "%.0f", k / 1024 }' || echo "-"; }

# Start a variant with extra arguments; wait until it's ready. Sets pid and
# ready_ms.
launch() {
    local variant=$1; shift
    local program environment
    command_for "$variant" || { echo "unknown variant $variant" >&2; return 1; }
    if [[ ! -x $program ]]; then
        echo "$variant: $program isn't built; see README.md" >&2
        return 1
    fi
    : >"$work/log"
    env "${environment[@]}" "$program" "${data[@]}" "$@" 2>"$work/log" >/dev/null &
    pid=$!
    for _ in $(seq 600); do
        if grep -q '^comrade-proto: ready' "$work/log"; then
            ready_ms=$(sed -n 's/^comrade-proto: ready.*, \([0-9]*\) ms after start.*/\1/p' "$work/log" | head -1)
            sleep "$settle"
            if kill -0 "$pid" 2>/dev/null; then return 0; fi
            break
        fi
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.1
    done
    echo "$variant didn't start:" >&2
    tail -5 "$work/log" >&2
    stop
    return 1
}

# Watch the running program for $seconds. Sets cpu (percent of one core),
# and pss, rss, gpu (kB, the highest seen).
sample() {
    local start end now
    pss=0 rss=0 gpu=
    start=$(cpu_ticks "$pid")
    for _ in $(seq "$seconds"); do
        sleep 1
        now=$(smaps "$pid" Pss); [[ -n $now && $now -gt $pss ]] && pss=$now
        now=$(smaps "$pid" Rss); [[ -n $now && $now -gt $rss ]] && rss=$now
        now=$(gpu_kb "$pid"); [[ -n $now && $now -gt ${gpu:-0} ]] && gpu=$now
    done
    end=$(cpu_ticks "$pid")
    if [[ -z $start || -z $end ]]; then
        echo "it exited while being measured:" >&2
        tail -5 "$work/log" >&2
        return 1
    fi
    cpu=$(awk -v t="$((end - start))" -v hz="$ticks_per_second" -v s="$seconds" \
        'BEGIN { printf "%.1f", t / hz / s * 100 }')
}

rows=()
for variant in "${variants[@]}"; do
    echo "measuring $variant: idle..." >&2
    if ! launch "$variant" || ! sample; then
        rows+=("$variant|failed|||||||")
        stop
        continue
    fi
    idle=("$ready_ms" "$(mib "$pss")" "$(mib "$rss")" "$cpu" "$(mib "$gpu")")
    stop

    echo "measuring $variant: scrolling..." >&2
    if ! launch "$variant" --autoscroll || ! sample; then
        rows+=("$variant|${idle[0]}|${idle[1]}|${idle[2]}|${idle[3]}|${idle[4]}|failed||")
        stop
        continue
    fi
    rows+=("$variant|${idle[0]}|${idle[1]}|${idle[2]}|${idle[3]}|${idle[4]}|$(mib "$pss")|$cpu|$(mib "$gpu")")
    stop
done

echo
if [[ " ${data[*]} " == *" --demo "* ]]; then source="the demo chats"; else source="a copy of your cache"; fi
messages=500
for i in "${!data[@]}"; do [[ ${data[i]} == --messages ]] && messages=${data[i + 1]}; done
echo "$source, $messages messages, ${seconds} s each; memory in MiB, CPU in % of one core"
echo
{
    echo "variant|ready ms|idle PSS|idle RSS|idle CPU|idle GPU|scroll PSS|scroll CPU|scroll GPU"
    printf '%s\n' "${rows[@]}"
} | awk -F '|' '
    { for (i = 1; i <= NF; i++) { cell[NR, i] = $i; if (length($i) > width[i]) width[i] = length($i) } n = NR; if (NF > cols) cols = NF }
    END { for (r = 1; r <= n; r++) { line = ""; for (i = 1; i <= cols; i++) line = line sprintf("%-" width[i] + 2 "s", cell[r, i]); sub(/ +$/, "", line); print line } }'
echo
echo "binary sizes:"
for dir in iced slint zgui; do
    if [[ -x $here/$dir/target/release/comrade-$dir ]]; then
        printf '  %-6s %s MiB\n' "$dir" "$(du -m "$here/$dir/target/release/comrade-$dir" | cut -f1)"
    fi
done
