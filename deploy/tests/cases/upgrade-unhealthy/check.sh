grep -qx "compose --project-directory $WORK/install logs --tail 30" docker-calls.txt || exit 1
