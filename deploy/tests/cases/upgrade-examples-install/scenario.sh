# shellcheck disable=SC2034 # read by world_respond in scenario-base.sh
ALL_CONTAINERS='caddy\tcaddy:2\nexamples-ferroping-1\tghcr.io/keibuii/ferroping:0.4\n'
INSTALL_NAME='examples-ferroping-1'
FERROPING_LABELS='{"com.docker.compose.project":"examples","com.docker.compose.project.config_files":"'"$WORK"'/install/docker-compose.yml","com.docker.compose.project.working_dir":"'"$WORK"'/install","com.docker.compose.service":"ferroping"}'
