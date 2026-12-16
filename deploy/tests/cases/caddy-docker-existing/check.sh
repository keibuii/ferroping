! grep -q "network create" docker-calls.txt || { echo "created a network"; exit 1; }
