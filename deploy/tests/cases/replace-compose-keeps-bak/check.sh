grep -q "name: ferroping" docker-compose.yml || { echo "not replaced"; exit 1; }
