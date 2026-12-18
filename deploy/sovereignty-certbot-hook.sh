#!/bin/sh
set -eu

case "${RENEWED_LINEAGE:-}" in
    /etc/letsencrypt/live/sovereignty.goblinreactor.com|/etc/letsencrypt/live/admin.sovereignty.goblinreactor.com) ;;
    *) exit 0 ;;
esac
nginx -t
systemctl reload nginx
