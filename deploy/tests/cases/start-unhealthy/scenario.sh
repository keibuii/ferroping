# shellcheck disable=SC2034 # read by world_respond in scenario-base.sh
RUNNING='caddy\tcaddy:2\n'
NETWORKS='other web'
CNET_caddy_NETS='web'
NET_web_SUBNETS='172.20.0.0/16' NET_web_MEMBERS='caddy'
NET_other_SUBNETS='172.21.0.0/16' NET_other_MEMBERS='db'
HEALTH='starting'
