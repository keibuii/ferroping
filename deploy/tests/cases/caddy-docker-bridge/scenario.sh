# shellcheck disable=SC2034 # read by world_respond in scenario-base.sh
RUNNING='caddy\tcaddy:2\n'
NETWORKS='web'
CNET_caddy_NETS='bridge'
NET_web_SUBNETS='172.20.0.0/16' NET_web_MEMBERS='app'
NET_ferroping_net_SUBNETS='172.31.0.0/16' NET_ferroping_net_GATEWAYS='172.31.0.1'
