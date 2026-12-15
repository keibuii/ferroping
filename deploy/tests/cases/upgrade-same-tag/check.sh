! grep -q backup docker-calls.txt || { echo "made a backup"; exit 1; }
grep -qx "compose -p ferroping -f $WORK/install/docker-compose.yml --project-directory $WORK/install pull" docker-calls.txt || { echo "no pull"; exit 1; }
grep -qx "compose -p ferroping -f $WORK/install/docker-compose.yml --project-directory $WORK/install up -d" docker-calls.txt || { echo "no up"; exit 1; }
! ls "$WORK"/install/docker-compose.yml.bak* >/dev/null 2>&1 || { echo "wrote a backup file"; exit 1; }
