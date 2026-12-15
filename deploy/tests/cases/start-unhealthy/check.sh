grep -qx "compose --project-directory $PWD logs --tail 30" docker-calls.txt || { echo "no logs call"; exit 1; }
