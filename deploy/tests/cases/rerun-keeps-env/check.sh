# The existing .env is kept byte for byte.
printf 'FERROPING_ADMIN_PASSWORD=pre-existing-secret-123\nFERROPING_API_KEY=pre-existing-key-456\n' | diff - .env || exit 1
