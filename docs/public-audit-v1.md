# Municipal publication audit protocol v1

This profile defines the records produced by the Rust CMS and checked by `witnessd` and `witnessctl`. The municipality and chain IDs identify the installation and its particular history. Independently confirm the municipality ID, chain ID, and key fingerprint before using them as a trust anchor.

## Encoding

Use deterministic CBOR under RFC 8949 §4.2.1. The structures below are arrays in the exact order given. Integers are unsigned 64-bit values in their shortest encoding. Byte and text strings and arrays use definite lengths and shortest length encodings. JSON, maps, floats, tags, trailing bytes, and noncanonical encodings are invalid as signature input. Text uses valid UTF-8 with no normalization. UUIDs are 16 raw bytes in RFC UUID byte order. Digests are 64 raw bytes, and timestamps are UTC Unix milliseconds. Use CBOR null for every empty slot shown. The only algorithm identifiers in this profile are hash ID `1` for SHA3-512 and signature ID `1` for pure ML-DSA-87. The namespaces for the two IDs are independent. [RFC 8949](https://www.rfc-editor.org/rfc/rfc8949.html#section-4.2.1) [NIST FIPS 202](https://doi.org/10.6028/NIST.FIPS.202) [NIST FIPS 204 and errata](https://csrc.nist.gov/pubs/fips/204/final)

The shared prefix is `[1, type, 1, 1, municipality, chain, key_fingerprint]`. Append the fields in the table to that prefix.

| Type | Fields following the prefix |
| --- | --- |
| 1, event | `sequence, predecessor, event_uuid, issued_at, employee_uuid_or_null, operation, resource_or_day_or_null, subject_uuid_or_part_or_null, operation_details_or_null` |
| 2, checkpoint | `sequence, event_digest, issued_at` |
| 3, document manifest | `document_uuid, version_uuid, media_type, byte_length, document_digest, event_sequence, event_digest` |
| 4, site payload statement | `checkpoint_sequence, checkpoint_digest, metadata_byte_length, metadata_digest` |

Event operation IDs are `0` genesis, `1` publish, `2` remove, `3` editorial provenance policy, `4` editorial batch fragment, and `5` daily traffic fragment. Resource IDs are `1` site settings, `2` page, `3` document, `4` record, `5` ordinance item, and `6` virtual host. The settings resource uses the all-zero UUID. The genesis event has sequence zero, a zero-filled predecessor, and null in the employee, resource, subject, and details slots. Null in the employee slot identifies a system action. A document publication uses the tuple `[byte_length, document_digest]` as its details. The publication event UUID serves as the document version UUID. Each additional event increments the sequence exactly once and names its predecessor's digest. Wall-clock order has no bearing on sequence continuity.

Each virtual host has a stable subject UUID. Creating a host or changing its hostname or home page emits a publish event. Withdrawing it emits a remove event. These events use null details. Upgrade readers to recognize resource 6 before publishing a virtual host. The signed site payload includes a `virtual_hosts` array of `id`, `hostname` and `home` objects ordered by host UUID. The field is omitted when there are no additional hosts, preserving older snapshot bytes. The primary home page remains in `settings.home`.

Editorial policy events use a null resource, a policy epoch UUID for the subject, and a Boolean indicating whether collection is enabled. Editorial batch fragments use a null resource and the batch UUID for their subject. The operation details are `[zero_based_part, is_last, data_bytes]`. Concatenate the data from consecutive parts to obtain one UTF-8 JSON batch. This supports inputs larger than a wire frame without hashing each keystroke. Editorial-only checkpoints cover the log and carry no site snapshot.

```text
event_digest = SHA3-512(ASCII("GR-MUNICIPAL-AUDIT-EVENT-v1") || 00 || canonical_event)
key_fingerprint = SHA3-512(ASCII("GR-MUNICIPAL-SIGNING-KEY-v1") || 00 || CBOR([1, raw_public_key]))
document_digest = SHA3-512(exact_original_bytes)
checkpoint_digest = SHA3-512(ASCII("GR-MUNICIPAL-SITE-PAYLOAD-CHECKPOINT-v1") || 00 || canonical_checkpoint)
metadata_digest = SHA3-512(exact_snapshot_metadata_bytes)
```

Pure ML-DSA signs canonical checkpoint, manifest, and payload statement bytes directly. Pass the following ASCII strings as the ML-DSA context parameter. The terminating NUL in a language string representation is outside the context.

| Purpose | Context |
| --- | --- |
| Checkpoint | `GR-MUNICIPAL-CHECKPOINT-v1` |
| Document manifest | `GR-MUNICIPAL-DOCUMENT-MANIFEST-v1` |
| Site payload statement | `GR-MUNICIPAL-SITE-PAYLOAD-v1` |
| Reserved for key transition | `GR-MUNICIPAL-KEY-TRANSITION-v1` |
| Reserved for witness receipt | `GR-MUNICIPAL-WITNESS-RECEIPT-v1` |
| Reserved for peer verification response | `GR-MUNICIPAL-VERIFICATION-RESPONSE-v1` |

Keys are the raw 2,592-byte FIPS 204 public keys. Signatures are 4,627 bytes. The signing provider loads keys through the ML-DSA-87 SubjectPublicKeyInfo format with absent parameters. The verifier rejects key, algorithm, version, purpose, and chain mismatches. Key transitions, receipts, and signed peer statements remain reserved in this implementation. An existing identity cannot be replaced through the CMS. [RFC 9881](https://www.rfc-editor.org/rfc/rfc9881.html) [OpenSSL ML-DSA implementation](https://docs.openssl.org/3.5/man7/EVP_SIGNATURE-ML-DSA/)

## Publication transaction

The CMS serializes approval under its existing SQLite writer lock. It checks the account's current role, validates the resulting site, and checks base revisions against the current database. It computes the original document digest and creates the canonical records and signatures for the accepted batch. It commits the content, ledger, public change history, generated crawler files, and replication delta together. An error rolls the transaction back. Draft work advances the public chain only while Full Editorial Provenance is enabled.

The CMS signs at genesis and at the end of each committed public batch. A signed checkpoint commits to the history through that sequence. A verifier must follow the intervening links to establish coverage of an earlier event. A document manifest separately authenticates that version's original bytes and the matching publication commitment.

## Public HTTP and WebSocket

`GET /audit/head` gives the current identity and signed head. `/audit/genesis`, `/audit/events/{sequence}`, and `/audit/checkpoints/{sequence}` allow individual reads. Sequence numbers are decimal strings in JSON. Digests and fingerprints are lowercase hexadecimal. Canonical bytes, raw keys, and signatures use unpadded base64url in JSON. Verification bundles and raw artifacts are available beside a signed document. The public JSON and XML exports carry those bundles with the current document versions.

Open `/audit/stream` using a WebSocket. On public networks use WSS with TLS 1.3. Frames contain one deterministic CBOR message, limited to 8,192 bytes. A signed value below is the tuple `[canonical_bytes, signature_bytes]`.

| Message | Array form |
| --- | --- |
| Client hello | `[1, 0, municipality, chain, durable_position_or_null]` |
| Key | `[1, 1, raw_public_key]` |
| Event | `[1, 2, canonical_event_bytes, signed_checkpoint_or_null]` |
| Current signed head | `[1, 3, signed_checkpoint]` |
| Divergence | `[1, 4, reason, signed_head]` |

A durable position is `[sequence, digest]`. Null requests genesis. Divergence codes are `1` identity mismatch, `2` client ahead of the server, and `3` digest mismatch. A server sends its key before records, then successive events by sequence. At the head it sends regular signed head messages. The stream keeps the next sequence as its replay cursor, which also carries it into live publication. Connections and send times are bounded. A disagreement is saved as evidence. It conveys no instruction to delete or replace witness history.

A witness checks continuity, stores tentative events in a transaction, and commits only through a verified checkpoint. Its SQLite database stores canonical bytes verbatim with an eight-byte big-endian sequence index. Verify a witness database by walking events from genesis, recalculating the digests, and verifying its signed checkpoints against its independently configured key. Each witness writes its own database.

## Optional site payload

Both witness modes use the same WebSocket chain. A payload witness obtains each checkpoint's signed site payload statement from `GET /audit/payloads/{sequence}/manifest`, which returns `canonical` and `signature` in unpadded base64url. The statement binds the exact snapshot bytes to the previously verified municipal checkpoint. The witness uses the pinned municipal key and the payload context to verify it. Two witnesses can compare statements for the same checkpoint and retain both signatures as evidence if the statements disagree.

`GET /audit/payloads/{sequence}/site.json` supplies snapshot metadata in the version-1 witness format. Each entry in `assets` contains `mime`, `length` in unsigned bytes, and the lowercase hexadecimal SHA3-512 digest in `sha3_512`. Retrieve each raw asset through `GET /audit/payloads/{sequence}/assets/{asset_id}` and verify its length and digest. The `asset_id` is the lowercase hexadecimal storage ID. It is SHA3-512 for new image uploads and SHA-256 for legacy assets and PDFs. Payload metadata and assets may span arbitrary numbers of HTTP body chunks. A witness archives verified bytes by SHA3-512 and can reconstruct a self-contained recovery file offline. Public whole-site exports link to originals individually.

The CMS captures one snapshot per atomic publication checkpoint in the same transaction as the commit. A manifest HTTP 404 indicates no captured snapshot. HTTP 410 indicates a withheld snapshot or an original no longer retained by the publisher. The optional `GET /audit/payloads/{sequence}/removals` endpoint supplies the publisher's explanation for a withheld snapshot as newline-delimited JSON with one `kind` and opaque `id` pair per line. Kinds are `document`, `record` and `ordinance_item`. An absent or empty explanation still leaves a checkpoint-level warning. These availability reports do not attest to physical erasure or change the signed history. A witness warns and retries if an expected file has an HTTP 404 after verifying its manifest. The portable audit archive described below remains chain-only.

## Portable archive

`GET /audit/export` and `witnessctl export` write a complete checkpoint-covered history. Each message has a four-byte unsigned big-endian length, followed by exactly that many canonical CBOR message bytes. A bundle begins with a key message, contains a sequence of records with their checkpoints, and ends with a signed head and end of file. The authoritative event bytes and signatures are the same as on the public stream. Import checks the provided trust anchor and continuity, and permits repeated imports only while the previously stored records agree. Witness discrepancy observations export separately with `witnessctl evidence`.

## What verification establishes

A match under a pinned identity authenticates the observed publication history through the matching checkpoint. A signed fork or rollback can be detected by a witness that kept the earlier history. A new witness has no prior observation to compare. A server operator with a copied municipal key can sign future events, including contradictory histories. A compromised server can deliver unaudited content. Application signatures and WSS protect different boundaries. The installation has passive witnessing and does not enforce acknowledgment quorum or automatic recovery at startup.

The code and test suite include deterministic encoding checks, a SHA3-512 known-answer test, OpenSSL signature verification with context and wrong-key checks, and a CMS-to-witness integration test. The integration test exercises resume, rollback, and a fork signed with the same key.

## Daily traffic

Upgrade witnesses before the first operation 5 event. The four operation slots are `[5, utc_day, zero_based_part, [is_last, data_bytes]]`. The employee is null. UTC day zero starts on 1970-01-01. All parts are consecutive with the same day. The last part carries the single checkpoint signature covering the entire batch. This action carries no site payload.

Concatenate the fragments. The first two unsigned 64-bit big-endian integers give the number of previously introduced entries used and the total number of counters in the block. Next is a byte giving the counts encoding, 0 for packed bytes and 1 for a Zstandard frame. The difference between the two lengths gives the number of new dictionary entries. Each entry starts with a raw resource UUID followed by an action byte. The low six bits encode 0 for a page, 1 for a document description or 2 for an original file read. The top two bits encode the host scope. Binary `00` is the original single-site or historical combined series. Binary `01` is the primary on a multi-host deployment. Binary `10` is followed immediately by the 16 raw bytes of the published virtual host UUID. Reject `11` and unknown actions. A dictionary key consists of the scope, resource UUID and action. Upgrade readers before publishing host-specific reports. Append entries in order and retain them across reports on this chain.

The remainder is the counts stream. After optional decompression, read one unsigned LEB128 daily count per dictionary position in order, including zeros. Reject missing or excess bytes, overflow, inconsistent dictionary lengths and missing or reordered fragments. `witnessctl traffic LOG` verifies the chain and outputs the nonzero unscoped counts as CSV. Append `primary` or a virtual host UUID to select another series. Private hourly checkpoints never enter this protocol.
