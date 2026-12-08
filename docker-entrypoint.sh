#!/bin/sh
set -eu

template_dir="${STARLING_TEMPLATE_DIR:-/etc/starling/templates}"
config_dir="${STARLING_CONFIG_DIR:-/etc/starling}"

render_template() {
    source=$1
    destination=$2
    awk -v domain="$DOMAIN" -v email="$ACME_EMAIL" '
        {
            gsub(/\$\{DOMAIN\}/, domain)
            gsub(/\$\{ACME_EMAIL\}/, email)
            print
        }
    ' "$source" >"$destination"
}

if [ -f "$template_dir/starling.conf" ]; then
    : "${DOMAIN:?DOMAIN must be set when a Starling config template is mounted}"
    if [ -z "${ACME_EMAIL:-}" ]; then
        ACME_EMAIL="${ADMIN_EMAIL:-admin@$DOMAIN}"
    fi
    export ACME_EMAIL

    mkdir -p "$config_dir/conf.d"
    render_template "$template_dir/starling.conf" "$config_dir/starling.conf"
    for template in "$template_dir"/conf.d/*.conf; do
        [ -f "$template" ] || continue
        render_template "$template" "$config_dir/conf.d/$(basename "$template")"
    done
fi

exec starling "$@"
