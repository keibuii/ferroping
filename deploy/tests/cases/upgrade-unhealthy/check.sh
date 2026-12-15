grep -qx "compose -p ferroping -f $WORK/install/docker-compose.yml --project-directory $WORK/install logs --tail 30" docker-calls.txt || exit 1
