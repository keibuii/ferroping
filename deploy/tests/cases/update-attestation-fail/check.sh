grep -qx "FERROPING_IMAGE_TAG=\"0.5\"" "$KIT/setup.sh" || { echo "kit replaced"; exit 1; }
