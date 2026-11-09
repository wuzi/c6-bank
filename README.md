# c6-bank

Async Rust SDK for C6 Bank Pix. Supports due-date charges (`cobv`), received Pix queries and Pix webhook configuration. Uses Rust 2024, reqwest 0.13 and rustls mutual TLS.

```toml
[dependencies]
c6-bank = "0.3.4"
```

```rust,no_run
use c6_bank::{Client, DueChargeRequest};

# async fn example() -> Result<(), Box<dyn std::error::Error>> {
let client = Client::builder(
    std::env::var("C6_CLIENT_ID")?,
    std::env::var("C6_CLIENT_SECRET")?,
)
.identity_pem(
    &std::fs::read("client-certificate.pem")?,
    &std::fs::read("client-private-key.pem")?,
)?
.build()?; // Sandbox by default.

// Persist this ID and the full request before sending. A retry uses the same ID.
let txid = "12345678901234567890123456789012";
let request: DueChargeRequest = serde_json::from_str(r#"{
  "calendario": {"dataDeVencimento": "2026-10-01", "validadeAposVencimento": 90},
  "devedor": {
    "nome": "Example Customer", "cpf": "12345678909",
    "logradouro": "Rua Exemplo, 10", "cidade": "Recife", "uf": "PE", "cep": "50000000"
  },
  "valor": {"original": "10.01"},
  "chave": "your-registered-pix-key"
}"#)?;
match client.put_due_charge(txid, &request).await {
    Ok(charge) => println!("{}: {}", charge.txid, charge.status),
    Err(error) if error.is_indeterminate() => {
        // Read the SAME ID; compare the bank result with the persisted request.
        // If GET also fails, retain the pending attempt and reconcile later.
        let existing = client.get_due_charge(txid).await?;
        println!("Reconcile {}: {}", existing.txid, existing.status);
    }
    Err(error) => return Err(error.into()),
}
# Ok(()) }
```

Supply CNPJ instead of CPF for a legal entity. C6's inline PUT example lists CPF, while its reusable debtor schema supports CPF or CNPJ. Send exactly one. All amounts and percentages are decimal strings; the SDK never converts them through floating point. Unknown response status values and extra fields are retained. Identity fields required to reconcile charges and receipts remain required during deserialization; optional response metadata may be absent.

## Client and errors

`Client` is cloneable. Clones share the connection pool and an expiry-aware OAuth token cache. Concurrent refresh requests use one authentication call. Authentication posts `grant_type=client_credentials`, `client_id` and `client_secret` as a form to `/v1/auth/`.

`Environment::Production` explicitly selects production. `base_url`, `auth_url`, `timeout`, `operation_timeout`, `add_root_certificate_pem` and `http_client` support controlled environments and testing. The default transport requires a PEM certificate chain and unencrypted PEM private key, checks server certificates, disables redirects and automatic retries, and has a 30-second HTTP-attempt timeout (`timeout`). An injected HTTP client replaces these transport settings: the caller must configure its mTLS identity, timeout, redirect policy and retry policy. Never use insecure certificate validation in production.

Every logical operation also has one 60-second deadline (`operation_timeout`) covering the token-cache lock wait, OAuth, resource dispatch and required JSON decoding. This SDK deadline applies to both default and injected transports; it does not reconfigure an injected client's own policies. The budget does not restart between phases or body chunks. Zero or unrepresentable operation durations return `Configuration`; invalid attempt durations are rejected when building the default transport. Cancelling an operation drops its owned work and releases token locks, without background replay.

Success JSON accumulation is bounded to 64 KiB for OAuth and 10 MiB for resource responses. These are SDK retention ceilings, not published bank response maxima. Declared oversize responses fail before body consumption, and streamed bodies are checked before buffer growth; a complete bounded body is required for JSON decoding. OAuth body/read/decode failures retain the received status and `Retry-After` in `Authentication`. Resource failures use `Decode`, indeterminate only for mutations. Non-success bodies are not collected, and status-only success operations do not require JSON decoding.

Errors deliberately omit server bodies, URLs, credentials and raw transport details. `status()` exposes the HTTP status, `retry_after()` retains the native `Retry-After` value, and `is_not_found()` identifies 404. `is_indeterminate()` flags mutation transport errors, HTTP 408/5xx and invalid success responses. Reconcile through GET using the original transaction ID. A 401 conditionally clears the rejected cached token without replaying the failed operation or erasing a newer token. Waiting for concurrent refresh is bounded by the original deadline; a received 401 and its `Retry-After` remain authoritative if that wait expires. Authentication expiration before resource dispatch is definitive; expiration after a mutation may have been dispatched is indeterminate. Authentication failures occur before the mutation is sent.

## Operations

- `authenticate`: validates mTLS/OAuth without exposing a token.
- `list_due_charges`: paginated `GET /v2/pix/cobv`; `DueChargeQuery` supports UTC bounds, optional status, and page/size fields. C6 returns the required array as `cobs`, mapped to Rust `DueChargePage::cobvs`. Missing or malformed arrays fail decoding, even when pagination reports zero items.
- `put_due_charge`, `get_due_charge`, `patch_due_charge`, `cancel_due_charge`: `/v2/pix/cobv/{txid}`. Cancellation is PATCH with `REMOVIDA_PELO_USUARIO_RECEBEDOR`.
- `get_pix`, `list_pix`: `/v2/pix/pix/{e2eid}` and `/v2/pix/pix`. `PixQuery` sends `inicio`, `fim`, optional `txid`, and `paginacao.paginaAtual` / `paginacao.itensPorPagina`. Pages start at zero. Process each page durably before advancing; use returned pagination metadata.
- `put_webhook`, `get_webhook`, `delete_webhook`: `/v2/pix/webhook/{chave}`. This is the Pix webhook API, distinct from C6's generic `/v1/webhooks` service.

The SDK does not create transaction IDs, automatically retry mutations, initiate refunds or apply business-specific settlement rules. A received webhook is a hint: fetch the receipt and charge from C6 and verify their identity, receiving key and amounts before recording payment. Preserve receipt value components and refund metadata for reconciliation.

### Receipt queries and migration from 0.2

C6 accepts whole-second receipt query bounds. `list_pix` parses RFC3339 bounds,
converts offsets to UTC and truncates fractional seconds on both bounds before
sending them. Invalid dates or a start later than the end return `Configuration`
without an OAuth or API request. Receipt timestamps in responses retain their
original precision.

Persist the same whole-second bounds in polling checkpoints. Truncating the start
can include receipts from earlier in that second; truncating the end defers the
rest of that second to the next window. Overlap adjacent windows and deduplicate
by `endToEndId` to account for boundary receipts and delayed visibility.

In 0.3, `Pagination::quantidade_total_de_itens` is `Option<u64>`. C6 omits this
field from some received-Pix pages. `None` means the count is unknown; do not
treat it as an empty result. Use `quantidade_de_paginas` to decide when to stop,
and retain count consistency checks when a count is supplied. Other pagination
fields and authoritative receipt identity fields remain required.

## Sandbox and manual webhook setup

Set `C6_CLIENT_ID`, `C6_CLIENT_SECRET`, `C6_CERT_PATH`, `C6_KEY_PATH`. Both helpers reject production; `C6_ENV` must be absent or `sandbox`.

```sh
# Fetch an existing charge or receipt without printing sensitive response bodies.
cargo run --example sandbox -- get-charge EXISTING_TXID
cargo run --example sandbox -- get-pix EXISTING_END_TO_END_ID

# Register and verify your HTTPS callback manually.
cargo run --example sandbox -- set-webhook REGISTERED_PIX_KEY https://your-service.example/callback
cargo run --example sandbox -- get-webhook REGISTERED_PIX_KEY
```

Before production, validate a due-charge lifecycle against C6 sandbox with your actual account credentials: create a charge with a caller-persisted ID, GET it, PATCH it, and cancel a separate unpaid test charge. Exercise payment and receipt queries, paginate a known time window, and capture the real notification contract. The supplied C6 notification schema includes an `information` field containing JSON as a string; do not assume that a callback always matches a bare Pix object. Confirm callback delivery and authorization requirements with C6. These live checks require bank access and are not substitutes for the local test suite.

## Repeatable sandbox homologation

`examples/homologation.rs` fixes the origin to C6 sandbox and forbids URL overrides.
It never retries mutations. Run each operation separately, review its actual HTTP
evidence, and stop when any operation fails. This harness covers only due-date Pix,
receipts and Pix webhook configuration. It does not create payments or simulate
receipt/callback delivery.

The example reads a single JSON object from **stdin**. Supply credentials and PEM
contents through an inherited pipe/FD from a protected secret process; do not put
secrets in shell arguments, command history or files. Never enable shell tracing.
The following is the input schema, with placeholders rather than credentials:

```json
{
  "client_id": "<sandbox client id>",
  "client_secret": "<sandbox client secret>",
  "certificate_pem": "<PEM certificate chain>",
  "private_key_pem": "<unencrypted PEM private key>",
  "receipt_e2eid": null,
  "fixture": {
    "charge_txid": "<26..35 alphanumeric characters>",
    "cancel_txid": "<different 26..35 alphanumeric characters>",
    "charge": {
      "calendario": {"dataDeVencimento": "<future YYYY-MM-DD>"},
      "devedor": {
        "nome": "<bank-approved sandbox debtor>", "cpf": "<sandbox CPF>",
        "logradouro": "<sandbox address>", "cidade": "<city>", "uf": "<UF>", "cep": "<CEP>"
      },
      "valor": {"original": "1.00"},
      "chave": "<registered sandbox Pix key>"
    },
    "updated_amount": "1.01",
    "updated_due_date": "<different future YYYY-MM-DD>",
    "inicio": "<RFC3339 query start>",
    "fim": "<RFC3339 query end>",
    "webhook_url": "https://<your sandbox callback host>/pix"
  }
}
```

Use either CPF or CNPJ. The harness enforces the application defaults on both test
charges: 90 days after due date, 2% fine (`modalidade=2`), and 1% monthly interest
(`modalidade=3`). Keep the fixture identical for the entire run; `receipt_e2eid`
is outside it so a receipt observed after payment can be supplied later. The
fixture identity is SHA-256 hashed; raw debtor data and Pix keys are not persisted.

Create the ignored parent directory with private permissions, then pipe the same
protected JSON into each invocation (the commands below only illustrate arguments):

```sh
mkdir -m 700 .homologation
cargo run --example homologation -- .homologation/run-001 init
cargo run --example homologation -- .homologation/run-001 auth
```

Run the following cases in order; each line names an `OPERATION` argument:

1. `create`, `get`, `patch-amount`, `patch-date`, `get`.
2. `create-cancel`, `get-cancel`, `cancel`, `get-cancel`. Cancellation first checks
   that this separate charge is active and has no receipts, then confirms removal.
3. `list-charges`. It requests one item per page and follows the bank's returned
   page count, validating page metadata before advancing. An empty page is
   reported as observed; it does not prove a multi-page scenario.
4. After an actual sandbox payment, provide its `receipt_e2eid` and run `receipt`.
   The returned end-to-end ID and txid must match. Run `list-receipts` for the
   configured time window; its outcome records pages and receipt count.
5. `webhook-save`, `webhook-put`, `webhook-get`, `webhook-delete`,
   `webhook-restore`. **Always restore after a webhook test, including a failed
   or uncertain test.** Restore reads the saved previous configuration, reapplies
   it (or restores absence), and verifies through GET. Delivery remains a separate
   live check.

`identity.json` durably persists both txids and the fixture hash before any bank
mutation. Each mutation reserves an exclusive `*.attempt.json` before dispatch
and writes a new immutable `*.outcome.json` afterward. A timeout/408/5xx/malformed
success is recorded as uncertain; a process interruption leaves pending state.
**Any existing attempt blocks a second dispatch, even after a failed outcome.
An unresolved earlier attempt also blocks later mutations; read operations and
webhook restoration remain available.**
Never delete attempts, change txids, or rerun a mutation to recover an ambiguous
result. Use `reconcile-charge`, `get-cancel`, or `webhook-get` to inspect current
bank state. A successful reconciliation does not automatically authorize replay.
An `active.lock` prevents simultaneous invocations; after a process crash, inspect
that the process has exited before manually removing only that stale lock.

Each invocation writes private JSON Lines under `evidence/`, with actual HTTP
method, static route template, observed timestamp, received status and an
allowlisted projection of the **actual** response JSON. It never reconstructs a
response from a request or DTO. OAuth tokens, credentials, private keys, QR payloads,
identifiers and unknown fields are removed/redacted. Non-success bodies and
status-only bodies are not collected (`body: null`); no HTTP response means no
fabricated HTTP event. A case outcome alone is not evidence of a received body. Read-only failures
are persisted before the error propagates, with an allowlisted `error_category`
and available `http_status`. An authentication failure with `http_status: null`
does not establish that the bank rejected the credentials; no status was received.
Only copy the `evidence/` files into a redacted report. The private
`webhook-previous.private.json` backup holds the prior callback URL for restoration
and must stay with the private run state. Generated state/evidence is ignored and
must never be committed. Keep the run directory mode 0700 and files mode 0600.

The SDK's optional `ClientBuilder::http_observer` provides these privacy projections
for custom harnesses. Its callback must be fast, nonblocking, and non-panicking.
It receives no request payloads, request URLs, headers, tokens or raw error bodies.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo test --example homologation
cargo test --features reqwest/native-tls # verify dependency feature unification
cargo test --features serde_json/arbitrary_precision # receipt/charge queries alongside precise-JSON consumers
cargo package
```

Tests use loopback HTTP and a generated private CA to prove mutual TLS for both OAuth and Pix calls. They exercise token singleflight/expiry, form encoding, uncertain mutations without replay, 401 invalidation, exact payloads, escaped key paths and optional response fields. They never connect to a bank or require production secrets.

MIT licensed.
