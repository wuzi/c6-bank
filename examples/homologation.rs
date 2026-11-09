//! Sandbox-only homologation. Credentials arrive through stdin, never arguments.
use c6_bank::{Adjustment, Client, DueChargeQuery, DueChargeRequest, PixQuery};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
type Failure = Box<dyn std::error::Error>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    client_id: String,
    client_secret: String,
    certificate_pem: String,
    private_key_pem: String,
    fixture: Fixture,
    receipt_e2eid: Option<String>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    charge_txid: String,
    cancel_txid: String,
    charge: DueChargeRequest,
    updated_amount: String,
    updated_due_date: String,
    inicio: String,
    fim: String,
    webhook_url: Option<String>,
}
fn sandbox_environment(value: Option<&str>) -> Result<(), Failure> {
    match value {
        None | Some("sandbox") => Ok(()),
        _ => Err("homologation only permits C6_ENV=sandbox".into()),
    }
}
fn create_json(path: &Path, value: &Value) -> Result<(), Failure> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    serde_json::to_writer(&mut file, value)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    fs::File::open(path.parent().ok_or("missing parent")?)?.sync_all()?;
    Ok(())
}
struct RunState {
    path: PathBuf,
}
impl RunState {
    fn open(path: &Path, identity: &Value) -> Result<Self, Failure> {
        if !path.exists() {
            fs::create_dir(path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
        if fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err("state directory cannot be a symlink".into());
        }
        if fs::metadata(path)?.permissions().mode() & 0o077 != 0 {
            return Err("state directory must have mode 0700".into());
        }
        let manifest = path.join("identity.json");
        if manifest.exists() {
            let existing: Value = serde_json::from_slice(&fs::read(manifest)?)?;
            if &existing != identity {
                return Err("immutable run fixture differs; do not replace txids after an uncertain operation".into());
            }
        } else {
            create_json(&manifest, identity)?;
        }
        Ok(Self { path: path.into() })
    }
    fn begin_mutation(&self, operation: &str) -> Result<(), Failure> {
        // Restoration is cleanup and remains available after an uncertain webhook
        // test. All other new mutations stop when any earlier attempt is unresolved.
        if operation != "webhook-restore" {
            for entry in fs::read_dir(&self.path)? {
                let entry = entry?;
                let name = entry.file_name();
                if let Some(previous) = name.to_str().and_then(|s| s.strip_suffix(".attempt.json"))
                {
                    let outcome = fs::read(self.path.join(format!("{previous}.outcome.json")))
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
                    if !outcome.is_some_and(|v| v["result"] == "success") {
                        return Err("earlier mutation remains unresolved; only reads and webhook restoration are permitted".into());
                    }
                }
            }
        }
        create_json(&self.path.join(format!("{operation}.attempt.json")),&json!({"result":"pending","operation":operation}))
            .map_err(|_| "mutation already attempted or state could not be persisted; reconcile through GET, never replay".into())
    }
    fn outcome(&self, operation: &str, value: &Value) -> Result<(), Failure> {
        create_json(&self.path.join(format!("{operation}.outcome.json")), value)
    }
    fn require_success(&self, operation: &str) -> Result<(), Failure> {
        let value: Value = serde_json::from_slice(&fs::read(
            self.path.join(format!("{operation}.outcome.json")),
        )?)?;
        if value["result"] != "success" {
            return Err("prerequisite has not succeeded; reconcile first".into());
        }
        Ok(())
    }
}
struct Lock(PathBuf);
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
fn lock(path: &Path) -> Result<Lock, Failure> {
    let p = path.join("active.lock");
    create_json(&p, &json!({"pid":std::process::id()}))?;
    Ok(Lock(p))
}
fn validate_fixture(f: &mut Fixture) -> Result<(), Failure> {
    for txid in [&f.charge_txid, &f.cancel_txid] {
        if !(26..=35).contains(&txid.len()) || !txid.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err("txids must be 26..35 ASCII alphanumeric characters".into());
        }
    }
    if f.charge_txid == f.cancel_txid {
        return Err("cancellation requires a separate transaction ID".into());
    }
    for amount in [&f.charge.valor.original, &f.updated_amount] {
        let parts: Vec<_> = amount.split('.').collect();
        if parts.len() != 2
            || parts[0].is_empty()
            || parts[0].len() > 10
            || parts[1].len() != 2
            || !parts.iter().all(|s| s.bytes().all(|b| b.is_ascii_digit()))
            || amount.bytes().all(|b| b == b'0' || b == b'.')
        {
            return Err("positive decimal-string amounts with two places are required".into());
        }
    }
    for date in [&f.charge.calendario.data_de_vencimento, &f.updated_due_date] {
        chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| "invalid due date")?;
    }
    let start =
        chrono::DateTime::parse_from_rfc3339(&f.inicio).map_err(|_| "invalid start timestamp")?;
    let end = chrono::DateTime::parse_from_rfc3339(&f.fim).map_err(|_| "invalid end timestamp")?;
    if start > end {
        return Err("reversed list window".into());
    }
    let debtor = &f.charge.devedor;
    if debtor.cpf.is_some() == debtor.cnpj.is_some() || f.charge.chave.is_empty() {
        return Err("one sandbox debtor document and a registered sandbox key are required".into());
    }
    f.charge.calendario.validade_apos_vencimento = Some(90);
    f.charge.valor.multa = Some(Adjustment {
        modalidade: 2,
        valor_perc: "2.00".into(),
    });
    f.charge.valor.juros = Some(Adjustment {
        modalidade: 3,
        valor_perc: "1.00".into(),
    });
    if let Some(url) = &f.webhook_url {
        let url = reqwest::Url::parse(url).map_err(|_| "invalid webhook URL")?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("webhook URL must use HTTPS without userinfo, query or fragment".into());
        }
    }
    Ok(())
}
fn identity(f: &Fixture) -> Result<Value, Failure> {
    let digest = Sha256::digest(serde_json::to_vec(f)?);
    Ok(
        json!({"schema":1,"environment":"sandbox","charge_txid":f.charge_txid,"cancel_txid":f.cancel_txid,"fixture_sha256":format!("{digest:x}")}),
    )
}
fn check_charge(charge: &c6_bank::DueCharge, txid: &str, status: &str) -> Result<(), Failure> {
    if charge.txid != txid || charge.status != status {
        return Err("bank charge identity/status differs from the case".into());
    }
    Ok(())
}
fn next_page(p: Option<c6_bank::PixParameters>, current: u32) -> Result<bool, Failure> {
    let p = p
        .and_then(|p| p.paginacao)
        .ok_or("missing pagination metadata")?;
    if p.pagina_atual != current
        || p.quantidade_de_paginas > 10_000
        || p.itens_por_pagina != 1
        || (p.quantidade_de_paginas == 0 && current != 0)
        || (p.quantidade_de_paginas > 0 && current >= p.quantidade_de_paginas)
    {
        return Err("unexpected pagination metadata; stopped without advancing".into());
    }
    Ok(current + 1 < p.quantidade_de_paginas)
}
async fn execute(
    client: &Client,
    state: &RunState,
    f: &Fixture,
    op: &str,
    receipt_e2eid: Option<&str>,
) -> Result<Value, Failure> {
    let key = &f.charge.chave;
    match op {
        "auth" => {
            client.authenticate().await?;
        }
        "create" => {
            let c = client.put_due_charge(&f.charge_txid, &f.charge).await?;
            check_charge(&c, &f.charge_txid, "ATIVA")?;
        }
        "get" | "reconcile-charge" => {
            let c = client.get_due_charge(&f.charge_txid).await?;
            if c.txid != f.charge_txid {
                return Err("charge identity mismatch".into());
            }
        }
        "patch-amount" => {
            state.require_success("create")?;
            let c = client
                .patch_due_charge(
                    &f.charge_txid,
                    &json!({"valor":{"original":f.updated_amount}}),
                )
                .await?;
            check_charge(&c, &f.charge_txid, "ATIVA")?;
            let c = client.get_due_charge(&f.charge_txid).await?;
            if c.valor.as_ref().map(|v| v.original.as_str()) != Some(f.updated_amount.as_str()) {
                return Err("GET did not confirm the updated amount".into());
            }
        }
        "patch-date" => {
            state.require_success("create")?;
            let c = client
                .patch_due_charge(
                    &f.charge_txid,
                    &json!({"calendario":{"dataDeVencimento":f.updated_due_date}}),
                )
                .await?;
            check_charge(&c, &f.charge_txid, "ATIVA")?;
            let c = client.get_due_charge(&f.charge_txid).await?;
            if c.calendario
                .as_ref()
                .and_then(|v| v.get("dataDeVencimento"))
                .and_then(Value::as_str)
                != Some(f.updated_due_date.as_str())
            {
                return Err("GET did not confirm the updated due date".into());
            }
        }
        "create-cancel" => {
            let c = client.put_due_charge(&f.cancel_txid, &f.charge).await?;
            check_charge(&c, &f.cancel_txid, "ATIVA")?;
        }
        "cancel" => {
            state.require_success("create-cancel")?;
            let c = client.get_due_charge(&f.cancel_txid).await?;
            check_charge(&c, &f.cancel_txid, "ATIVA")?;
            if !c.pix.is_empty() {
                return Err("separate cancellation charge already has receipts".into());
            }
            let c = client.cancel_due_charge(&f.cancel_txid).await?;
            check_charge(&c, &f.cancel_txid, "REMOVIDA_PELO_USUARIO_RECEBEDOR")?;
            let c = client.get_due_charge(&f.cancel_txid).await?;
            check_charge(&c, &f.cancel_txid, "REMOVIDA_PELO_USUARIO_RECEBEDOR")?;
        }
        "get-cancel" => {
            let c = client.get_due_charge(&f.cancel_txid).await?;
            if c.txid != f.cancel_txid {
                return Err("charge identity mismatch".into());
            }
        }
        "list-charges" => {
            let mut page = 0;
            loop {
                let p = client
                    .list_due_charges(&DueChargeQuery {
                        inicio: f.inicio.clone(),
                        fim: f.fim.clone(),
                        status: None,
                        pagina_atual: page,
                        itens_por_pagina: 1,
                    })
                    .await?;
                if !next_page(p.parametros, page)? {
                    break;
                }
                page += 1;
            }
            return Ok(json!({"pages_observed":page+1}));
        }
        "receipt" => {
            let id = receipt_e2eid
                .filter(|s| !s.is_empty())
                .ok_or("receipt_e2eid must be supplied from an actual sandbox payment")?;
            let pix = client.get_pix(id).await?;
            if pix.end_to_end_id != id || pix.txid.as_deref() != Some(&f.charge_txid) {
                return Err("receipt does not belong to this test charge".into());
            }
        }
        "list-receipts" => {
            let mut page = 0;
            let mut count = 0;
            loop {
                let p = client
                    .list_pix(&PixQuery {
                        inicio: f.inicio.clone(),
                        fim: f.fim.clone(),
                        txid: None,
                        pagina_atual: page,
                        itens_por_pagina: 1,
                    })
                    .await?;
                count += p.pix.len();
                if !next_page(p.parametros, page)? {
                    break;
                }
                page += 1;
            }
            return Ok(json!({"pages_observed":page+1,"receipts_observed":count}));
        }
        "webhook-save" => {
            let previous = match client.get_webhook(key).await {
                Ok(w) => Some(w.webhook_url),
                Err(e) if e.is_not_found() => None,
                Err(e) => return Err(e.into()),
            };
            create_json(
                &state.path.join("webhook-previous.private.json"),
                &json!({"url":previous}),
            )?;
        }
        "webhook-put" => {
            state.require_success("webhook-save")?;
            let url = f.webhook_url.as_ref().ok_or("webhook_url is required")?;
            client.put_webhook(key, url).await?;
            let w = client.get_webhook(key).await?;
            if &w.webhook_url != url {
                return Err("GET did not confirm webhook URL".into());
            }
        }
        "webhook-get" => {
            let url = f.webhook_url.as_ref().ok_or("webhook_url is required")?;
            let w = client.get_webhook(key).await?;
            if &w.webhook_url != url {
                return Err("webhook URL differs from fixture".into());
            }
        }
        "webhook-delete" => {
            state.require_success("webhook-save")?;
            state.require_success("webhook-put")?;
            client.delete_webhook(key).await?;
            match client.get_webhook(key).await {
                Err(e) if e.is_not_found() => {}
                _ => return Err("GET did not confirm webhook deletion".into()),
            }
        }
        "webhook-restore" => {
            state.require_success("webhook-save")?;
            let previous: Value = serde_json::from_slice(&fs::read(
                state.path.join("webhook-previous.private.json"),
            )?)?;
            if let Some(url) = previous["url"].as_str() {
                client.put_webhook(key, url).await?;
                if client.get_webhook(key).await?.webhook_url != url {
                    return Err("previous webhook URL was not restored".into());
                }
            } else {
                match client.get_webhook(key).await {
                    Err(e) if e.is_not_found() => {}
                    Ok(_) => {
                        client.delete_webhook(key).await?;
                        match client.get_webhook(key).await {
                            Err(e) if e.is_not_found() => {}
                            _ => return Err("webhook absence was not restored".into()),
                        }
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
        _ => return Err("unknown homologation operation".into()),
    }
    Ok(json!({}))
}
fn is_mutation(op: &str) -> bool {
    matches!(
        op,
        "create"
            | "patch-amount"
            | "patch-date"
            | "create-cancel"
            | "cancel"
            | "webhook-put"
            | "webhook-delete"
            | "webhook-restore"
    )
}
async fn run_case(
    client: &Client,
    state: &RunState,
    f: &Fixture,
    op: &str,
    receipt: Option<&str>,
    sink_failed: &AtomicBool,
    read_outcome_path: Option<&Path>,
) -> Result<Value, Failure> {
    if is_mutation(op) || op == "webhook-save" {
        state.begin_mutation(op)?;
    }
    let result = execute(client, state, f, op, receipt).await;
    let outcome = match &result {
        Ok(details) => json!({"result":"success","details":details}),
        Err(e) => {
            let sdk_error = e.downcast_ref::<c6_bank::Error>();
            let category = match sdk_error {
                Some(c6_bank::Error::Configuration) => "configuration",
                Some(c6_bank::Error::Authentication { .. }) => "authentication",
                Some(c6_bank::Error::Http { .. }) => "http",
                Some(c6_bank::Error::Transport { .. }) => "transport",
                Some(c6_bank::Error::Decode { .. }) => "decode",
                Some(_) => "sdk_other",
                None => "case_validation",
            };
            json!({"result":if sdk_error.is_some_and(c6_bank::Error::is_indeterminate) {"uncertain"}else{"failed"},"error_category":category,"http_status":sdk_error.and_then(c6_bank::Error::status),"requires_reconciliation":is_mutation(op)})
        }
    };
    if sink_failed.load(Ordering::SeqCst) {
        return Err(
            "evidence persistence failed; preserve attempt state and reconcile through GET".into(),
        );
    }
    if is_mutation(op) || op == "webhook-save" {
        state.outcome(op, &outcome)?;
    } else {
        create_json(
            read_outcome_path.ok_or("missing read-only outcome path")?,
            &outcome,
        )?;
    }
    result?;
    Ok(outcome)
}
#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
async fn run() -> Result<(), Failure> {
    sandbox_environment(env::var("C6_ENV").ok().as_deref())?;
    for name in ["C6_BASE_URL", "C6_AUTH_URL"] {
        if env::var_os(name).is_some() {
            return Err("URL overrides are forbidden in homologation".into());
        }
    }
    let args: Vec<_> = env::args().skip(1).collect();
    if args.len() != 2 {
        return Err("usage: homologation PRIVATE_STATE_DIR OPERATION < protected-input.json (or pipe stdin)".into());
    }
    let op = &args[1];
    if ![
        "init",
        "auth",
        "create",
        "get",
        "reconcile-charge",
        "patch-amount",
        "patch-date",
        "create-cancel",
        "cancel",
        "get-cancel",
        "list-charges",
        "receipt",
        "list-receipts",
        "webhook-save",
        "webhook-put",
        "webhook-get",
        "webhook-delete",
        "webhook-restore",
    ]
    .contains(&op.as_str())
    {
        return Err("unknown operation".into());
    }
    let mut bytes = Vec::new();
    std::io::stdin().take(1_048_577).read_to_end(&mut bytes)?;
    if bytes.len() > 1_048_576 {
        return Err("stdin exceeds 1 MiB".into());
    }
    // Discard parser details because malformed credential JSON can contain secrets.
    let mut input: Input =
        serde_json::from_slice(&bytes).map_err(|_| "invalid protected stdin JSON")?;
    validate_fixture(&mut input.fixture)?;
    let state = RunState::open(Path::new(&args[0]), &identity(&input.fixture)?)?;
    let _lock = lock(&state.path)?;
    if op == "init" {
        println!("sandbox run initialized; transaction IDs persisted");
        return Ok(());
    }
    let evidence = state.path.join("evidence");
    if !evidence.exists() {
        fs::create_dir(&evidence)?;
        fs::set_permissions(&evidence, fs::Permissions::from_mode(0o700))?;
    }
    let mut index = 0;
    while evidence.join(format!("{op}-{index:04}.json")).exists() {
        index += 1;
    }
    let sink_path = evidence.join(format!("{op}-{index:04}.json"));
    // Reserve evidence before sending, and stream observations to a private file.
    let sink = Arc::new(std::sync::Mutex::new(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(sink_path)?,
    ));
    let sink_failed = Arc::new(AtomicBool::new(false));
    let failed = sink_failed.clone();
    let client = Client::builder(input.client_id, input.client_secret)
        .identity_pem(
            input.certificate_pem.as_bytes(),
            input.private_key_pem.as_bytes(),
        )?
        .http_observer(move |event| {
            let result = (|| -> std::io::Result<()> {
                let mut file = sink
                    .lock()
                    .map_err(|_| std::io::Error::other("evidence lock"))?;
                serde_json::to_writer(&mut *file, &event)?;
                file.write_all(b"\n")?;
                file.sync_all()
            })();
            if result.is_err() {
                failed.store(true, Ordering::SeqCst);
            }
        })
        .build()?;
    run_case(
        &client,
        &state,
        &input.fixture,
        op,
        input.receipt_e2eid.as_deref(),
        &sink_failed,
        Some(&evidence.join(format!("{op}-{index:04}.outcome.json"))),
    )
    .await?;
    println!("sandbox case completed; inspect redacted evidence and outcome files");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn temp() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "c6-harness-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&p).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        p
    }
    #[test]
    fn rejects_production_and_unknown_environments() {
        assert!(sandbox_environment(None).is_ok());
        assert!(sandbox_environment(Some("sandbox")).is_ok());
        for v in ["production", "prod", "https://baas-api.c6bank.info", ""] {
            assert!(sandbox_environment(Some(v)).is_err());
        }
    }
    #[test]
    fn identity_is_immutable_and_txids_are_persisted_before_dispatch() {
        let p = temp();
        let identity = json!({"charge_txid":"12345678901234567890123456","cancel_txid":"12345678901234567890123457"});
        let state = RunState::open(&p, &identity).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(p.join("identity.json")).unwrap()).unwrap(),
            identity
        );
        state.begin_mutation("create").unwrap();
        assert!(p.join("create.attempt.json").exists());
        assert!(RunState::open(&p, &json!({"charge_txid":"replacement"})).is_err());
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn uncertain_or_interrupted_mutations_cannot_be_replayed() {
        let p = temp();
        let identity = json!({"charge_txid":"12345678901234567890123456"});
        let state = RunState::open(&p, &identity).unwrap();
        state.begin_mutation("create").unwrap();
        assert!(state.begin_mutation("create").is_err());
        state
            .outcome("create", &json!({"result":"uncertain"}))
            .unwrap();
        let reopened = RunState::open(&p, &identity).unwrap();
        assert!(reopened.begin_mutation("create").is_err());
        assert!(
            reopened.begin_mutation("patch-date").is_err(),
            "an unresolved earlier mutation blocks subsequent changes"
        );
        assert!(
            reopened
                .outcome("create", &json!({"result":"success"}))
                .is_err()
        );
        fs::remove_dir_all(p).unwrap();
    }
    #[tokio::test]
    async fn timed_out_create_is_durably_uncertain_and_reinvocation_never_dispatches_again() {
        use axum::{
            Router,
            body::Body,
            extract::{Request, State},
            response::Response,
            routing::any,
        };
        use std::sync::atomic::AtomicUsize;
        async fn handler(
            State((path, count)): State<(PathBuf, Arc<AtomicUsize>)>,
            req: Request,
        ) -> Response {
            if req.uri().path() == "/v1/auth/" {
                return Response::new(Body::from(
                    r#"{"access_token":"synthetic","expires_in":3600}"#,
                ));
            }
            assert!(
                path.join("create.attempt.json").exists(),
                "mutation must be persisted before bank sees it"
            );
            count.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            Response::new(Body::from("{}"))
        }
        let path = temp();
        let count = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .fallback(any(handler))
            .with_state((path.clone(), count.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::builder("synthetic-id", "synthetic-secret")
            .http_client(
                reqwest::Client::builder()
                    .retry(reqwest::retry::never())
                    .timeout(std::time::Duration::from_millis(30))
                    .build()
                    .unwrap(),
            )
            .base_url(&url)
            .unwrap()
            .build()
            .unwrap();
        let mut f:Fixture=serde_json::from_value(json!({"charge_txid":"12345678901234567890123456","cancel_txid":"12345678901234567890123457","charge":{"calendario":{"dataDeVencimento":"2026-12-01"},"devedor":{"nome":"Sandbox","cpf":"12345678909","logradouro":"Rua Teste","cidade":"Recife","uf":"PE","cep":"50000000"},"valor":{"original":"1.00"},"chave":"sandbox-key"},"updated_amount":"1.01","updated_due_date":"2026-12-02","inicio":"2026-11-01T00:00:00Z","fim":"2026-12-01T00:00:00Z"})).unwrap();
        validate_fixture(&mut f).unwrap();
        let state = RunState::open(&path, &identity(&f).unwrap()).unwrap();
        let sink_failed = AtomicBool::new(false);
        assert!(
            run_case(&client, &state, &f, "create", None, &sink_failed, None)
                .await
                .is_err()
        );
        let outcome: Value =
            serde_json::from_slice(&fs::read(path.join("create.outcome.json")).unwrap()).unwrap();
        assert_eq!(outcome["result"], "uncertain");
        assert!(
            run_case(&client, &state, &f, "create", None, &sink_failed, None)
                .await
                .is_err()
        );
        assert_eq!(count.load(Ordering::SeqCst), 1);
        fs::remove_dir_all(path).unwrap();
    }
    #[test]
    fn pagination_rejects_an_impossible_page_instead_of_claiming_completion() {
        let p = serde_json::from_value(
            json!({"paginacao":{"paginaAtual":2,"itensPorPagina":1,"quantidadeDePaginas":2}}),
        )
        .unwrap();
        assert!(next_page(Some(p), 2).is_err());
    }
    #[tokio::test]
    async fn authentication_without_a_response_persists_a_redacted_read_failure_before_returning() {
        let path = temp();
        fs::create_dir(path.join("evidence")).unwrap();
        let state = RunState::open(&path, &json!({"schema":1})).unwrap();
        let client = Client::builder("private-client-id", "private-client-secret")
            .http_client(
                reqwest::Client::builder()
                    .retry(reqwest::retry::never())
                    .timeout(std::time::Duration::from_millis(30))
                    .build()
                    .unwrap(),
            )
            .base_url("http://127.0.0.1:1")
            .unwrap()
            .build()
            .unwrap();
        let fixture = Fixture {
            charge_txid: "12345678901234567890123456".into(),
            cancel_txid: "12345678901234567890123457".into(),
            charge: DueChargeRequest::default(),
            updated_amount: "1.01".into(),
            updated_due_date: "2026-12-01".into(),
            inicio: String::new(),
            fim: String::new(),
            webhook_url: None,
        };
        let outcome_path = path.join("evidence/auth-0000.outcome.json");
        let error = run_case(
            &client,
            &state,
            &fixture,
            "auth",
            None,
            &AtomicBool::new(false),
            Some(&outcome_path),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<c6_bank::Error>().unwrap().status(),
            None
        );
        let bytes =
            fs::read(&outcome_path).expect("read failure must persist before the error propagates");
        let outcome: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(outcome["result"], "failed");
        assert_eq!(outcome["error_category"], "authentication");
        assert!(outcome["http_status"].is_null());
        let serialized = String::from_utf8(bytes).unwrap();
        for sensitive in [
            "private-client-id",
            "private-client-secret",
            "127.0.0.1",
            "http://",
        ] {
            assert!(!serialized.contains(sensitive));
        }
        fs::remove_dir_all(path).unwrap();
    }
}
