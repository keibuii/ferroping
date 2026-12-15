grep -qx "compose --project-directory $(pwd -P) logs --tail 30" docker-calls.txt || { echo "no logs call"; exit 1; }
