set -e
[[ -f .env ]] || { echo "no .env"; exit 1; }
mode=$(stat -c %a .env 2>/dev/null || stat -f %Lp .env)
[[ $mode == 600 ]] || { echo ".env mode $mode"; exit 1; }
grep -Eq '^FERROPING_ADMIN_PASSWORD=[0-9a-f]{32}$' .env || { echo "bad admin password"; exit 1; }
grep -Eq '^FERROPING_API_KEY=[0-9a-f]{64}$' .env || { echo "bad api key"; exit 1; }
[[ ! -e proxy-config.txt ]] || { echo "proxy-config.txt written in standalone mode"; exit 1; }
grep -Eq '^FERROPING_METRICS_TOKEN=[0-9a-f]{64}$' .env || { echo 'no metrics token'; exit 1; }
