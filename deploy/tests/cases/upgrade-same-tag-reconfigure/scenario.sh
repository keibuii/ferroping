# shellcheck disable=SC2034 # read by world_respond in scenario-base.sh
FERROPING_LABELS='{"com.docker.compose.config-hash":"abc","com.docker.compose.project":"ferroping","com.docker.compose.project.config_files":"'"$WORK"'/install/docker-compose.yml","com.docker.compose.project.working_dir":"'"$WORK"'/install","com.docker.compose.service":"ferroping"}'
RUNNING='caddy\tcaddy:2\n'
NETWORKS='web'
CNET_caddy_NETS='web'
NET_web_SUBNETS='172.20.0.0/16' NET_web_MEMBERS='caddy ferroping'
