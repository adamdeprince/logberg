#!/bin/sh
set -eu

# A single certificate covers both names. Switch from the staging certificate
# only when Certbot has issued a certificate valid for both virtual hosts.
lineage=/etc/letsencrypt/live/gullinkambi-vermont.goblinreactor.com
[ "${RENEWED_LINEAGE:-}" = "$lineage" ] || exit 0
for name in gullinkambi-vermont.goblinreactor.com admin.gullinkambi-vermont.goblinreactor.com; do
    openssl verify -verify_hostname "$name" -untrusted "$lineage/chain.pem" "$lineage/cert.pem"
done
cd /etc/gullinkambi
previous=$(readlink tls)
ln -sfn "$lineage" tls.next
mv -Tf tls.next tls
if ! nginx -t || ! systemctl reload nginx; then
    ln -sfn "$previous" tls.next
    mv -Tf tls.next tls
    exit 1
fi
