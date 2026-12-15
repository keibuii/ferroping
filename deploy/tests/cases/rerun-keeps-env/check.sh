# The existing values are kept byte for byte; standalone mode adds the missing
# metrics token below them.
head -2 .env | diff - <(printf 'FERROPING_ADMIN_PASSWORD=pre-existing-secret-123\nFERROPING_API_KEY=pre-existing-key-456\n') || exit 1
grep -Eq '^FERROPING_METRICS_TOKEN=[0-9a-f]{64}$' .env || { echo "no metrics token added"; exit 1; }
[[ $(grep -c . .env) -le 4 ]] || { cat .env; exit 1; }
