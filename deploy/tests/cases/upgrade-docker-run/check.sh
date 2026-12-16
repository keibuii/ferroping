# Nothing but the fake docker's call log may be written.
for f in .[!.]* *; do
    [[ -e $f && $f != docker-calls.txt && $f != home ]] && { echo "wrote $f"; exit 1; }
done
exit 0
