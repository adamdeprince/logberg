#!/bin/sh
# Install as /usr/local/sbin/muni-certbot-hook. Pass it to Certbot for each Muni lineage.
set -eu
umask 077

root=${MUNI_HTTPS_CERT_DIR:-/etc/muni/tls}
group=${MUNI_TLS_GROUP:-muni}
lineage=${RENEWED_LINEAGE:?Certbot must provide RENEWED_LINEAGE}
host=${lineage##*/}
case "$host" in
    ''|.*|*.|*[!a-z0-9.-]*) echo "Use the exact DNS hostname as the Certbot certificate name" >&2; exit 1 ;;
esac

install -d -m 0750 -g "$group" "$root"
exec 9>"$root/.deploy.lock"
flock -x 9

if [ -e "$root/$host" ] && [ ! -L "$root/$host" ]; then
    echo "Expected a managed symlink at $root/$host" >&2
    exit 1
fi
previous=$(readlink "$root/$host" || true)
generation=$(mktemp -d "$root/.certificate-$host.XXXXXXXX")
trap 'rm -f -- "$generation/fullchain.pem" "$generation/privkey.pem" "$generation/link"; rmdir -- "$generation"' EXIT
install -m 0640 -g "$group" "$lineage/fullchain.pem" "$generation/fullchain.pem"
install -m 0640 -g "$group" "$lineage/privkey.pem" "$generation/privkey.pem"
chgrp "$group" "$generation"
chmod 0750 "$generation"

# Check the certificate and key before publishing the pair as one filesystem generation.
openssl x509 -in "$generation/fullchain.pem" -checkend 0 -noout
openssl x509 -in "$generation/fullchain.pem" -checkhost "$host" -noout
certificate_key=$(openssl x509 -in "$generation/fullchain.pem" -pubkey -noout)
private_public_key=$(openssl pkey -in "$generation/privkey.pem" -pubout)
if [ "$certificate_key" != "$private_public_key" ]; then
    echo "Certificate and private key do not match for $host" >&2
    exit 1
fi
ln -s "${generation##*/}" "$generation/link"
mv -Tf -- "$generation/link" "$root/$host"
trap - EXIT
case "$previous" in
    */*) ;;
    ".certificate-$host."*)
        rm -f -- "$root/$previous/fullchain.pem" "$root/$previous/privkey.pem"
        rmdir -- "$root/$previous"
        ;;
esac
