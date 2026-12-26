#!/usr/bin/env bash
source scripts/e2e/linux-common.sh
run_hub_case file_channel_negotiates_and_serves_history_over_a_real_socket
printf 'PASS hub WebSocket negotiation and file history response\n'
