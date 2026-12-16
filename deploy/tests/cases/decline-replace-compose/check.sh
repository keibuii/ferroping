[[ ! -e .env ]] || { echo ".env written"; exit 1; }
! ls docker-compose.yml.bak* >/dev/null 2>&1 || { echo "backup written"; exit 1; }
