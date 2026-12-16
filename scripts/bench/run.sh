#!/bin/bash
# macOS: run the scan benchmark under /usr/bin/time -l and print one line per
# result. BIN is the release test binary (see docs/PERFORMANCE.md).
# run.sh LABEL BIN DIR [BATCH] [ROUNDS]
label=$1; bin=$2; dir=$3; batch=${4:-}; rounds=${5:-2}
out=$(FP_BENCH_DIR=$dir FP_BENCH_BATCH=$batch FP_BENCH_ROUNDS=$rounds /usr/bin/time -l "$bin" scan_bench --ignored --nocapture --test-threads=1 2>&1)
rss=$(echo "$out" | awk '/maximum resident set size/ {printf "%.0f", $1/1048576}')
usr=$(echo "$out" | awk '/ user / {print $3}' | head -1); sys=$(echo "$out" | awk '/ user / {print $5}' | head -1)
inb=$(echo "$out" | awk '/block input operations/ {print $1}'); oub=$(echo "$out" | awk '/block output operations/ {print $1}')
echo "$out" | grep -oE "RESULT.*" | sed "s/^/$label /"
echo "$label PROC peak_rss_mb=$rss cpu_user_s=$usr cpu_sys_s=$sys block_in=$inb block_out=$oub"
echo "$out" | grep -oE "(QUERY|MEM|WALK|DUPES).*" | sed "s/^/$label /"
echo "$out" | grep -E "panicked|FAILED" | head -3
