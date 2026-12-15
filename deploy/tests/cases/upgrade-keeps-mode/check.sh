f=$WORK/install/docker-compose.yml
mode=$(stat -c %a "$f" 2>/dev/null || stat -f %Lp "$f")
[[ $mode == 600 ]] || { echo "mode $mode"; exit 1; }
grep -q 'ferroping:0.5' "$f" || { echo "tag not changed"; exit 1; }
