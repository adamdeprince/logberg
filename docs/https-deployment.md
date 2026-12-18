# Sovereignty HTTPS deployment

## Direct customer deployments

The CMS can terminate TLS directly on port 443. One installation serves its public site and admin site on distinct DNS names, even when both names resolve to the same IP. The server selects the certificate and the application router using TLS SNI. A request whose HTTP authority differs from the selected virtual host receives HTTP 421. Native mode uses TLS 1.3 and HTTP/1.1, including WebSocket upgrades for `/audit/stream`.

Set these variables in `/etc/muni/muni.env` for the systemd example. Use your own DNS names and keep origins in the same form browsers serialize them, without a trailing slash or an explicit default port.

```ini
MUNI_PUBLIC_ORIGIN=https://example.gov
MUNI_ADMIN_ORIGIN=https://admin.example.gov
MUNI_PUBLIC_HTTPS_BIND=[::]:443
MUNI_HTTPS_CERT_DIR=/etc/muni/tls
```

Choose `0.0.0.0:443` for IPv4 only. If you use `[::]:443` with both A and AAAA records, verify your operating system accepts IPv4 on the listener as well. Install the systemd drop-in to grant port binding to the otherwise unprivileged `muni` service. Node-to-node replication retains its own listener, CA, and peer allowlist. [Systemd drop-in](../deploy/muni-native-https.conf)

Set `MUNI_ADMIN_HTTPS_BIND` for a separate staff HTTPS socket. Include any externally visible nondefault port in `MUNI_ADMIN_ORIGIN` or `MUNI_PUBLIC_ORIGIN`. With a shared address, SNI routes requests to both sites. With distinct addresses, each socket serves its own site. The older `MUNI_HTTPS_BIND` name is an alias for `MUNI_PUBLIC_HTTPS_BIND`.

Set `MUNI_PUBLIC_HTTP_BIND` to also serve the public site over plain HTTP. Requests are served over HTTP without a redirect. The native admin site uses HTTPS. The public HTTP origin defaults to the public hostname and the HTTP listener's port. Set `MUNI_PUBLIC_HTTP_ORIGIN` if the address visitors use differs, including for public form submissions.

```ini
MUNI_PUBLIC_HTTPS_BIND=0.0.0.0:443
MUNI_ADMIN_HTTPS_BIND=0.0.0.0:8443
MUNI_ADMIN_ORIGIN=https://admin.example.gov:8443
MUNI_PUBLIC_HTTP_BIND=0.0.0.0:80
```

For public HTTP with native admin HTTPS, set `MUNI_PUBLIC_HTTP_BIND`, set `MUNI_PUBLIC_ORIGIN` to the public HTTP origin, and configure only the admin HTTPS bind and certificate.

The native server selects `X25519MLKEM768` whenever a client advertises it. Rustls with AWS-LC offers the hybrid group first on outbound connections. TLS 1.3 clients that lack the hybrid group can negotiate a classical group. The CMS uses the same TLS 1.3 preference for replication and its outbound HTTPS client. The witness uses it to connect to public WSS streams and retrieve payloads. [RFC 10024](https://www.rfc-editor.org/rfc/rfc10024.html) · [Rustls AWS-LC key exchange groups](https://docs.rs/rustls/0.23.46/rustls/crypto/aws_lc_rs/kx_group/index.html)

## Additional public hostnames

Each [virtual host](../README.md#virtual-hosts) uses the public listener and the external public port. Point the additional DNS names at the deployment and provision a certificate for each. The staff hostname stays separate.

With native HTTPS, install each certificate under `MUNI_HTTPS_CERT_DIR/<hostname>/` using the generation layout below. The server checks for published hostnames and certificate changes every 30 seconds. A newly published name starts serving HTTPS once its certificate is ready. Other names keep working while you provision it. The SNI name and HTTP authority must agree.

With nginx, copy the public block from [the nginx example](../deploy/muni-nginx.conf) for each additional hostname. Change the server name and certificate paths, keep the same public upstream, and preserve the original `Host` header and WebSocket upgrades. Configure one admin block.

Once the first virtual host is published, requests must use a configured hostname, including health probes. Unknown or retired names receive HTTP 421 on HTTP listeners. Native HTTPS can reject the handshake first. For a local HTTP test with the default public port, use `curl -H 'Host: library.example.gov:3000' http://127.0.0.1:3000/`.

## Staff sign-in

Give staff the HTTPS URL from `MUNI_ADMIN_ORIGIN`. The admin listener can
stay on loopback behind nginx. For a local proxy, set
`proxy_set_header X-Real-IP $remote_addr;` in the staff location. Overwrite
any incoming value. The CMS ignores this header from non-loopback peers.

The CMS allows five immediate sign-in attempts per IPv4 address or IPv6 /64
and restores one attempt every ten seconds. Across the site, ten immediate
attempts are available and two are restored per second. Excess requests
receive HTTP 429. The budgets apply to all usernames. They protect the CPU
cost of password verification without imposing a username lockout.

Only a process-keyed hash and a refill time go into the in-memory source
table. Expired entries are removed on the next attempt. These counters never
enter the traffic database or witness log. Configure the proxy separately
to avoid recording request details. See the staff proxy header in
[the nginx example](../deploy/muni-nginx.conf).

## Automated certificate renewal

Run ACME outside the CMS. For Certbot on Linux, install [the deploy hook](../deploy/muni-certbot-hook.sh) as `/usr/local/sbin/muni-certbot-hook` with mode 0755. The hook uses GNU coreutils, `flock`, and OpenSSL. It stages a PEM chain and its matching key in a root-controlled directory readable by group `muni`, then atomically replaces the hostname symlink. Certbot retains its own certificate archive.

Create one lineage per hostname. For HTTP-01, make port 80 reachable from the internet while Certbot runs. The standalone challenge responder needs its own port 80 binding. If the CMS also serves public HTTP on port 80, use a supported DNS-01 plugin or give the challenge responder a separate address.

```sh
sudo certbot certonly --standalone --cert-name example.gov -d example.gov \
  --deploy-hook /usr/local/sbin/muni-certbot-hook
sudo certbot certonly --standalone --cert-name admin.example.gov -d admin.example.gov \
  --deploy-hook /usr/local/sbin/muni-certbot-hook
sudo certbot renew --dry-run
```

Enable the renewal timer for your Certbot installation. The CMS checks for new certificate generations every 30 seconds. It loads a new pair for each hostname only after the keys and names validate, and keeps its previous in-memory configuration if the replacement fails. If you use another ACME client, publish each hostname as a symlink to an immutable directory containing `fullchain.pem` and `privkey.pem`. Publish the replacement in one symlink rename. Give the CMS read access to the TLS credentials only and keep the ACME account credentials with the ACME client. [Certbot renewal documentation](https://eff-certbot.readthedocs.io/en/stable/using.html#renewing-certificates)

For an existing Certbot lineage, install its current certificate before starting native HTTPS. Run this for each hostname with its own lineage path.

```sh
sudo env RENEWED_LINEAGE=/etc/letsencrypt/live/example.gov /usr/local/sbin/muni-certbot-hook
```

Probe each hostname from outside the deployment after initial issuance and after renewal. With an OpenSSL client that supports the hybrid group, force the desired group and fail on trust or hostname errors.

```sh
openssl s_client -connect example.gov:443 -servername example.gov \
  -tls1_3 -groups X25519MLKEM768 -verify_hostname example.gov -verify_return_error </dev/null
openssl s_client -connect admin.example.gov:443 -servername admin.example.gov \
  -tls1_3 -groups X25519MLKEM768 -verify_hostname admin.example.gov -verify_return_error </dev/null
```

Check the negotiated group, certificate validity, and verification result. Exercise staff sign-in on the admin hostname and witness collection on the public hostname. For high-traffic installations, `MUNI_HTTPS_PENDING_HANDSHAKES` sets the number of concurrent incomplete handshakes per process. The default of 128 bounds cryptographic work and in-process connections waiting for a ClientHello. An individual handshake has a 15-second deadline. Completed HTTPS and WebSocket connections release the handshake slot.

## Shared nginx demo host

Leave the native HTTPS binds and `MUNI_HTTPS_CERT_DIR` unset. Run one CMS process and database per demo. Give each process its own loopback port pair and distinct external HTTPS origins. For example, the first instance can use `127.0.0.1:3000` and `127.0.0.1:3001`. The second can use `127.0.0.1:3010` and `127.0.0.1:3011`.

Use [the nginx example](../deploy/muni-nginx.conf). Define the WebSocket upgrade map once in nginx's `http` context. Copy the two server blocks for each demo, replacing the hostnames, certificate paths, and upstream ports. Keep the CMS listeners private and forward WebSocket upgrades on the public and admin hosts. The public host carries audit and emergency updates. The admin host carries preview and conflict updates. nginx owns HTTPS certificates and renewal in this mode. If its linked TLS library supports the hybrid group, configure it there and verify the external handshake. The CMS's Rust TLS settings apply to connections it terminates or initiates. [nginx TLS configuration](https://nginx.org/en/docs/http/ngx_http_ssl_module.html#ssl_ecdh_curve)

## Transition to post-quantum server authentication

Hybrid key exchange provides post-quantum protection for connections that negotiate it. The conventional public X.509 certificates deployed by this workflow still use conventional server authentication. This is separate from the municipal records signatures and staff authenticator.

Let's Encrypt is targeting early February 2027 for general availability of ML-DSA Merkle Tree Certificates. Its December 3 announcement ties the timing to implementation, browser, and root-program readiness. MTC support is tracked separately in rustls. [Let's Encrypt announcement](https://letsencrypt.org/2026/12/03/crypto-algorithms) · [Rustls MTC tracking](https://github.com/rustls/rustls/issues/3079)

Keep MTC issuance, credential loading, and TLS negotiation in the ACME and transport layers. Before enabling MTCs for a customer, verify the published ACME profile with a client that supports ML-DSA and acquisition of landmark-relative certificates. Require the profile when testing so an ordinary certificate cannot satisfy the test. Confirm that the TLS library can serve the issued authentication material and that target browsers trust and negotiate it on both hostnames. Exercise renewal and WebSocket reconnection in staging before changing production. Keep the CMS routes, database, records-signing identity, and staff authorization independent of the certificate transition. [IETF MTC draft](https://datatracker.ietf.org/doc/html/draft-ietf-plants-merkle-tree-certs)
