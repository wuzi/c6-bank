//! Opt-in, deliberately lossy HTTP evidence. No headers, URLs or request bodies.
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Clone, Debug, Serialize)]
pub struct HttpObservation {
    pub method: String,
    /// Static route template; identifiers are never included.
    pub route: String,
    pub status: u16,
    pub observed_at_unix_ms: u128,
    /// An allowlisted projection of the actual response, never a reconstructed DTO.
    /// Null means the body was not collected (errors and status-only operations).
    pub body: Value,
}

pub(crate) fn sanitize(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut safe = serde_json::Map::new();
            for (key, value) in object {
                let sanitized = match key.as_str() {
                    "cobs" | "pix" | "parametros" | "paginacao" | "calendario" | "valor"
                    | "multa" | "juros" | "componentesValor" | "original"
                        if value.is_object() || value.is_array() =>
                    {
                        sanitize(value)
                    }
                    "status"
                        if matches!(
                            value.as_str(),
                            Some(
                                "ATIVA"
                                    | "CONCLUIDA"
                                    | "REMOVIDA_PELO_USUARIO_RECEBEDOR"
                                    | "REMOVIDA_PELO_PSP"
                            )
                        ) =>
                    {
                        value.clone()
                    }
                    "original" | "valor" | "valorPerc"
                        if value.as_str().is_some_and(|s| {
                            s.split_once('.').is_some_and(|(whole, fraction)| {
                                !whole.is_empty()
                                    && whole.len() <= 10
                                    && fraction.len() == 2
                                    && whole
                                        .bytes()
                                        .chain(fraction.bytes())
                                        .all(|b| b.is_ascii_digit())
                            })
                        }) =>
                    {
                        value.clone()
                    }
                    "paginaAtual"
                    | "itensPorPagina"
                    | "quantidadeDePaginas"
                    | "quantidadeTotalDeItens"
                    | "validadeAposVencimento"
                    | "modalidade"
                    | "revisao"
                    | "expires_in"
                        if value.is_u64() =>
                    {
                        value.clone()
                    }
                    "dataDeVencimento"
                        if value.as_str().is_some_and(|s| {
                            chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
                        }) =>
                    {
                        value.clone()
                    }
                    "inicio" | "fim" | "horario" | "criacao"
                        if value
                            .as_str()
                            .is_some_and(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok()) =>
                    {
                        value.clone()
                    }
                    "txid" | "endToEndId" | "chave" | "webhookUrl" | "pixCopiaECola" => {
                        json!("[redacted]")
                    }
                    _ => continue,
                };
                safe.insert(key.clone(), sanitized);
            }
            Value::Object(safe)
        }
        Value::Array(items) => Value::Array(items.iter().map(sanitize).collect()),
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn evidence_drops_unknown_fields_and_rejects_document_strings_disguised_as_amounts() {
        let safe = sanitize(
            &json!({"txid":"private-id","access_token":"private-token","devedor":{"cpf":"12345678909"},"valor":{"original":"12345678909","multa":{"modalidade":2,"valorPerc":"2.00"}},"extra-private-key":"private-value"}),
        );
        assert_eq!(
            safe,
            json!({"txid":"[redacted]","valor":{"multa":{"modalidade":2,"valorPerc":"2.00"}}})
        );
    }
    #[test]
    fn evidence_preserves_the_actual_cobs_collection_with_redacted_charge_identity() {
        assert_eq!(
            sanitize(
                &json!({"cobs":[{"txid":"private-id","status":"ATIVA","devedor":{"cpf":"12345678909"}}]})
            ),
            json!({"cobs":[{"txid":"[redacted]","status":"ATIVA"}]})
        );
    }
}
