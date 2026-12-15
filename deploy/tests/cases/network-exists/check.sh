grep -q '^      - ferroping-net$' docker-compose.yml || { echo "ferroping-net not chosen"; exit 1; }
! grep -q "network create" docker-calls.txt || { echo "network created again"; exit 1; }
