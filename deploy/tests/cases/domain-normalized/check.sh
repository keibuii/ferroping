grep -q 'FERROPING_BASE_URL: "https://ping.example.com"' docker-compose.yml || { echo "domain not normalized"; exit 1; }
