#!/bin/sh
set -eu

case "${RENEWED_LINEAGE:-}" in
    /etc/letsencrypt/live/logberg.goblinreactor.com|/etc/letsencrypt/live/admin.logberg.goblinreactor.com) ;;
    *) exit 0 ;;
esac
nginx -t
systemctl reload nginx
