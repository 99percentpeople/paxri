#!/bin/sh
set -eu
umask 077

state_dir=/var/lib/paxri
config=$state_dir/config.toml
key=$state_dir/device.key

paxri config init "$config"
paxri identity "$key" >/dev/null
exec paxri-gateway --config "$config" --key "$key" "$@"
