! grep -q "external: true" docker-compose.yml || { echo "declared external"; exit 1; }
