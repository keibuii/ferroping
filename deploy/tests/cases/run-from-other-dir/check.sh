[[ -f docker-compose.yml && -f .env ]] || { echo "files not in the run dir"; exit 1; }
