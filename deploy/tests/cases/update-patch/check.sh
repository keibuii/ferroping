c="compose -p ferroping -f $WORK/install/docker-compose.yml --project-directory $WORK/install"
for want in "$c pull" "$c up -d"; do
    grep -qxF "$want" docker-calls.txt || { echo "missing call: $want"; exit 1; }
done
! grep -q backup docker-calls.txt || { echo "made a backup"; exit 1; }
grep -qx 'FERROPING_IMAGE_TAG="0.5"' "$KIT/setup.sh" || { echo "kit changed"; exit 1; }
