grep -qxF "compose -p ferroping -f $WORK/install/base.yml -f $WORK/install/prod.yml --project-directory $WORK/install up -d" docker-calls.txt || { cat docker-calls.txt; exit 1; }
