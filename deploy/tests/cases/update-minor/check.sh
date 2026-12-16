grep -qx 'FERROPING_IMAGE_TAG="0.6"' "$KIT/setup.sh" || { echo "kit not updated"; exit 1; }
grep -q 'backup /data/backup-before-0.6-' docker-calls.txt || { echo "no backup"; exit 1; }
