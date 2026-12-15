# shellcheck disable=SC2034 # read by world_respond in scenario-base.sh
# A second run: ferroping-net already exists (made by the first run), and the
# proxy is not found. The menu must not offer to create it again, and picks it.
NETWORKS='web ferroping-net'
NET_web_SUBNETS='172.20.0.0/16'
NET_ferroping_net_SUBNETS='172.31.0.0/16' NET_ferroping_net_MEMBERS='ferroping'
