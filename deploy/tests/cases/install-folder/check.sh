d=sub/inst
for f in .env docker-compose.yml setup.sh lib/ui.sh lib/upgrade.sh; do
    [[ -e $d/$f ]] || { echo "missing $d/$f"; exit 1; }
done
[[ ! -e docker-compose.yml ]] || { echo "wrote into the current folder"; exit 1; }
