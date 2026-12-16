tail -4 docker-compose.yml | diff - <(printf 'volumes:\n  ferroping-data:\n    name: ferroping-data\n    external: true\n') || exit 1
