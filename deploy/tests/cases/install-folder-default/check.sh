# Run from inside the extracted kit without sudo: the default is ~/ferroping.
[[ -f $WORK/home/ferroping/docker-compose.yml && -f $WORK/home/ferroping/setup.sh ]] || { echo "not installed in ~/ferroping"; exit 1; }
[[ ! -e docker-compose.yml ]] || { echo "wrote into the kit folder"; exit 1; }
