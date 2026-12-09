#!/usr/bin/env bash
# Measure the GUI prototypes: memory and CPU while idle, then while
# scrolling. See README.md.
#
#   measure.sh [--demo] [--messages N] [--size WxH] [--seconds N] [VARIANT...]
#
# Variants: core iced-gpu iced-cpu slint-cpu slint-gpu zgui gpui (default:
# all).
# core is the same core and data with no window, for comparison.
# --size is the window's size in logical pixels (default 1280x800).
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
        --size) data+=(--size "$2"); shift ;;
        -h|--help) sed -n '2,10s/^# \{0,1\}//p' "$0"; exit 0 ;;
        -*) echo "unknown option $1" >&2; exit 2 ;;
        *) variants+=("$1") ;;
    esac
    shift
done
[[ ${#variants[@]} -gt 0 ]] || variants=(core iced-gpu iced-cpu slint-cpu slint-gpu zgui gpui)

# How to run a variant: sets program and environment.
command_for() {
    case $1 in
        iced-gpu)  program=$here/iced/target/release/comrade-iced; environment=(ICED_BACKEND=wgpu) ;;
        iced-cpu)  program=$here/iced/target/release/comrade-iced; environment=(ICED_BACKEND=tiny-skia) ;;
        slint-cpu) program=$here/slint/target/release/comrade-slint; environment=(SLINT_BACKEND=winit-software) ;;
        slint-gpu) program=$here/slint/target/release/comrade-slint; environment=(SLINT_BACKEND=winit-femtovg) ;;
        zgui)      program=$here/zgui/target/release/comrade-zgui; environment=() ;;
        gpui)      program=$here/gpui/target/release/comrade-gpui; environment=() ;;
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

# What the DRM driver reports for the process: its graphics memory, and
# how long the GPU has worked for it so far. Each open device file shows
# its client's; the same client can be open more than once, so count each
# client once. Prints the lines that the driver reports, of
#   memory KB
#   engine NS                busy time summed over the engines
#   cycles DEVICE/ENGINE BUSY TOTAL
# the last from drivers that count GPU cycles instead of time (Intel's xe):
# the cycles the engine worked for the process, and those that went by.
gpu_stats() {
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
        /^drm-resident-[^:]*:/ { resident += kb($2, $3); found = has_memory = 1 }
        /^drm-memory-[^:]*:/ { memory += kb($2, $3); found = has_memory = 1 }
        /^drm-engine-[^:]*:/ && !/^drm-engine-capacity-/ {
            engine[substr($1, 12, length($1) - 12)] = $2; found = 1
        }
        /^drm-cycles-[^:]*:/ { cycles[substr($1, 12, length($1) - 12)] = $2; found = 1 }
        /^drm-total-cycles-[^:]*:/ { total[substr($1, 18, length($1) - 18)] = $2 }
        /^--$/ {
            if (found && !((dev, client) in seen)) {
                seen[dev, client] = 1
                if (has_memory) { mem += resident > 0 ? resident : memory; any_memory = 1 }
                for (e in engine) { ns += engine[e]; any_ns = 1 }
                # Some drivers report both; time is the better measure.
                for (e in cycles) {
                    if ((e in engine) || !(e in total)) continue
                    busy[dev "/" e] += cycles[e]
                    if (total[e] > went_by[dev "/" e]) went_by[dev "/" e] = total[e]
                }
            }
            client = ""; dev = ""; resident = 0; memory = 0; found = has_memory = 0
            split("", engine); split("", cycles); split("", total)
        }
        END {
            if (any_memory) printf "memory %d\n", mem
            if (any_ns) printf "engine %.0f\n", ns
            for (e in busy) printf "cycles %s %.0f %.0f\n", e, busy[e], went_by[e]
        }'
}

# Percent of the time from $3 to $4 (seconds) that the GPU worked for the
# process, from gpu_stats read then ($1 and $2): summed over the engines,
# so like CPU it can pass 100. Empty when the driver doesn't say.
gpu_busy() {
    { sed 's/^/0 /' <<<"$1"; sed 's/^/1 /' <<<"$2"; } | awk -v t0="$3" -v t1="$4" '
        $2 == "engine" { ns[$1] = $3 }
        $2 == "cycles" { busy[$1, $3] = $4; went_by[$1, $3] = $5; if ($1 == 1) engines[$3] = 1 }
        END {
            if (1 in ns) { percent += (ns[1] - ns[0]) / ((t1 - t0) * 1e9) * 100; any = 1 }
            for (e in engines) {
                if (!((0, e) in busy) || went_by[1, e] <= went_by[0, e]) continue
                percent += (busy[1, e] - busy[0, e]) / (went_by[1, e] - went_by[0, e]) * 100; any = 1
            }
            if (any) printf "%.1f\n", percent
        }'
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

# Ask the program how many frames it has drawn, and its window's size in
# physical pixels and scale factor: it prints them on stderr on SIGUSR1
# (see common/src/lib.rs). Sets frames, window_px and scale, empty when it
# has no window or doesn't answer.
ask() {
    local caught before line
    frames= window_px= scale=
    # A program built before it handled SIGUSR1 would die of it.
    caught=$(awk '/^SigCgt:/ { print $2 }' "/proc/$pid/status" 2>/dev/null)
    [[ -n $caught ]] && (( 0x$caught & 0x200 )) || return 0
    before=$(grep -c '^comrade-proto: \(frames\|no window\)' "$work/log")
    kill -USR1 "$pid" 2>/dev/null || return 0
    for _ in $(seq 100); do
        (( $(grep -c '^comrade-proto: \(frames\|no window\)' "$work/log") > before )) && break
        sleep 0.01
    done
    line=$(grep '^comrade-proto: \(frames\|no window\)' "$work/log" | tail -1)
    frames=$(sed -n 's/^comrade-proto: frames \([0-9]*\),.*/\1/p' <<<"$line")
    window_px=$(sed -n 's/.*, window \([0-9]*x[0-9]*\) px,.*/\1/p' <<<"$line")
    scale=$(sed -n 's/.*, scale \([0-9.]*\)$/\1/p' <<<"$line")
    [[ -n $scale ]] && scale=$(awk -v s="$scale" 'BEGIN { printf "%.3g", s }')
}

# Watch the running program for $seconds. Sets cpu (percent of one core),
# pss, rss, gpu (kB, the highest seen), busy (percent of the time the GPU
# worked for it), fps (frames drawn a second) and, from ask, window_px and
# scale.
sample() {
    local start end now first t0 t1 gpu0 gpu1
    pss=0 rss=0 gpu= busy= fps=
    ask; first=$frames
    t0=$(date +%s.%N)
    start=$(cpu_ticks "$pid")
    gpu0=$(gpu_stats "$pid")
    for _ in $(seq "$seconds"); do
        sleep 1
        now=$(smaps "$pid" Pss); [[ -n $now && $now -gt $pss ]] && pss=$now
        now=$(smaps "$pid" Rss); [[ -n $now && $now -gt $rss ]] && rss=$now
        gpu1=$(gpu_stats "$pid")
        now=$(awk '$1 == "memory" { print $2 }' <<<"$gpu1")
        [[ -n $now && $now -gt ${gpu:-0} ]] && gpu=$now
    done
    end=$(cpu_ticks "$pid")
    t1=$(date +%s.%N)
    busy=$(gpu_busy "$gpu0" "$gpu1" "$t0" "$t1")
    if [[ -z $start || -z $end ]]; then
        echo "it exited while being measured:" >&2
        tail -5 "$work/log" >&2
        return 1
    fi
    cpu=$(awk -v t="$((end - start))" -v hz="$ticks_per_second" -v s="$seconds" \
        'BEGIN { printf "%.1f", t / hz / s * 100 }')
    ask
    if [[ -n $first && -n $frames ]]; then
        fps=$(awk -v n="$((frames - first))" -v t0="$t0" -v t1="$t1" \
            'BEGIN { printf "%.1f", n / (t1 - t0) }')
    fi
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
    idle_window=("${scale:--}" "${window_px:--}")
    stop

    echo "measuring $variant: scrolling..." >&2
    if ! launch "$variant" --autoscroll || ! sample; then
        rows+=("$variant|${idle[0]}|${idle[1]}|${idle[2]}|${idle[3]}|${idle[4]}|failed|||||")
        stop
        continue
    fi
    # The window as it was while scrolling; as it was while idle if it
    # didn't say then.
    window=("${scale:-${idle_window[0]}}" "${window_px:-${idle_window[1]}}")
    rows+=("$variant|${idle[0]}|${idle[1]}|${idle[2]}|${idle[3]}|${idle[4]}|$(mib "$pss")|$cpu|$(mib "$gpu")|${busy:--}|${fps:--}|${window[0]}|${window[1]}")
    stop
done

echo
if [[ " ${data[*]} " == *" --demo "* ]]; then source="the demo chats"; else source="a copy of your cache"; fi
messages=500 size=1280x800
for i in "${!data[@]}"; do
    [[ ${data[i]} == --messages ]] && messages=${data[i + 1]}
    [[ ${data[i]} == --size ]] && size=${data[i + 1]}
done
echo "$source, $messages messages, a $size window (logical pixels), ${seconds} s each"
echo "memory in MiB, CPU in % of one core, GPU busy in % of the time, fps in frames drawn a second,"
echo "window in physical pixels"
echo
{
    echo "variant|ready ms|idle PSS|idle RSS|idle CPU|idle GPU|scroll PSS|scroll CPU|scroll GPU|GPU busy|scroll fps|scale|window"
    printf '%s\n' "${rows[@]}"
} | awk -F '|' '
    { for (i = 1; i <= NF; i++) { cell[NR, i] = $i; if (length($i) > width[i]) width[i] = length($i) } n = NR; if (NF > cols) cols = NF }
    END { for (r = 1; r <= n; r++) { line = ""; for (i = 1; i <= cols; i++) line = line sprintf("%-" width[i] + 2 "s", cell[r, i]); sub(/ +$/, "", line); print line } }'
echo
echo "binary sizes:"
for dir in iced slint zgui gpui; do
    if [[ -x $here/$dir/target/release/comrade-$dir ]]; then
        printf '  %-6s %s MiB\n' "$dir" "$(du -m "$here/$dir/target/release/comrade-$dir" | cut -f1)"
    fi
done
