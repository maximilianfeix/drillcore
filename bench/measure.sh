# Runs inside the container: measure.sh NAME. Reads /data/NAME.tar and writes /results/NAME.*
set -eu
name=$1
archive=/data/$name.tar
threads=$(nproc)

# One command per line: label, number of runs, command. All of them list every file of every
# layer, compute the wasted space and print a short report. LayerX keeps results between runs, so
# it is measured twice. Its limits always pass, because a failed check would look like a crash.
no_limits="--lowest-efficiency 0.01 --highest-user-wasted-percent 1"
commands() {
    echo "drillcore ($threads threads)|10|drillcore report $archive"
    echo "drillcore (4 threads)|10|env RAYON_NUM_THREADS=4 drillcore report $archive"
    echo "drillcore (1 thread)|10|env RAYON_NUM_THREADS=1 drillcore report $archive"
    echo "dive|10|dive --source docker-archive $archive --ci"
    echo "layerx --no-cache|5|layerx --no-cache ci $no_limits $archive"
    echo "layerx (cached)|5|layerx ci $no_limits $archive"
}

cat "$archive" > /dev/null # Everything is measured with the archive in the page cache.
: > "/results/$name.memory.txt"
mkdir /tmp/parts
commands | while IFS='|' read -r label runs command; do
    hyperfine -N --warmup 1 --runs "$runs" -n "$label" --export-csv "/tmp/parts/$label.csv" "$command" < /dev/null
    # shellcheck disable=SC2086
    /usr/bin/time -o /tmp/memory -f %M $command > /dev/null 2>&1 < /dev/null
    echo "$label: $(tail -1 /tmp/memory) kB" >> "/results/$name.memory.txt"
done
{
    echo command,mean,stddev,median,user,system,min,max
    commands | while IFS='|' read -r label _; do tail -n +2 "/tmp/parts/$label.csv"; done
} > "/results/$name.csv"
drillcore report "$archive" --json --top 0 > "/results/$name.report.json"
