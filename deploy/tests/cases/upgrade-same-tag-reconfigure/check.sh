grep -q 'FERROPING_TRUSTED_PROXIES: "172.20.0.0/16"' docker-compose.yml || { echo "not reconfigured"; exit 1; }
grep -q 'ghcr.io/keibuii/ferroping:0.5' docker-compose.yml.bak || { echo "no .bak"; exit 1; }
! grep -q " pull" docker-calls.txt || { echo "pulled"; exit 1; }
