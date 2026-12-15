grep -qx "network create ferroping-net" docker-calls.txt || { echo "network not created"; exit 1; }
