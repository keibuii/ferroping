if grep -q "compose --project-directory" docker-calls.txt; then
    echo "ran compose:"; cat docker-calls.txt; exit 1
fi
