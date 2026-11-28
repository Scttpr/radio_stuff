use anyhow::Result;
use reqwest::StatusCode;
use reqwest::blocking::Client;
use reqwest::header;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;

use crate::client::{APP_PATH, ORIGIN};
use crate::html_parse::{self, Record};
use crate::indicatif::Indicatif;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Session {
    pub p_instance: String,
    pub p_request: String,
    pub x01: String,
    pub x02: String,
    pub protected: String,
    pub salt: String,
    pub cookie: String,
}

#[derive(Debug)]
pub struct WafRejected;

impl std::fmt::Display for WafRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WAF a rejeté la requête")
    }
}

impl std::error::Error for WafRejected {}

#[derive(Debug)]
pub struct SessionExpired;

impl std::fmt::Display for SessionExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "session APEX expirée")
    }
}

impl std::error::Error for SessionExpired {}

/// Le serveur demande de ralentir (HTTP 429 ou 503), avec `Retry-After` éventuel.
#[derive(Debug)]
pub struct Throttled {
    pub retry_after: Option<Duration>,
}

impl std::fmt::Display for Throttled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.retry_after {
            Some(d) => write!(f, "serveur saturé (Retry-After {}s)", d.as_secs()),
            None => write!(f, "serveur saturé (429/503)"),
        }
    }
}

impl std::error::Error for Throttled {}

/// Défi JavaScript anti-bot : la session doit être rafraîchie depuis un navigateur.
#[derive(Debug)]
pub struct BotChallenge;

pub const BOT_CHALLENGE_HELP: &str = "défi anti-bot (F5 TSPD) : la session n'est plus acceptée.\n\
     Rafraîchis data/session.json depuis un navigateur (voir README « Bootstrap session »),\n\
     en particulier l'entête Cookie complet, puis relance la même commande (le crawl reprend).";

impl std::fmt::Display for BotChallenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(BOT_CHALLENGE_HELP)
    }
}

impl std::error::Error for BotChallenge {}

/// Réponse 200 qui n'est ni un rapport APEX ni un rejet connu (page d'erreur,
/// maintenance…). Traitée comme une erreur transitoire, jamais comme « absent ».
#[derive(Debug)]
pub struct UnexpectedResponse(pub String);

impl std::fmt::Display for UnexpectedResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "réponse inattendue : {:?}", self.0)
    }
}

impl std::error::Error for UnexpectedResponse {}

/// Envoie la requête `QUICK_FILTER` et renvoie le HTML brut (utile pour `--probe`).
pub fn search_raw(
    client: &Client,
    session: &Session,
    indicatif: &Indicatif,
    num_return: u32,
) -> Result<String> {
    let indicatif = indicatif.as_str();
    let num_return = num_return.to_string();
    let url = format!(
        "{ORIGIN}{APP_PATH}/wwv_flow.ajax?p_context=2003:312:{}",
        session.p_instance
    );
    let referer = format!(
        "{ORIGIN}{APP_PATH}/f?p=2003:312:{}::NO:::",
        session.p_instance
    );

    let p_json = json!({
        "pageItems": {
            "itemsToSubmit": [
                {"n": "P312_INDICATIF", "v": indicatif},
                {"n": "P312_NOM", "v": ""},
                {"n": "P312_CP", "v": ""},
            ],
            "protected": session.protected,
            "rowVersion": "",
            "formRegionChecksums": [],
        },
        "salt": session.salt,
    });
    let p_json_str = serde_json::to_string(&p_json)?;

    let form: [(&str, &str); 12] = [
        ("p_flow_id", "2003"),
        ("p_flow_step_id", "312"),
        ("p_instance", &session.p_instance),
        ("p_debug", ""),
        ("p_request", &session.p_request),
        ("p_widget_name", "worksheet"),
        ("p_widget_mod", "ACTION"),
        ("p_widget_action", "QUICK_FILTER"),
        ("p_widget_num_return", &num_return),
        ("x01", &session.x01),
        ("x02", &session.x02),
        ("p_json", &p_json_str),
    ];

    let response = client
        .post(&url)
        .header(header::ACCEPT, "text/html, */*; q=0.01")
        .header(
            header::CONTENT_TYPE,
            "application/x-www-form-urlencoded; charset=UTF-8",
        )
        .header("X-Requested-With", "XMLHttpRequest")
        .header(header::ORIGIN, ORIGIN)
        .header(header::REFERER, referer)
        .header(header::COOKIE, &session.cookie)
        .form(&form)
        .send()?;

    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE {
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        return Err(Throttled { retry_after }.into());
    }
    let response = response.error_for_status()?;
    Ok(response.text()?)
}

/// Interroge l'annuaire et classe la réponse.
///
/// Erreurs typées : [`WafRejected`], [`SessionExpired`], [`Throttled`],
/// [`UnexpectedResponse`] (ni tableau de résultats ni message « aucune donnée » :
/// on ne conclut surtout pas à l'absence).
pub fn search(
    client: &Client,
    session: &Session,
    indicatif: &Indicatif,
    num_return: u32,
) -> Result<Vec<Record>> {
    let html = search_raw(client, session, indicatif, num_return)?;
    classify(&html)
}

pub fn classify(html: &str) -> Result<Vec<Record>> {
    if html_parse::is_bot_challenge(html) {
        return Err(BotChallenge.into());
    }
    if html_parse::is_waf_block(html) {
        return Err(WafRejected.into());
    }
    if html_parse::is_session_expired(html) {
        return Err(SessionExpired.into());
    }
    let rows = html_parse::parse_rows(html);
    if rows.is_empty() && !html_parse::is_report_response(html) {
        return Err(UnexpectedResponse(html.chars().take(200).collect()).into());
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHALLENGE: &str = "<html>\r\n<script type=\"text/javascript\">\r\n(function(){\r\n\
        window[\"loaderConfig\"] = \"/TSPD/?type=20\";\r\n})();\r\n</script>\r\n\
        <script type=\"text/javascript\" src=\"/TSPD/?type=18\"></script>\r\n<APM_DO_NOT_TOUCH>";

    #[test]
    fn bot_challenge_is_never_an_empty_result() {
        let e = classify(CHALLENGE).unwrap_err();
        assert!(e.downcast_ref::<BotChallenge>().is_some());
    }

    #[test]
    fn unknown_page_is_an_error_not_absent() {
        let e = classify("<html><body>Maintenance</body></html>").unwrap_err();
        assert!(e.downcast_ref::<UnexpectedResponse>().is_some());
    }

    #[test]
    fn report_without_rows_is_empty() {
        let html = "<div class=\"a-IRR-noDataMsg\"><span>Aucune donnée trouvée</span></div>";
        assert!(classify(html).unwrap().is_empty());
    }

    #[test]
    fn report_with_rows() {
        let html = "<table><tr><td>F4ABC</td><td>N</td><td>P</td><td>A</td>\
            <td>B</td><td>PARIS</td><td>75001</td></tr></table>";
        assert_eq!(classify(html).unwrap().len(), 1);
    }

    #[test]
    fn waf_and_expiry_are_typed() {
        assert!(
            classify("Demande rejetée")
                .unwrap_err()
                .downcast_ref::<WafRejected>()
                .is_some()
        );
        assert!(
            classify("session a pris fin")
                .unwrap_err()
                .downcast_ref::<SessionExpired>()
                .is_some()
        );
    }
}
