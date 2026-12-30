//! *arr-compatible API layer for Sonarr/Radarr integration.
//!
//! Implements the download client protocol that Sonarr/Radarr use:
//! addfile, addurl, queue, history, config, fullstatus, version,
//! pause, resume, delete, retry.

use std::collections::HashSet;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Form, FromRequest, Multipart, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header::CONTENT_TYPE};
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};

use crate::nzb_core::db::{HistoryFilter, HistorySummary};
use crate::nzb_core::models::*;
use crate::nzb_core::nzb_parser;
use nzb_dispatch::ServerHealthSnapshot;

use crate::error::ApiError;
use crate::queue_manager::{HistoryRetryOutcome, job_id_matches};
use crate::state::AppState;

/// SABnzbd release whose public response contract this compatibility layer
/// targets. Keep this in sync with the conformance fixtures under
/// `tests/fixtures/sabnzbd-*`.
const SABNZBD_COMPAT_VERSION: &str = "5.0.4";

/// Upper bound on an `addurl`-fetched NZB body, to avoid unbounded memory use.
const MAX_ADDURL_BODY_BYTES: usize = 100 * 1024 * 1024;

/// Arr-compatible API request -- parameters arrive as query-string fields,
/// form fields or multipart fields, as SABnzbd's API accepts them. The API key
/// may also arrive as an `X-Api-Key` header (see [`API_KEY_HEADER`]), which
/// keeps it out of the URL.
#[derive(Deserialize, Default)]
pub struct SabApiRequest {
    pub mode: Option<String>,
    pub name: Option<String>,
    pub value: Option<String>,
    pub value2: Option<String>,
    /// Archive password for `mode=queue&name=rename`.
    pub value3: Option<String>,
    pub apikey: Option<String>,
    /// The key `mode=auth` checks. It is only a probe and never authorizes a
    /// request: every other mode needs `apikey` or `X-Api-Key`.
    pub key: Option<String>,
    pub output: Option<String>,
    pub cat: Option<String>,
    pub category: Option<String>,
    pub priority: Option<String>,
    pub status: Option<String>,
    pub search: Option<String>,
    pub nzo_ids: Option<String>,
    pub start: Option<usize>,
    pub limit: Option<usize>,
    pub failed_only: Option<String>,
    pub archive: Option<String>,
    pub last_history_update: Option<u64>,
    pub password: Option<String>,
    pub del_files: Option<String>,
    /// `mode=set_config` section (`misc`, `categories`).
    pub section: Option<String>,
    /// `mode=set_config` keyword inside `section`.
    pub keyword: Option<String>,
    /// Job name override for `addfile`/`addurl` (SABnzbd `nzbname`).
    pub nzbname: Option<String>,
    /// Post-processing override for `addfile`/`addurl` (SABnzbd `pp`, 0-3).
    /// SABnzbd's `script` parameter is accepted and ignored (unknown query
    /// fields are not rejected); RustNZB has no per-job scripts.
    pub pp: Option<String>,
    /// Sort field for `mode=queue&name=sort` (`avg_age`, `name`, `size`,
    /// `remaining`).
    pub sort: Option<String>,
    /// Sort direction for `mode=queue&name=sort` (`asc` or `desc`).
    pub dir: Option<String>,
    /// The calling client's name, from its `User-Agent` (see
    /// [`client_name_from_headers`]). Never read from the request itself.
    #[serde(skip)]
    pub client: Option<String>,
}

/// The client's product name from its `User-Agent`: `Sonarr/4.0.9 (...)`
/// gives `Sonarr`. Used to label History rows an *arr removed.
fn client_name_from_headers(headers: &HeaderMap) -> Option<String> {
    let agent = headers.get(axum::http::header::USER_AGENT)?.to_str().ok()?;
    let product = agent.split_whitespace().next()?.split('/').next()?.trim();
    (!product.is_empty()).then(|| product.chars().take(64).collect())
}

/// Validate API key. Returns Err with JSON response on failure.
fn validate_api_key(
    state: &AppState,
    provided: Option<&str>,
) -> Result<(), Json<serde_json::Value>> {
    let config = state.config();
    if let Some(ref configured_key) = config.general.api_key {
        let provided_key = provided.unwrap_or("");
        if !crate::auth::constant_time_eq(provided_key.as_bytes(), configured_key.as_bytes()) {
            return Err(Json(serde_json::json!({
                "status": false,
                "error": "API Key Incorrect"
            })));
        }
    }
    Ok(())
}

/// Header a client may use instead of the `apikey` query parameter, so the
/// key never has to appear in a request URL (and therefore in an access log).
const API_KEY_HEADER: &str = "X-Api-Key";

/// Read the API key from the `X-Api-Key` request header.
///
/// The SABnzbd-compatible API still accepts `apikey` in the query string,
/// because that is what *arr clients and SABnzbd itself send. A URL is
/// recorded by every reverse proxy in front of the server, though, so the
/// header is the form to prefer: `X-Api-Key` is authenticated the same way
/// and is not part of the logged request line.
fn api_key_from_headers(headers: &HeaderMap) -> Option<String> {
    headers
        .get(API_KEY_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Answer the modes SABnzbd serves without an API key. Clients probe
/// `version` and `auth` before they have been given a key, so real SABnzbd
/// exempts both from the key check (`sabnzbd/interface.py`, `api.py::_api_auth`).
///
/// `mode=auth` reports on the `key` parameter and, like SABnzbd, ignores
/// `apikey`. Without a `key` it reports on the `X-Api-Key` header, which is a
/// RustNZB extension.
fn keyless_response(
    state: &AppState,
    mode: &str,
    key: Option<&str>,
    header_key: Option<&str>,
) -> Option<Json<serde_json::Value>> {
    match mode {
        "version" => Some(Json(serde_json::json!({
            "version": SABNZBD_COMPAT_VERSION
        }))),
        "auth" => {
            let config = state.config();
            let provided = key.filter(|key| !key.is_empty()).or(header_key);
            let auth = match (config.general.api_key.as_deref(), provided) {
                (Some(configured), Some(provided))
                    if !crate::auth::constant_time_eq(
                        provided.as_bytes(),
                        configured.as_bytes(),
                    ) =>
                {
                    "badkey"
                }
                _ => "apikey",
            };
            Some(Json(serde_json::json!({ "auth": auth })))
        }
        _ => None,
    }
}

/// GET /sabnzbd/api -- Handle GET requests.
pub async fn h_sabnzbd_api_get(
    State(state): State<Arc<AppState>>,
    Query(mut req): Query<SabApiRequest>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let header_key = api_key_from_headers(&headers);
    req.client = client_name_from_headers(&headers);
    if let Some(resp) = keyless_response(
        &state,
        req.mode.as_deref().unwrap_or(""),
        req.key.as_deref(),
        header_key.as_deref(),
    ) {
        return Ok(resp);
    }
    if header_key.is_some() {
        req.apikey = header_key;
    }
    if let Err(resp) = validate_api_key(&state, req.apikey.as_deref()) {
        return Ok(resp);
    }

    let mode = req.mode.as_deref().unwrap_or("");

    // `addurl` fetches a remote NZB and has no file body to upload, so real
    // SABnzbd (and clients like NZB360/Sonarr/Radarr) issue it as a plain
    // GET rather than a multipart POST. Route it to the same URL-fetching
    // logic the POST handler uses so `cat`/`priority` are honored here too.
    if mode == "addurl" {
        // `name` (or `value`) is the URL; the job name comes from `nzbname`
        // or is derived from the fetched NZB, never from the URL string.
        let url = req.name.clone().or_else(|| req.value.clone());
        return handle_addurl(
            &state,
            url,
            req.nzbname.clone(),
            req.cat.clone(),
            req.priority.clone(),
            req.password.clone(),
            req.pp.clone(),
        )
        .await;
    }

    // `addlocalfile` reads an NZB from the server's disk; the read is async
    // and then reuses the `addfile` path, so it cannot run on the blocking pool.
    if mode == "addlocalfile" {
        return handle_addlocalfile(
            &state,
            req.name.clone(),
            req.nzbname.clone(),
            req.cat.clone(),
            req.priority.clone(),
            req.password.clone(),
            req.pp.clone(),
        )
        .await;
    }

    // A settings change waits for its save on the config writer's own
    // blocking task.
    if mode == "set_config" {
        return Ok(handle_set_config(&state, &req).await);
    }

    // Modes read the database and the job list under their mutexes; run them
    // on a blocking thread so a slow query never stalls an async worker.
    let result = tokio::task::spawn_blocking(move || {
        let mode = req.mode.as_deref().unwrap_or("");
        dispatch_mode(&state, mode, &req)
    })
    .await
    .map_err(|e| ApiError::from(anyhow::anyhow!("SABnzbd API task failed: {e}")))?;
    Ok(result)
}

/// Fetch an NZB from a URL and enqueue it, applying category/priority/password
/// overrides. Shared by the GET and POST `addurl` entry points. `nzbname`
/// is the optional job-name override.
async fn handle_addurl(
    state: &AppState,
    url: Option<String>,
    nzbname: Option<String>,
    cat: Option<String>,
    priority: Option<String>,
    password: Option<String>,
    pp: Option<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let url = url.unwrap_or_default();

    if url.is_empty() {
        return Ok(Json(serde_json::json!({
            "status": false,
            "error": "No URL provided"
        })));
    }

    // SSRF guard: addurl fetches a caller-supplied URL, so validate it and pin
    // the connection to the validated address (shared with the native URL-add
    // path in the app crate). Rejects non-http(s) schemes and private/reserved
    // hosts such as 169.254.169.254. See rustnzb#129 review.
    let fetch_plan = match crate::fetch_guard::validate_fetch_url_with(
        &url,
        &crate::fetch_guard::FetchPolicy::from_config(&state.config().general),
    )
    .await
    {
        Ok(plan) => plan,
        Err(error) => {
            tracing::warn!(url = %url, %error, "Refusing addurl fetch (SSRF guard)");
            return Ok(Json(serde_json::json!({
                "status": false,
                "error": error.to_string()
            })));
        }
    };

    tracing::info!(url = %url, "Fetching NZB from URL via arr API");

    let client = crate::fetch_guard::build_fetch_client(&fetch_plan)?;

    let response = client
        .get(fetch_plan.url.clone())
        .send()
        .await
        .map_err(|e| ApiError::from(anyhow::anyhow!("Failed to fetch URL: {e}")))?;

    if !response.status().is_success() {
        return Ok(Json(serde_json::json!({
            "status": false,
            "error": format!("URL returned HTTP {}", response.status())
        })));
    }

    let content_disposition = response
        .headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);

    // Cap the fetched body to avoid unbounded memory from a hostile URL.
    let data =
        crate::fetch_guard::read_response_bytes_limited(response, MAX_ADDURL_BODY_BYTES).await?;

    let disposition_name = content_disposition
        .as_deref()
        .and_then(content_disposition_filename);

    // Unpack compressed NZBs (.nzb.gz, .nzb.bz2, .zip) the way uploads are.
    let url_file_name =
        crate::util::url_file_name(&fetch_plan.url).unwrap_or_else(|| "unknown".to_string());
    let archive_name = fetched_archive_name(url_file_name, disposition_name.as_deref());
    let mut nzbs = match crate::nzb_archive::extract_nzbs_blocking(archive_name, data).await? {
        Ok(nzbs) => nzbs,
        Err(error) => {
            return Ok(Json(serde_json::json!({
                "status": false,
                "error": error.to_string()
            })));
        }
    };
    if nzbs.len() > 1 {
        let options = SabAddOptions {
            cat,
            priority,
            password,
            pp,
        };
        return Ok(add_each_nzb(state, nzbs, nzbname, &options));
    }
    let (nzb_file_name, data) = nzbs.pop().expect("extract_nzbs returns at least one NZB");

    // Adapted: job naming keeps our SABnzbd order (nzbname, then
    // Content-Disposition, then the URL path), but when neither override nor
    // disposition names the job the decompressed member is used, so a fetched
    // .nzb.gz is named after the inner NZB rather than the archive.
    // Split SABnzbd's inline password off `nzbname` before it is cleaned.
    // Always scan the extracted archive member name too so an inner
    // `Inner{{pw}}.nzb` password is not lost when `nzbname` or
    // `Content-Disposition` names the job.
    let (nzbname, nzbname_pw) = take_inline_password_opt(nzbname.as_deref());
    let (member_name, member_pw) = take_inline_password(&nzb_entry_file_name(&nzb_file_name));
    let (job_name, name_pw) =
        if nzbname.as_deref().and_then(clean_nzb_name).is_none() && disposition_name.is_none() {
            (
                clean_nzb_name(&member_name).unwrap_or_else(|| "unknown".to_string()),
                member_pw,
            )
        } else {
            let (name, file_pw) = addurl_job_name(
                nzbname.as_deref(),
                content_disposition.as_deref(),
                &fetch_plan.url,
            );
            (name, file_pw.or(member_pw))
        };
    let inline_password = nzbname_pw.or(name_pw);

    match nzb_parser::parse_nzb(&job_name, &data) {
        Ok(mut job) => {
            if let Some(ref c) = cat
                && !c.is_empty()
            {
                job.category = sab_add_category(state, c);
            }
            if let Some(ref p) = priority {
                apply_sab_add_priority(&mut job, p);
            }

            apply_job_password(&mut job, password, inline_password);
            job.pp_override = sab_pp_override(pp.as_deref());
            job.delete_archives = sab_pp_delete_archives(pp.as_deref());

            let qm = &state.queue_manager;
            job.work_dir = qm.incomplete_dir().join(&job.id);
            job.output_dir = match qm.output_dir_for(&job.category, &job.name) {
                Ok(path) => path,
                Err(error) => {
                    return Ok(Json(serde_json::json!({
                        "status": false,
                        "error": error.to_string()
                    })));
                }
            };

            let nzo_id = format!("SABnzbd_nzo_{}", sab_id_prefix(&job.id));
            let job_name = job.name.clone();
            let job_id = job.id.clone();
            let file_count = job.file_count;

            // As with addfile, report a failed enqueue as `status: false` on
            // HTTP 200 rather than a 500, and log success only after the
            // enqueue succeeds (rustnzb#129).
            let nzb_bytes = data.to_vec();
            if let Err(error) = qm.add_job(job, Some(nzb_bytes)) {
                if let crate::nzb_core::NzbError::DuplicateNzb(_) = error {
                    // Answer a refused duplicate as addfile does (WI-2165):
                    // `status: false` makes arrs re-grab the release on every
                    // RSS sync; an empty `nzo_ids` makes them blocklist it.
                    tracing::warn!(
                        name = %job_name,
                        id = %job_id,
                        %error,
                        "Duplicate NZB refused via URL (arr API)"
                    );
                    return Ok(Json(sab_duplicate_refusal()));
                }
                tracing::error!(
                    name = %job_name,
                    id = %job_id,
                    %error,
                    "Failed to add NZB to queue via URL (arr API)"
                );
                return Ok(Json(serde_json::json!({
                    "status": false,
                    "error": error.to_string()
                })));
            }

            tracing::info!(
                name = %job_name,
                id = %job_id,
                files = file_count,
                "NZB added to queue via URL (arr API)"
            );

            Ok(Json(serde_json::json!({
                "status": true,
                "nzo_ids": [nzo_id]
            })))
        }
        Err(e) => Ok(Json(serde_json::json!({
            "status": false,
            "error": format!("Failed to parse NZB: {e}")
        }))),
    }
}

/// Job name for an `addurl` fetch, in SABnzbd's order of preference: the
/// `nzbname` parameter, else the `Content-Disposition` filename, else the
/// last path segment of the URL (query string excluded). The `.nzb`
/// extension is dropped, as is an archive suffix. The URL itself is never
/// used: it is not a valid single path component, so every such job failed
/// to enqueue.
fn addurl_job_name(
    nzbname: Option<&str>,
    content_disposition: Option<&str>,
    url: &reqwest::Url,
) -> (String, Option<String>) {
    // The fetched file's name: Content-Disposition, else the URL path. Like
    // SABnzbd, its inline password applies even when `nzbname` names the job.
    let file_name = content_disposition
        .and_then(content_disposition_filename)
        .or_else(|| crate::util::url_file_name(url))
        .map(|name| take_inline_password(strip_archive_suffix(&nzb_entry_file_name(&name))));
    let file_pw = file_name.as_ref().and_then(|(_, pw)| pw.clone());
    let name = nzbname
        .and_then(clean_nzb_name)
        .or_else(|| {
            file_name
                .as_ref()
                .and_then(|(name, _)| clean_nzb_name(name))
        })
        .unwrap_or_else(|| "unknown".to_string());
    (name, file_pw)
}

/// Split SABnzbd's inline job password (`name{{pw}}`, `name/pw`) off a
/// client-supplied name. Returns the name to use and the password, if any;
/// an empty inline password (`name{{}}`) is treated as none.
fn take_inline_password(raw: &str) -> (String, Option<String>) {
    match crate::nzb_core::path::split_job_password(raw) {
        Some((name, pw)) => (name, Some(pw).filter(|pw| !pw.is_empty())),
        None => (raw.to_string(), None),
    }
}

fn take_inline_password_opt(raw: Option<&str>) -> (Option<String>, Option<String>) {
    match raw.map(take_inline_password) {
        Some((name, pw)) => (Some(name), pw),
        None => (None, None),
    }
}

/// Set the job's archive password: an explicit `password` parameter wins
/// over an inline one from the job name, which wins over the NZB's
/// `<meta type="password">` (already on the job). Empty values count as
/// unset, as in SABnzbd.
fn apply_job_password(job: &mut NzbJob, explicit: Option<String>, inline: Option<String>) {
    if let Some(pw) = explicit.filter(|pw| !pw.is_empty()).or(inline) {
        job.password = Some(pw);
    }
}

/// Reduce a client- or server-supplied NZB name to a bare job name: last
/// path component, without a `.nzb` extension. `None` if nothing is left.
fn clean_nzb_name(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
    let name = if base.len() > 4
        && base
            .get(base.len() - 4..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".nzb"))
    {
        &base[..base.len() - 4]
    } else {
        base
    };
    let name = name.trim();
    (!name.is_empty() && name != "." && name != "..").then(|| name.to_string())
}

/// Whether `name` ends with `suffix` (ASCII), in any letter case.
fn has_suffix(name: &str, suffix: &str) -> bool {
    name.len()
        .checked_sub(suffix.len())
        .is_some_and(|at| name.as_bytes()[at..].eq_ignore_ascii_case(suffix.as_bytes()))
}

/// `Show.nzb.gz` gives `Show.nzb`, `Pack.zip` gives `Pack`. A name without a
/// supported archive suffix is returned unchanged.
fn strip_archive_suffix(name: &str) -> &str {
    let dropped = if has_suffix(name, ".nzb.gz") {
        ".gz"
    } else if has_suffix(name, ".nzb.bz2") {
        ".bz2"
    } else if has_suffix(name, ".zip") {
        ".zip"
    } else {
        ""
    };
    &name[..name.len() - dropped.len()]
}

/// The name whose suffix selects how a fetched body is unpacked: the URL's,
/// unless only the `Content-Disposition` name has an archive suffix, as with
/// `/download?id=1` answering `filename="Show.nzb.gz"`.
fn fetched_archive_name(url_name: String, disposition_name: Option<&str>) -> String {
    let url_is_archive = [".gz", ".bz2", ".zip"]
        .iter()
        .any(|suffix| has_suffix(&url_name, suffix));
    match disposition_name {
        Some(name) if !url_is_archive && strip_archive_suffix(name) != name => {
            nzb_entry_file_name(name)
        }
        _ => url_name,
    }
}

/// The filename of a `Content-Disposition` header, preferring the RFC 5987
/// `filename*` form over plain `filename`. A form that cannot be decoded or
/// that names no file is skipped, so the next source can be used.
fn content_disposition_filename(header: &str) -> Option<String> {
    let params = content_disposition_params(header);
    let values = |wanted: &'static str| {
        params
            .iter()
            .filter(move |(key, _)| key == wanted)
            .map(|(_, value)| value.as_str())
    };
    values("filename*")
        .filter_map(decode_extended_value)
        .chain(values("filename").map(str::to_string))
        .map(|name| name.trim().to_string())
        .find(|name| clean_nzb_name(name).is_some())
}

/// The `key=value` parameters of a `Content-Disposition` header, keys in
/// lower case. A `;` inside a quoted value belongs to the value.
fn content_disposition_params(header: &str) -> Vec<(String, String)> {
    let mut params = Vec::new();
    let mut rest = header;
    while !rest.is_empty() {
        let (key, tail) = rest.split_at(rest.find([';', '=']).unwrap_or(rest.len()));
        let Some(value) = tail.strip_prefix('=') else {
            // The disposition type, or a parameter without a value.
            rest = tail.strip_prefix(';').unwrap_or_default();
            continue;
        };
        let (value, tail) = scan_param_value(value.trim_start());
        params.push((key.trim().to_ascii_lowercase(), value));
        rest = tail;
    }
    params
}

/// Read one parameter value, quoted or not, from the start of `input`.
/// Returns it with whatever follows its `;`. A quoted value that is never
/// closed runs to the end of the header.
fn scan_param_value(input: &str) -> (String, &str) {
    let Some(quoted) = input.strip_prefix('"') else {
        let (value, rest) = input.split_once(';').unwrap_or((input, ""));
        return (value.trim().to_string(), rest);
    };
    let mut value = String::new();
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                let rest = chars.as_str().split_once(';').map_or("", |(_, rest)| rest);
                return (value, rest);
            }
            '\\' => {
                // Only `\"` and `\\` are escapes. Some servers send a bare
                // Windows path, whose separators must survive.
                let mut ahead = chars.clone();
                if let Some(escaped @ ('"' | '\\')) = ahead.next() {
                    value.push(escaped);
                    chars = ahead;
                } else {
                    value.push('\\');
                }
            }
            c => value.push(c),
        }
    }
    (value, "")
}

/// Decode an RFC 5987 value, `charset'language'percent-encoded`. `None` for
/// a character set other than UTF-8 and ISO-8859-1, a malformed escape, or
/// bytes that are not valid in the character set.
fn decode_extended_value(value: &str) -> Option<String> {
    let mut parts = value.splitn(3, '\'');
    let charset = parts.next()?;
    let _language = parts.next()?;
    let bytes = percent_decode_strict(parts.next()?)?;
    if charset.eq_ignore_ascii_case("utf-8") {
        String::from_utf8(bytes).ok()
    } else if charset.eq_ignore_ascii_case("iso-8859-1") {
        // ISO-8859-1 bytes are the first 256 Unicode code points.
        Some(bytes.into_iter().map(char::from).collect())
    } else {
        None
    }
}

/// Decode `%XX` escapes; `None` if one is malformed.
fn percent_decode_strict(value: &str) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(value.len());
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            decoded.push((high * 16 + low) as u8);
        } else {
            decoded.push(byte);
        }
    }
    Some(decoded)
}

/// Body encodings a SABnzbd client may use for a POST request.
enum SabPostBody {
    /// `multipart/form-data` -- the only encoding that can carry an NZB file.
    Multipart,
    /// `application/x-www-form-urlencoded` -- plain key/value fields.
    Form,
    /// No body, or an encoding we don't parse: parameters come from the
    /// query string alone.
    None,
}

fn classify_post_body(request: &Request) -> SabPostBody {
    let content_type = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if content_type.starts_with("multipart/form-data") {
        SabPostBody::Multipart
    } else if content_type.starts_with("application/x-www-form-urlencoded") {
        SabPostBody::Form
    } else {
        SabPostBody::None
    }
}

/// The parameters of a POST request: the query string is the baseline and
/// every body field overrides the query parameter of the same name.
struct SabPostParams {
    req: SabApiRequest,
    /// File name and content of an uploaded NZB (multipart only).
    nzb_data: Option<(String, Vec<u8>)>,
    /// The body's `value` or `url`, which `addurl` prefers over `name`.
    nzb_url: Option<String>,
}

impl SabPostParams {
    /// Apply one text field of the body. Both body encodings go through here,
    /// so they accept the same fields. Unknown fields are ignored.
    fn set_field(&mut self, name: &str, value: String) -> Result<(), ApiError> {
        let req = &mut self.req;
        let slot = match name {
            // An empty `mode` or `password` counts as not sent.
            "mode" | "password" if value.is_empty() => return Ok(()),
            "mode" => &mut req.mode,
            "password" => &mut req.password,
            "start" => return set_number_field(&mut req.start, name, &value),
            "limit" => return set_number_field(&mut req.limit, name, &value),
            "last_history_update" => {
                return set_number_field(&mut req.last_history_update, name, &value);
            }
            "value" => {
                self.nzb_url = Some(value.clone());
                &mut req.value
            }
            "url" => &mut self.nzb_url,
            "name" => &mut req.name,
            "value2" => &mut req.value2,
            "value3" => &mut req.value3,
            "apikey" => &mut req.apikey,
            "key" => &mut req.key,
            "output" => &mut req.output,
            "cat" => &mut req.cat,
            "category" => &mut req.category,
            "priority" => &mut req.priority,
            "status" => &mut req.status,
            "search" => &mut req.search,
            "nzo_ids" => &mut req.nzo_ids,
            "failed_only" => &mut req.failed_only,
            "archive" => &mut req.archive,
            "del_files" => &mut req.del_files,
            "section" => &mut req.section,
            "keyword" => &mut req.keyword,
            "nzbname" => &mut req.nzbname,
            "pp" => &mut req.pp,
            "sort" => &mut req.sort,
            "dir" => &mut req.dir,
            _ => return Ok(()),
        };
        *slot = Some(value);
        Ok(())
    }
}

/// Apply a numeric body field. An empty value counts as not sent; anything
/// else that is not a number is a client error, as in the query string.
fn set_number_field<T: std::str::FromStr>(
    slot: &mut Option<T>,
    name: &str,
    value: &str,
) -> Result<(), ApiError> {
    if value.is_empty() {
        return Ok(());
    }
    let number = value.parse().map_err(|_| {
        ApiError::from((
            StatusCode::BAD_REQUEST,
            format!("Form error: {name} is not a valid number"),
        ))
    })?;
    *slot = Some(number);
    Ok(())
}

/// POST /sabnzbd/api -- Handle POST requests.
///
/// The body is optional. `mode=addfile` needs a `multipart/form-data` upload,
/// but clients such as Prowlarr send `mode=addurl` as a bare POST with every
/// parameter in the query string and no body at all (#119), and others use
/// `application/x-www-form-urlencoded`. Requiring the multipart extractor
/// unconditionally rejected those with `400 Invalid boundary` before the
/// mode was ever inspected, so the body is only parsed as multipart when the
/// request actually says it is one.
pub async fn h_sabnzbd_api_post(
    State(state): State<Arc<AppState>>,
    Query(query_req): Query<SabApiRequest>,
    request: Request,
) -> Result<impl IntoResponse, ApiError> {
    // An explicit `X-Api-Key` header outranks a key carried in the URL or the
    // body: it is the channel that keeps the secret out of access logs.
    let header_key = api_key_from_headers(request.headers());
    let client = client_name_from_headers(request.headers());
    let mut params = SabPostParams {
        req: query_req,
        nzb_data: None,
        nzb_url: None,
    };

    match classify_post_body(&request) {
        SabPostBody::None => {}
        SabPostBody::Form => {
            let Form(fields) = Form::<Vec<(String, String)>>::from_request(request, &())
                .await
                .map_err(|e| {
                    ApiError::from((StatusCode::BAD_REQUEST, format!("Form error: {e}")))
                })?;
            for (name, value) in fields {
                params.set_field(&name, value)?;
            }
        }
        SabPostBody::Multipart => {
            let mut multipart = Multipart::from_request(request, &()).await.map_err(|e| {
                ApiError::from((StatusCode::BAD_REQUEST, format!("Multipart error: {e}")))
            })?;
            read_multipart_fields(&mut multipart, &mut params).await?;
        }
    }

    let SabPostParams {
        mut req,
        nzb_data,
        nzb_url,
    } = params;
    req.client = client;
    let mode = req.mode.clone().unwrap_or_default();

    if let Some(resp) = keyless_response(&state, &mode, req.key.as_deref(), header_key.as_deref()) {
        return Ok(resp);
    }

    // Validate API key
    if header_key.is_some() {
        req.apikey = header_key;
    }
    if let Err(resp) = validate_api_key(&state, req.apikey.as_deref()) {
        return Ok(resp);
    }

    if matches!(mode.as_str(), "addfile" | "addurl" | "addlocalfile") {
        let name = req.name.take();
        let cat = req.cat.take();
        let priority = req.priority.take();
        let password = req.password.take();
        return dispatch_post(
            &state, mode, name, cat, priority, nzb_data, nzb_url, password, req,
        )
        .await;
    }

    if mode == "set_config" {
        return Ok(handle_set_config(&state, &req).await);
    }
    let result = tokio::task::spawn_blocking(move || dispatch_mode(&state, &mode, &req))
        .await
        .map_err(|e| ApiError::from(anyhow::anyhow!("SABnzbd API task failed: {e}")))?;
    Ok(result)
}

/// Fold the fields of a multipart body into the request parameters.
async fn read_multipart_fields(
    multipart: &mut Multipart,
    params: &mut SabPostParams,
) -> Result<(), ApiError> {
    while let Some(field) = multipart.next_field().await.map_err(ApiError::from)? {
        let field_name = field.name().unwrap_or("").to_string();
        // Sonarr sends the NZB file upload with field name "name"
        // (via AddFormUpload("name", filename, nzbData)).
        // Distinguish file upload from plain text by checking file_name().
        let is_nzb = match field_name.as_str() {
            "nzbfile" => true,
            "name" => field.file_name().is_some(),
            _ => false,
        };
        if is_nzb {
            let file_name = field.file_name().unwrap_or("unknown.nzb").to_string();
            let data = field.bytes().await.map_err(ApiError::from)?;
            params.nzb_data = Some((file_name, data.to_vec()));
        } else {
            let text = field.text().await.map_err(ApiError::from)?;
            params.set_field(&field_name, text)?;
        }
    }
    Ok(())
}

/// Dispatch a POST request once its parameters have been assembled from the
/// query string and (optional) body. `query_req.nzbname` carries the merged
/// `nzbname` job-name override and `query_req.pp` the merged `pp`
/// post-processing override.
#[expect(
    clippy::too_many_arguments,
    reason = "the SAB API's addfile/addurl parameters, already split from the query string; they mirror the wire form field-for-field"
)]
async fn dispatch_post(
    state: &AppState,
    mode: String,
    name: Option<String>,
    cat: Option<String>,
    priority: Option<String>,
    nzb_data: Option<(String, Vec<u8>)>,
    nzb_url: Option<String>,
    password: Option<String>,
    query_req: SabApiRequest,
) -> Result<Json<serde_json::Value>, ApiError> {
    match mode.as_str() {
        "addfile" => {
            let (file_name, data) = match nzb_data {
                Some(d) => d,
                None => {
                    return Ok(Json(serde_json::json!({
                        "status": false,
                        "error": "No NZB file provided"
                    })));
                }
            };

            // Unpack compressed uploads (.nzb.gz, .nzb.bz2, .zip) with the
            // same code and limits as the native add endpoint.
            let mut nzbs = match crate::nzb_archive::extract_nzbs_blocking(file_name, data).await? {
                Ok(nzbs) => nzbs,
                Err(error) => {
                    return Ok(Json(serde_json::json!({
                        "status": false,
                        "error": error.to_string()
                    })));
                }
            };
            let options = SabAddOptions {
                cat,
                priority,
                password,
                pp: query_req.pp,
            };
            if nzbs.len() > 1 {
                return Ok(add_each_nzb(state, nzbs, query_req.nzbname, &options));
            }
            let (entry_name, data) = nzbs.pop().expect("extract_nzbs returns at least one NZB");
            Ok(enqueue_extracted_nzb(
                state,
                name.as_deref(),
                query_req.nzbname.as_deref(),
                &entry_name,
                data,
                &options,
            ))
        }

        "addlocalfile" => {
            handle_addlocalfile(
                state,
                name,
                query_req.nzbname,
                cat,
                priority,
                password,
                query_req.pp,
            )
            .await
        }

        "addurl" => {
            // The body's `value`/`url`, else `name`, else the query string's
            // `value` is the URL to fetch, not a job name.
            let url = nzb_url.or(name).or(query_req.value);
            handle_addurl(
                state,
                url,
                query_req.nzbname,
                cat,
                priority,
                password,
                query_req.pp,
            )
            .await
        }

        _ => {
            let req = SabApiRequest {
                name,
                cat,
                priority,
                password,
                ..query_req
            };
            if req.mode.as_deref() == Some("set_config") {
                return Ok(handle_set_config(state, &req).await);
            }
            Ok(dispatch_mode(state, &mode, &req))
        }
    }
}

fn addlocalfile_refused(error: &str) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": false, "error": error }))
}

/// `mode=addlocalfile`: enqueue an NZB already on the server's disk. `path`
/// (SAB's `name`) must be an absolute path to a regular file. The file is
/// read under the `addurl` size bound and then takes the `addfile` path, so
/// category, priority, password and `nzbname` behave exactly as for uploads.
async fn handle_addlocalfile(
    state: &AppState,
    path: Option<String>,
    nzbname: Option<String>,
    cat: Option<String>,
    priority: Option<String>,
    password: Option<String>,
    pp: Option<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    // Reading the server's disk is only offered to clients that present the
    // configured API key, and only for files under the directory the operator
    // named in `local_import_dir`.
    let config = state.config();
    if config.general.api_key.as_deref().is_none_or(str::is_empty) {
        return Ok(addlocalfile_refused(
            "addlocalfile needs an API key to be configured",
        ));
    }
    let Some(import_dir) = config.general.local_import_dir.as_deref() else {
        return Ok(addlocalfile_refused(
            "addlocalfile is disabled: local_import_dir is not configured",
        ));
    };
    let Ok(import_dir) = tokio::fs::canonicalize(import_dir).await else {
        return Ok(addlocalfile_refused("local_import_dir is not accessible"));
    };

    let path = path.unwrap_or_default();
    let path = std::path::Path::new(path.trim());
    if !path.is_absolute() {
        return Ok(addlocalfile_refused(
            "addlocalfile needs an absolute path to an NZB file",
        ));
    }
    // Canonicalising resolves `..` and symlinks first, so a path that leaves
    // the directory by either route fails the prefix check below.
    let Ok(path) = tokio::fs::canonicalize(path).await else {
        return Ok(addlocalfile_refused("No NZB file at the given path"));
    };
    if !path.starts_with(&import_dir) {
        return Ok(addlocalfile_refused("NZB file is outside local_import_dir"));
    }
    let metadata = match tokio::fs::metadata(&path).await {
        Ok(metadata) if metadata.is_file() => metadata,
        _ => return Ok(addlocalfile_refused("No NZB file at the given path")),
    };
    if metadata.len() > MAX_ADDURL_BODY_BYTES as u64 {
        return Ok(Json(serde_json::json!({
            "status": false,
            "error": format!("NZB file exceeds the {MAX_ADDURL_BODY_BYTES} byte limit")
        })));
    }
    let data = match tokio::fs::read(&path).await {
        Ok(data) => data,
        Err(error) => {
            return Ok(Json(serde_json::json!({
                "status": false,
                "error": format!("Unable to read NZB file: {error}")
            })));
        }
    };
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    // Boxed because `dispatch_post` dispatches `addlocalfile` back here.
    Box::pin(dispatch_post(
        state,
        "addfile".into(),
        None,
        cat,
        priority,
        Some((file_name, data)),
        None,
        password,
        SabApiRequest {
            nzbname,
            pp,
            ..SabApiRequest::default()
        },
    ))
    .await
}

/// Zip entries may sit in folders; a job is named after the file alone.
fn nzb_entry_file_name(entry_name: &str) -> String {
    entry_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(entry_name)
        .to_string()
}

/// Job options of an `addfile`/`addurl` request, shared by every NZB in it.
struct SabAddOptions {
    cat: Option<String>,
    priority: Option<String>,
    password: Option<String>,
    pp: Option<String>,
}

/// Enqueue one NZB that is already unpacked, answering as `addfile` does.
/// The job is named after `nzbname`, else `name`, else the NZB's own file.
fn enqueue_extracted_nzb(
    state: &AppState,
    name: Option<&str>,
    nzbname: Option<&str>,
    entry_name: &str,
    data: Vec<u8>,
    options: &SabAddOptions,
) -> Json<serde_json::Value> {
    // SABnzbd's `name{{password}}` / `name/password` convention:
    // split it off every name source before naming (and therefore
    // sanitizing) the job. `nzbname` must be split before
    // `clean_nzb_name`, which would keep only the part after `/`.
    let (nzbname, nzbname_pw) = take_inline_password_opt(nzbname);
    let (name, name_pw) = take_inline_password_opt(name);
    let (file_name, file_pw) = take_inline_password(&nzb_entry_file_name(entry_name));
    let inline_password = nzbname_pw.or(name_pw).or(file_pw);

    let job_name = nzbname
        .as_deref()
        .and_then(clean_nzb_name)
        .or(name)
        .unwrap_or_else(|| {
            file_name
                .strip_suffix(".nzb")
                .unwrap_or(&file_name)
                .to_string()
        });

    match nzb_parser::parse_nzb(&job_name, &data) {
        Ok(mut job) => {
            if let Some(ref c) = options.cat
                && !c.is_empty()
            {
                job.category = sab_add_category(state, c);
            }
            if let Some(ref p) = options.priority {
                apply_sab_add_priority(&mut job, p);
            }

            apply_job_password(&mut job, options.password.clone(), inline_password);
            job.pp_override = sab_pp_override(options.pp.as_deref());
            job.delete_archives = sab_pp_delete_archives(options.pp.as_deref());

            let qm = &state.queue_manager;
            job.work_dir = qm.incomplete_dir().join(&job.id);
            job.output_dir = match qm.output_dir_for(&job.category, &job.name) {
                Ok(path) => path,
                Err(error) => {
                    return Json(serde_json::json!({
                        "status": false,
                        "error": error.to_string()
                    }));
                }
            };

            let nzo_id = format!("SABnzbd_nzo_{}", sab_id_prefix(&job.id));
            let job_name = job.name.clone();
            let job_id = job.id.clone();
            let file_count = job.file_count;

            // SABnzbd's addfile always responds HTTP 200 with a JSON
            // `status` field; a failed enqueue is reported as
            // `status: false`, never a 5xx. Propagating the error as a
            // 500 here made Sonarr treat an otherwise-reportable
            // failure as a hard download-client error, and the log
            // claimed success before the enqueue that actually failed
            // (rustnzb#129). Enqueue first, then report the real
            // outcome -- mirroring the history-retry path.
            if let Err(error) = qm.add_job(job, Some(data)) {
                if let crate::nzb_core::NzbError::DuplicateNzb(_) = error {
                    // A refused duplicate is answered the way SABnzbd
                    // answers one: `status: true` with an empty
                    // `nzo_ids` list, not `status: false` + `error`.
                    // Sonarr/Radarr treat `status: false` as a
                    // transient download-client error and re-grab the
                    // same release on every RSS sync; an
                    // empty `nzo_ids` raises their
                    // DownloadClientRejectedReleaseException, which
                    // marks the grab failed and blocklists the release.
                    tracing::warn!(
                        name = %job_name,
                        id = %job_id,
                        %error,
                        "Duplicate NZB refused via arr API"
                    );
                    return Json(sab_duplicate_refusal());
                }
                tracing::error!(
                    name = %job_name,
                    id = %job_id,
                    %error,
                    "Failed to add NZB to queue via arr API"
                );
                return Json(serde_json::json!({
                    "status": false,
                    "error": error.to_string()
                }));
            }

            tracing::info!(
                name = %job_name,
                id = %job_id,
                files = file_count,
                "NZB added to queue via arr API"
            );

            Json(serde_json::json!({
                "status": true,
                "nzo_ids": [nzo_id]
            }))
        }
        Err(e) => Json(serde_json::json!({
            "status": false,
            "error": format!("Failed to parse NZB: {e}")
        })),
    }
}

/// Enqueue every NZB of a multi-NZB archive as its own job (SABnzbd adds
/// each NZB in a zip separately), reporting all resulting nzo_ids.
fn add_each_nzb(
    state: &AppState,
    nzbs: crate::nzb_archive::ExtractedNzbs,
    nzbname: Option<String>,
    options: &SabAddOptions,
) -> Json<serde_json::Value> {
    let mut nzo_ids = Vec::new();
    let mut errors = Vec::new();
    for (entry_name, data) in nzbs {
        // Only the first member keeps the explicit nzbname; the rest are
        // named after their own files.
        let nzbname = nzbname.as_deref().filter(|_| nzo_ids.is_empty());
        let response = enqueue_extracted_nzb(state, None, nzbname, &entry_name, data, options).0;
        match response["nzo_ids"].as_array() {
            Some(ids) => nzo_ids.extend(ids.iter().cloned()),
            None => errors.push(format!(
                "{entry_name}: {}",
                response["error"].as_str().unwrap_or("failed to add")
            )),
        }
    }
    if nzo_ids.is_empty() {
        return Json(serde_json::json!({
            "status": false,
            "error": errors.join("; ")
        }));
    }
    Json(serde_json::json!({ "status": true, "nzo_ids": nzo_ids }))
}

/// Dispatch an API mode to the appropriate handler. `set_config` is async and
/// is handled by the callers, see [`handle_set_config`].
fn dispatch_mode(state: &AppState, mode: &str, req: &SabApiRequest) -> Json<serde_json::Value> {
    match mode {
        "version" => Json(serde_json::json!({
            "version": SABNZBD_COMPAT_VERSION
        })),

        "queue" => handle_queue(state, req),

        "history" => handle_history(state, req),

        "get_config" => handle_get_config(state),

        "config" => handle_config(state, req),

        "get_cats" => handle_get_cats(state),

        // RustNZB doesn't support post-processing scripts, so this is the
        // permanent, correct response -- it matches what real SABnzbd
        // reports when no script directory / scripts are configured
        // (sabnzbd/api.py::_api_get_scripts -> filesystem.py::list_scripts).
        "get_scripts" => handle_get_scripts(state),

        "change_cat" => handle_change_cat(state, req),

        "rename" => handle_rename(state, req),

        "change_complete_action" => handle_change_complete_action(state, req),

        "switch" => handle_switch(state, req),

        "priority" => handle_priority(state, req),

        // `status` is SABnzbd's "Status functions" call (NZBDonkey's connection
        // test uses it). It returns the same `{"status": {...}}` object as
        // `fullstatus`; `skip_dashboard` only trims work we do not do anyway.
        "fullstatus" | "status" => handle_fullstatus(state),

        "server_stats" => handle_server_stats(state),

        "pause" => handle_pause(state, req),

        "resume" => handle_resume(state, req),

        "delete" => handle_delete(state, req),

        "retry" => handle_retry(state, req),

        "retry_all" => handle_retry_all(state),

        // SABnzbd `_api_warnings`: `name=clear` dismisses the logged
        // warnings, no name or `show` lists them (see `sab_warnings`), and
        // any other name is refused.
        "warnings" => match req.name.as_deref() {
            Some("clear") => {
                state.log_buffer.clear_warnings();
                Json(serde_json::json!({ "status": true }))
            }
            None | Some("" | "show") => {
                Json(serde_json::json!({ "warnings": sab_warnings(state) }))
            }
            Some(_) => Json(serde_json::json!({ "status": false, "error": "not implemented" })),
        },

        _ => Json(serde_json::json!({
            "status": false,
            "error": format!("Unknown mode: {mode}")
        })),
    }
}

fn handle_get_scripts(state: &AppState) -> Json<serde_json::Value> {
    let config = state.config();
    let mut scripts = Vec::new();
    if let Some(directory) = config.general.scripts_dir.as_ref()
        && let Ok(entries) = std::fs::read_dir(directory)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
                && path.file_name().and_then(|name| name.to_str()).is_some()
            {
                scripts.push(path.file_name().unwrap().to_string_lossy().into_owned());
            }
        }
    }
    scripts.sort();
    if scripts.is_empty() {
        scripts.push("None".to_string());
    }
    Json(serde_json::json!({ "scripts": scripts }))
}

/// Return the stable subset of SABnzbd's full-status dashboard contract.
///
/// SAB-compatible clients inspect this response as a capability/status
/// document, so preserving its keys and JSON types is more important than
/// inventing measurements RustNZB does not currently collect. Unsupported
/// dashboard measurements therefore use SABnzbd-compatible empty/zero values.
fn handle_fullstatus(state: &AppState) -> Json<serde_json::Value> {
    let config = state.config();
    let general = &config.general;
    let qm = &state.queue_manager;
    let speed_limit = qm.get_speed_limit();
    let pause_int = sab_pause_int(qm.pause_remaining_secs());
    let (free1, total1, free1_norm) = sab_disk_space(&qm.incomplete_dir());
    let (free2, total2, free2_norm) = sab_disk_space(&qm.complete_dir());
    let warnings = sab_warnings(state);

    Json(serde_json::json!({
        "status": {
            "active_lang": "en",
            "active_socks5_proxy": serde_json::Value::Null,
            "apikey": general.api_key.as_deref().unwrap_or(""),
            "cache_art": "0",
            "cache_size": format_size_human(general.cache_size),
            "color_scheme": "Auto",
            "completedir": general.complete_dir.to_string_lossy(),
            "completedirspeed": 0,
            "configfn": state.config_path.to_string_lossy(),
            "confighelpuri": "https://sabnzbd.org/wiki/configuration/5.0/",
            "delayed_assembler": 0,
            "diskspace1": free1,
            "diskspace1_norm": free1_norm,
            "diskspace2": free2,
            "diskspace2_norm": free2_norm,
            "diskspacetotal1": total1,
            "diskspacetotal2": total2,
            "dnslookup": false,
            "downloaddir": general.incomplete_dir.to_string_lossy(),
            "downloaddirspeed": 0,
            "finishaction": qm.queue_complete_action(),
            "folders": Vec::<String>::new(),
            "have_quota": false,
            "have_warnings": warnings.len().to_string(),
            "internetbandwidth": 0,
            "ipv6": serde_json::Value::Null,
            "left_quota": "0 B",
            "loadavg": "",
            "localipv4": serde_json::Value::Null,
            "logfile": general
                .log_file
                .as_ref()
                .map_or_else(String::new, |path| path.to_string_lossy().into_owned()),
            "loglevel": &general.log_level,
            "macos": cfg!(target_os = "macos"),
            "my_home": general.data_dir.to_string_lossy(),
            "my_lcldata": general.data_dir.to_string_lossy(),
            "new_rel_url": serde_json::Value::Null,
            "new_release": serde_json::Value::Null,
            "pause_int": pause_int,
            "paused": qm.is_paused(),
            "paused_all": false,
            "pid": std::process::id(),
            "power_options": false,
            "pp_pause_event": false,
            "publicipv4": serde_json::Value::Null,
            "pystone": 0,
            "quota": "0 B",
            "rtl": false,
            "servers": sab_status_servers(state),
            "speedlimit": sab_speedlimit_percent(speed_limit),
            "speedlimit_abs": speed_limit.to_string(),
            "uptime": format_sab_age(state.started_at.elapsed().as_secs()),
            "url_base": "",
            "version": SABNZBD_COMPAT_VERSION,
            "warnings": warnings,
            "webdir": "",
            "weblogfile": serde_json::Value::Null,
            "windows": cfg!(target_os = "windows"),
        }
    }))
}

/// `mode=server_stats`, in SABnzbd's shape (`api.py::_api_server_stats`):
/// downloaded-byte totals overall and per server, keyed by server name.
/// The data is the same as the native `GET /api/config/servers/stats`.
/// RustNZB keeps rolling 1/7/30-day windows rather than calendar ones, and
/// no per-day timeline, so the date-keyed `daily`, `articles_tried` and
/// `articles_success` objects are empty.
fn handle_server_stats(state: &AppState) -> Json<serde_json::Value> {
    let config = state.config();
    let stats = state.queue_manager.server_stats_get_all(&config.servers);

    let mut servers = serde_json::Map::new();
    let (mut total, mut month, mut week, mut day) = (0_u64, 0_u64, 0_u64, 0_u64);
    for server in &stats {
        total = total.saturating_add(server.total_bytes);
        month = month.saturating_add(server.month_bytes);
        week = week.saturating_add(server.week_bytes);
        day = day.saturating_add(server.today_bytes);

        let mut key = if server.server_name.is_empty() {
            server.server_id.clone()
        } else {
            server.server_name.clone()
        };
        if servers.contains_key(&key) {
            // Two servers share a display name; keep both, keyed apart.
            key = format!("{key} ({})", server.server_id);
        }
        servers.insert(
            key,
            serde_json::json!({
                "total": server.total_bytes,
                "month": server.month_bytes,
                "week": server.week_bytes,
                "day": server.today_bytes,
                "daily": serde_json::Map::new(),
                "articles_tried": serde_json::Map::new(),
                "articles_success": serde_json::Map::new(),
            }),
        );
    }

    Json(serde_json::json!({
        "total": total,
        "month": month,
        "week": week,
        "day": day,
        "servers": servers,
    }))
}

// ---------------------------------------------------------------------------
// Mode handlers
// ---------------------------------------------------------------------------

/// `mode=queue&name=sort&sort=<field>&dir=<asc|desc>`, as SABnzbd's
/// `_api_queue_sort`. Only `dir=desc` reverses, like SABnzbd. Without
/// `sort`, the earlier RustNZB form (remaining percentage, direction in
/// `value`) still works.
fn handle_queue_sort(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let is_desc = |value: &str| {
        value.eq_ignore_ascii_case("desc") || value.eq_ignore_ascii_case("descending")
    };
    let field = match req.sort.as_deref().filter(|sort| !sort.is_empty()) {
        None => crate::QueueSortField::Remaining,
        Some(sort) => match sort.parse() {
            Ok(field) => field,
            Err(()) => {
                return Json(serde_json::json!({
                    "status": false,
                    "error": format!("Unknown sort field: {sort}")
                }));
            }
        },
    };
    let descending = req
        .dir
        .as_deref()
        .or(req.value.as_deref())
        .is_some_and(is_desc);
    state.queue_manager.sort_queue(field, !descending);
    Json(serde_json::json!({ "status": true }))
}

fn handle_queue(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let qm = &state.queue_manager;

    // Sub-commands dispatched via mode=queue&name=<cmd>, matching SABnzbd's
    // real `_api_queue_table` (delete, pause, resume, priority, rename,
    // purge, change_complete_action, sort). `delete_nzf` has no equivalent
    // capability in RustNZB's queue manager yet.
    match req.name.as_deref() {
        Some("delete") => return handle_queue_delete(state, req),
        Some("pause") => return handle_queue_item_pause(state, req),
        Some("resume") => return handle_queue_item_resume(state, req),
        Some("priority") => return handle_queue_priority(state, req),
        Some("rename") => return handle_queue_rename(state, req),
        Some("purge") => return handle_queue_purge(state),
        Some("sort") => return handle_queue_sort(state, req),
        Some("change_complete_action") => return handle_change_complete_action(state, req),
        _ => {}
    }

    let jobs = qm.get_active_jobs();
    let paused = qm.is_paused();
    let speed_bps = qm.get_speed();
    let speed_limit_bps = qm.get_speed_limit();

    let mut response =
        build_queue_response(&jobs, paused, speed_bps, speed_limit_bps, req, |job| {
            qm.post_processing_level(job)
        });
    let queue = &mut response["queue"];
    // Time left of a timed pause (POST /api/queue/pause-for), else "0".
    queue["pause_int"] = sab_pause_int(qm.pause_remaining_secs()).into();
    let (free1, total1, free1_norm) = sab_disk_space(&qm.incomplete_dir());
    let (free2, total2, free2_norm) = sab_disk_space(&qm.complete_dir());
    queue["diskspace1"] = free1.into();
    queue["diskspacetotal1"] = total1.into();
    queue["diskspace1_norm"] = free1_norm.into();
    queue["diskspace2"] = free2.into();
    queue["diskspacetotal2"] = total2.into();
    queue["diskspace2_norm"] = free2_norm.into();
    queue["have_warnings"] = sab_warnings(state).len().to_string().into();
    Json(response)
}

/// SABnzbd `change_complete_action`: `value` is the action run once the queue
/// finishes. RustNZB runs `script_<name>` from its scripts directory; other
/// actions are refused with an error rather than accepted and ignored.
fn handle_change_complete_action(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    match state
        .queue_manager
        .set_queue_complete_action(req.value.as_deref())
    {
        Ok(()) => Json(serde_json::json!({ "status": true })),
        Err(error) => Json(serde_json::json!({ "status": false, "error": error })),
    }
}

/// Most warnings `mode=warnings` lists at once.
const SAB_WARNINGS_LIMIT: usize = 100;

/// SABnzbd-shaped warnings (`GUIHandler` entries: `type`, `text`, `time`, `origin`).
///
/// The live disk-space hold comes first: SABnzbd logs "Too little diskspace
/// forcing PAUSE" when its free-space check pauses the downloader, and
/// RustNZB reports the same warning for as long as its guard holds downloads.
/// Then follow the WARN and ERROR log entries that `clear` has not dismissed,
/// newest first.
fn sab_warnings(state: &AppState) -> Vec<serde_json::Value> {
    let qm = &state.queue_manager;
    let hold = qm
        .disk_space_hold_since()
        .filter(|_| qm.is_paused())
        .map(|since| {
            serde_json::json!({
                "type": "WARNING",
                "text": "Too little diskspace forcing PAUSE",
                "time": since.timestamp(),
                "origin": "disk_guard",
            })
        });
    let logged = state
        .log_buffer
        .warnings(SAB_WARNINGS_LIMIT)
        .into_iter()
        .map(|entry| {
            let kind = if entry.level.eq_ignore_ascii_case("ERROR") {
                "ERROR"
            } else {
                "WARNING"
            };
            serde_json::json!({
                "type": kind,
                "text": entry.message,
                "time": entry.timestamp.timestamp(),
                "origin": entry.target,
            })
        });
    hold.into_iter()
        .chain(logged)
        .take(SAB_WARNINGS_LIMIT)
        .collect()
}

/// SABnzbd's `pause_int` (`Scheduler.pause_int`): the time left of a timed
/// pause as `M:SS`, with minutes not rolling over into hours, or "0" when
/// there is no timed pause.
fn sab_pause_int(remaining_secs: Option<i64>) -> String {
    match remaining_secs {
        None => "0".to_string(),
        Some(secs) => {
            let secs = secs.max(0);
            format!("{}:{:02}", secs / 60, secs % 60)
        }
    }
}

/// SABnzbd's `speedlimit` is a percentage of the configured maximum
/// bandwidth. RustNZB has no maximum-bandwidth setting, so an active limit
/// is reported as 100% and no limit as "0"; the absolute value is carried
/// by `speedlimit_abs`.
fn sab_speedlimit_percent(speed_limit_bps: u64) -> &'static str {
    if speed_limit_bps == 0 { "0" } else { "100" }
}

/// SABnzbd's disk-space values for the filesystem holding `dir`: free and
/// total space in GiB formatted `%.2f` (`diskspaceN` / `diskspacetotalN`),
/// and the free space in human units (`diskspaceN_norm`). All are zero when
/// the space cannot be read.
fn sab_disk_space(dir: &std::path::Path) -> (String, String, String) {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let (free, total) = crate::disk_space::disk_space(dir).unwrap_or_default();
    (
        format!("{:.2}", free as f64 / GIB),
        format!("{:.2}", total as f64 / GIB),
        format_size_human(free),
    )
}

/// Format an elapsed time like SABnzbd's `calc_age` (used for `uptime`):
/// whole days, else whole hours, else whole minutes.
fn format_sab_age(seconds: u64) -> String {
    if seconds >= 86_400 {
        format!("{}d", seconds / 86_400)
    } else if seconds >= 3_600 {
        format!("{}h", seconds / 3_600)
    } else {
        format!("{}m", seconds / 60)
    }
}

/// fullstatus `servers` entries for the configured news servers, using
/// SABnzbd's key names. Only values RustNZB tracks are populated; the rest
/// use SABnzbd's idle defaults.
fn sab_status_servers(state: &AppState) -> Vec<serde_json::Value> {
    sab_server_entries(
        &state.config().servers,
        &state.queue_manager.connection_snapshot(),
        &state.queue_manager.server_health_snapshot(),
    )
}

/// Build the `servers` entries from the configuration and the dispatcher's
/// connection and health snapshots.
fn sab_server_entries(
    servers: &[crate::nzb_core::config::ServerConfig],
    connections: &[(String, usize, usize)],
    health: &[(String, ServerHealthSnapshot)],
) -> Vec<serde_json::Value> {
    servers
        .iter()
        .map(|server| {
            let active = connections
                .iter()
                .find(|(id, _, _)| *id == server.id)
                .map_or_default(|(_, active, _)| *active);
            // A disabled server is not in use, so an old error is not shown.
            let health = health
                .iter()
                .find(|(id, _)| server.enabled && *id == server.id)
                .map(|(_, health)| health.clone())
                .unwrap_or_default();
            serde_json::json!({
                "servername": if server.name.is_empty() { &server.host } else { &server.name },
                "serveractiveconn": active,
                "servertotalconn": server.connections,
                "serverconnections": Vec::<serde_json::Value>::new(),
                "serverssl": u8::from(server.ssl),
                "serversslinfo": "",
                "serveripaddress": serde_json::Value::Null,
                "servercanonname": serde_json::Value::Null,
                "serveractive": server.enabled && health.available,
                "serverwarning": "",
                "servererror": health.error.unwrap_or_default(),
                "serverpriority": server.priority,
                "serveroptional": u8::from(server.optional),
                // SABnzbd's `to_units(0)`, with its trailing space.
                "serverbps": "0 ",
            })
        })
        .collect()
}

fn build_queue_response(
    jobs: &[NzbJob],
    paused: bool,
    speed_bps: u64,
    speed_limit_bps: u64,
    req: &SabApiRequest,
    pp_level: impl Fn(&NzbJob) -> u8,
) -> serde_json::Value {
    let start = req.start.unwrap_or(0);
    let limit = req.limit.unwrap_or(0);
    let category_query = req
        .cat
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .or(req.category.as_deref());
    let categories = comma_separated(category_query);
    let priorities = comma_separated(req.priority.as_deref());
    let statuses = comma_separated(req.status.as_deref());
    let nzo_ids = comma_separated(req.nzo_ids.as_deref());
    let search = req
        .search
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);

    let matching_jobs: Vec<&NzbJob> = jobs
        .iter()
        .filter(|job| {
            search
                .as_ref()
                .is_none_or(|term| job.name.to_lowercase().contains(term))
                && (categories.is_empty()
                    || categories.iter().any(|category| {
                        sab_resolve_category(category).eq_ignore_ascii_case(&job.category)
                    }))
                && (priorities.is_empty()
                    || priorities
                        .iter()
                        .any(|priority| sab_priority_matches(job.priority, priority)))
                && (statuses.is_empty()
                    || statuses
                        .iter()
                        .any(|status| status.eq_ignore_ascii_case(sab_queue_status(job.status))))
                && (nzo_ids.is_empty()
                    || nzo_ids
                        .iter()
                        .any(|nzo_id| queue_nzo_id(job).eq_ignore_ascii_case(nzo_id)))
        })
        .collect();

    let page = matching_jobs
        .iter()
        .skip(start)
        .take(if limit == 0 { usize::MAX } else { limit });
    let mut running_bytes = matching_jobs
        .iter()
        .take(start)
        .filter(|job| queue_totals_include(job))
        .map(|job| remaining_bytes(job))
        .fold(0_u64, u64::saturating_add);
    let slots: Vec<SabQueueSlot> = page
        .enumerate()
        .map(|(offset, job)| {
            if queue_totals_include(job) {
                running_bytes = running_bytes.saturating_add(remaining_bytes(job));
            }
            SabQueueSlot::from_job(
                job,
                start + offset,
                paused,
                running_bytes,
                speed_bps,
                pp_level(job),
            )
        })
        .collect();

    let active_totals = jobs.iter().filter(|job| queue_totals_include(job));
    let total_bytes = active_totals
        .clone()
        .map(queue_size_bytes)
        .fold(0_u64, u64::saturating_add);
    let bytes_left = active_totals
        .map(remaining_bytes)
        .fold(0_u64, u64::saturating_add);
    let total_slots = jobs.iter().filter(|job| queue_totals_include(job)).count();
    let total_mb = total_bytes as f64 / 1_048_576.0;
    let left_mb = bytes_left as f64 / 1_048_576.0;

    serde_json::json!({
        "queue": {
            "version": SABNZBD_COMPAT_VERSION,
            "status": queue_status(paused, jobs),
            "paused": paused,
            "pause_int": "0",
            // SABnzbd uses `paused_all` for a distinct scheduler condition;
            // the ordinary global pause endpoint only sets `paused`.
            "paused_all": false,
            "speedlimit": sab_speedlimit_percent(speed_limit_bps),
            "speedlimit_abs": speed_limit_bps.to_string(),
            "speed": format_speed(speed_bps),
            "kbpersec": format!("{:.2}", speed_bps as f64 / 1024.0),
            "mbleft": format!("{left_mb:.2}"),
            "mb": format!("{total_mb:.2}"),
            "sizeleft": format_size_human(bytes_left),
            "size": format_size_human(total_bytes),
            "noofslots_total": total_slots,
            "noofslots": matching_jobs.len(),
            "limit": limit,
            "start": start,
            "finish": start.saturating_add(limit),
            "timeleft": format_timeleft(bytes_left, speed_bps),
            "diskspace1": "0.00",
            "diskspace2": "0.00",
            "diskspace1_norm": "0 B",
            "diskspace2_norm": "0 B",
            "diskspacetotal1": "0.00",
            "diskspacetotal2": "0.00",
            "have_warnings": "0",
            "finishaction": null,
            "quota": "0 B",
            "have_quota": false,
            "left_quota": "0 B",
            "cache_art": "0",
            "cache_size": "0 B",
            "slots": slots
        }
    })
}

fn comma_separated(value: Option<&str>) -> Vec<&str> {
    value
        .into_iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect()
}

/// SABnzbd's numeric code for a priority (`sabnzbd/constants.py`).
fn sab_priority_code(priority: Priority) -> i32 {
    match priority {
        Priority::Low => -1,
        Priority::Normal => 0,
        Priority::High => 1,
        Priority::Force => 2,
    }
}

fn sab_priority_matches(priority: Priority, requested: &str) -> bool {
    requested == sab_priority_code(priority).to_string()
        || requested.eq_ignore_ascii_case(sab_priority_name(priority))
}

/// Top-level queue status. Derived from job state rather than the
/// instantaneous speed sample, which drops to 0 between bursts of an active
/// download and made the status flap to `Idle`.
fn queue_status(paused: bool, jobs: &[NzbJob]) -> &'static str {
    if paused {
        "Paused"
    } else if jobs.iter().any(|job| job.status == JobStatus::Downloading) {
        "Downloading"
    } else {
        "Idle"
    }
}

fn queue_totals_include(job: &NzbJob) -> bool {
    !matches!(job.status, JobStatus::Completed | JobStatus::Failed)
}

/// Handle mode=queue&name=delete&value=nzo_id(s) (SABnzbd queue delete).
/// `value` may be a comma-separated list of nzo_ids, matching SABnzbd's
/// `_api_queue_delete`. RustNZB's `remove_job` already always cleans up a
/// job's incomplete work directory, so `del_files` (unlike in history
/// delete) doesn't change queue-delete behavior here.
fn handle_queue_delete(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let target = req.value.as_deref().unwrap_or("");
    if target.is_empty() {
        return Json(serde_json::json!({ "status": false, "error": "No job ID" }));
    }

    let qm = &state.queue_manager;

    // "all" removes everything from the queue
    if target.eq_ignore_ascii_case("all") {
        let jobs = qm.get_jobs();
        for job in &jobs {
            let _ = qm.remove_job(&job.id);
        }
        tracing::info!(
            count = jobs.len(),
            "All jobs removed from queue via arr API"
        );
        return Json(serde_json::json!({ "status": true }));
    }

    let jobs = qm.get_jobs();
    let mut removed_ids: Vec<String> = Vec::new();
    for raw_id in target.split(',').map(str::trim).filter(|id| !id.is_empty()) {
        let search_id = raw_id.trim_prefix("SABnzbd_nzo_");
        if let Some(job) = jobs.iter().find(|job| job_id_matches(&job.id, search_id)) {
            let _ = qm.remove_job(&job.id);
            tracing::info!(id = %job.id, "Job removed from queue via arr API (mode=queue)");
            removed_ids.push(queue_nzo_id(job));
        }
    }

    Json(serde_json::json!({ "status": !removed_ids.is_empty(), "nzo_ids": removed_ids }))
}

/// Handle mode=queue&name=pause&value=nzo_ID.
fn handle_queue_item_pause(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let target = req.value.as_deref().unwrap_or("");
    let search_id = target.trim_prefix("SABnzbd_nzo_");
    let Some(job) = state
        .queue_manager
        .get_jobs()
        .into_iter()
        .find(|job| job_id_matches(&job.id, search_id))
    else {
        return Json(serde_json::json!({ "status": false, "error": "Job not found" }));
    };
    match state.queue_manager.pause_job(&job.id) {
        Ok(()) => Json(serde_json::json!({ "status": true })),
        Err(error) => Json(serde_json::json!({ "status": false, "error": error.to_string() })),
    }
}

/// Handle mode=queue&name=resume&value=nzo_ID.
fn handle_queue_item_resume(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    resume_one_job(state, req.value.as_deref().unwrap_or(""))
}

/// Resume the one job a client named, for both SAB resume routes. An ID that
/// names no job is an error: it must never report success or resume anything
/// else.
fn resume_one_job(state: &AppState, target: &str) -> Json<serde_json::Value> {
    let qm = &state.queue_manager;
    if qm.is_paused() {
        return Json(serde_json::json!({
            "status": false,
            "error": "Cannot resume an individual job while downloads are globally paused"
        }));
    }
    let search_id = target.trim_prefix("SABnzbd_nzo_");
    let Some(job) = qm
        .get_jobs()
        .into_iter()
        .find(|job| job_id_matches(&job.id, search_id))
    else {
        return Json(serde_json::json!({ "status": false, "error": "Job not found" }));
    };
    match qm.resume_job(&job.id) {
        Ok(()) => {
            tracing::info!(id = %job.id, "Job resumed via arr API");
            Json(serde_json::json!({ "status": true }))
        }
        Err(error) => Json(serde_json::json!({ "status": false, "error": error.to_string() })),
    }
}

/// Handle mode=queue&name=priority&value=nzo_id(s)&value2=priority.
/// `value` may be a comma-separated list of nzo_ids, matching SABnzbd's
/// `_api_queue_priority`.
fn handle_queue_priority(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let target = req.value.as_deref().unwrap_or("");
    let priority = req.value2.as_deref().unwrap_or("");
    if target.is_empty() || priority.is_empty() {
        return Json(serde_json::json!({
            "status": false,
            "error": "Missing value (job id) or value2 (priority)"
        }));
    }

    let pause = sab_priority_is_paused(priority);
    let priority_value = sab_priority_to_priority(priority);
    let qm = &state.queue_manager;
    // set_job_priority requires an exact job-id match, but clients only ever
    // know the truncated SABnzbd_nzo_<12 chars> form -- resolve the full id
    // by prefix first, the same way pause/resume/rename/change_cat do.
    let jobs = qm.get_jobs();
    let mut applied = false;
    for raw_id in target.split(',').map(str::trim).filter(|id| !id.is_empty()) {
        let search_id = raw_id.trim_prefix("SABnzbd_nzo_");
        if let Some(job) = jobs.iter().find(|job| job_id_matches(&job.id, search_id))
            && if pause {
                qm.pause_job(&job.id).is_ok()
            } else {
                qm.set_job_priority_resuming_paused(&job.id, priority_value)
                    .is_ok()
            }
        {
            applied = true;
        }
    }

    Json(serde_json::json!({ "status": applied }))
}

/// Handle mode=queue&name=rename&value=nzo_id&value2=new_name.
fn handle_queue_rename(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let target = req.value.as_deref().unwrap_or("");
    let new_name = req.value2.as_deref().unwrap_or("");
    if target.is_empty() || new_name.is_empty() {
        return Json(serde_json::json!({
            "status": false,
            "error": "Missing value (job id) or value2 (new name)"
        }));
    }

    let id = target.trim_prefix("SABnzbd_nzo_");
    // SABnzbd's rename also carries the archive password, as `value3`: the
    // job keeps its password when it is absent and loses it when it is empty.
    let result = state
        .queue_manager
        .rename_job(id, new_name)
        .and_then(|()| match &req.value3 {
            Some(password) => state
                .queue_manager
                .set_job_password(id, Some(password.clone())),
            None => Ok(()),
        });
    match result {
        Ok(()) => Json(serde_json::json!({ "status": true })),
        Err(error) => Json(serde_json::json!({ "status": false, "error": error.to_string() })),
    }
}

/// Handle mode=queue&name=purge (remove every queued job).
fn handle_queue_purge(state: &AppState) -> Json<serde_json::Value> {
    let qm = &state.queue_manager;
    let jobs = qm.get_jobs();
    let nzo_ids: Vec<String> = jobs.iter().map(queue_nzo_id).collect();
    for job in &jobs {
        let _ = qm.remove_job(&job.id);
    }
    tracing::info!(count = nzo_ids.len(), "Queue purged via arr API");
    Json(serde_json::json!({ "status": !nzo_ids.is_empty(), "nzo_ids": nzo_ids }))
}

fn handle_history(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let qm = &state.queue_manager;

    // Sub-commands: mode=history&name=delete&value=nzo_ID
    if req.name.as_deref() == Some("delete") {
        return handle_history_delete(state, req);
    }

    let history_update = qm.history_update();
    if history_is_unchanged(req.last_history_update, history_update) {
        return Json(unchanged_history_response());
    }

    // Filter, count and total over the light pre-blob columns; only the
    // returned page is loaded in full.
    let summaries = arr_history_summaries(qm);
    let postprocessing: Vec<_> = qm
        .get_jobs()
        .into_iter()
        .filter(|job| {
            matches!(
                job.status,
                JobStatus::Verifying
                    | JobStatus::Repairing
                    | JobStatus::Extracting
                    | JobStatus::PostProcessing
            )
        })
        .map(|job| {
            let level = qm.post_processing_level(&job);
            (job, level)
        })
        .collect();

    Json(build_history_response_with(
        &summaries,
        &postprocessing,
        req,
        history_update,
        |ids| qm.history_get_listed(ids).unwrap_or_default(),
    ))
}

/// The addfile response for an NZB refused as a duplicate: what SABnzbd
/// returns, `status: true` with no `nzo_ids`, which the arrs blocklist.
fn sab_duplicate_refusal() -> serde_json::Value {
    serde_json::json!({ "status": true, "nzo_ids": [] })
}

#[cfg(test)]
fn build_history_response(
    entries: &[HistoryEntry],
    postprocessing: &[(NzbJob, u8)],
    req: &SabApiRequest,
    history_update: u64,
) -> serde_json::Value {
    let summaries: Vec<HistorySummary> = entries.iter().map(history_summary_of).collect();
    build_history_response_with(&summaries, postprocessing, req, history_update, |ids| {
        ids.iter()
            .filter_map(|id| entries.iter().find(|entry| &entry.id == id).cloned())
            .collect()
    })
}

#[cfg(test)]
fn history_summary_of(entry: &HistoryEntry) -> HistorySummary {
    HistorySummary {
        id: entry.id.clone(),
        name: entry.name.clone(),
        category: entry.category.clone(),
        status: entry.status,
        total_bytes: entry.total_bytes,
        downloaded_bytes: entry.downloaded_bytes,
        added_at: entry.added_at,
        completed_at: entry.completed_at,
        output_dir: entry.output_dir.clone(),
        error_message: entry.error_message.clone(),
    }
}

/// A history entry carrying only the summary columns. Its slot has every
/// field the SAB history filters read; the page is rebuilt from full rows.
fn summary_entry(summary: &HistorySummary) -> HistoryEntry {
    HistoryEntry {
        client_removal: None,
        id: summary.id.clone(),
        name: summary.name.clone(),
        category: summary.category.clone(),
        status: summary.status,
        total_bytes: summary.total_bytes,
        downloaded_bytes: summary.downloaded_bytes,
        added_at: summary.added_at,
        completed_at: summary.completed_at,
        download_time_secs: None,
        output_dir: summary.output_dir.clone(),
        stages: Vec::new(),
        error_message: summary.error_message.clone(),
        failure_code: None,
        post_processing: None,
        delete_archives: None,
        server_stats: Vec::new(),
        nzb_data: None,
        retry_data: None,
        par2_volumes_fetched: None,
        par2_volumes_available: None,
    }
}

/// Build the SAB history response from summary rows, loading full rows
/// (via `load_full`, in the order given) only for the history slots on the
/// requested page.
fn build_history_response_with(
    summaries: &[HistorySummary],
    postprocessing: &[(NzbJob, u8)],
    req: &SabApiRequest,
    history_update: u64,
    load_full: impl FnOnce(&[String]) -> Vec<HistoryEntry>,
) -> serde_json::Value {
    let mut slots: Vec<(Option<&str>, SabHistorySlot)> = postprocessing
        .iter()
        .map(|(job, level)| (None, SabHistorySlot::from_postprocessing(job, *level)))
        .chain(summaries.iter().map(|summary| {
            (
                Some(summary.id.as_str()),
                SabHistorySlot::from_entry(&summary_entry(summary)),
            )
        }))
        .filter(|(_, slot)| history_slot_matches(slot, req))
        .collect();
    let noofslots = slots.len();
    let ppslots = slots.iter().filter(|(_, slot)| slot.postprocessing).count();
    let start = req.start.unwrap_or(0).min(slots.len());
    let limit = req.limit.filter(|limit| *limit != 0).unwrap_or(50);
    let end = start.saturating_add(limit).min(slots.len());
    let page: Vec<_> = slots.drain(start..end).collect();
    let ids: Vec<String> = page
        .iter()
        .filter_map(|(id, _)| id.map(str::to_owned))
        .collect();
    let full = load_full(&ids);
    let slots: Vec<SabHistorySlot> = page
        .into_iter()
        .map(|(id, slot)| {
            // A row deleted since the summary scan keeps its summary slot.
            id.and_then(|id| full.iter().find(|entry| entry.id == id))
                .map_or(slot, SabHistorySlot::from_entry)
        })
        .collect();

    let entries = summaries;
    let total_bytes: u64 = entries.iter().map(|entry| entry.downloaded_bytes).sum();
    let now = chrono::Utc::now();
    let period_bytes = |days| {
        entries
            .iter()
            .filter(|entry| entry.completed_at >= now - chrono::Duration::days(days))
            .map(|entry| entry.downloaded_bytes)
            .sum::<u64>()
    };

    serde_json::json!({
        "history": {
            "total_size": format_size_human(total_bytes),
            "month_size": format_size_human(period_bytes(30)),
            "week_size": format_size_human(period_bytes(7)),
            "day_size": format_size_human(period_bytes(1)),
            "slots": slots,
            "noofslots": noofslots,
            "ppslots": ppslots,
            "last_history_update": history_update,
            "version": SABNZBD_COMPAT_VERSION
        }
    })
}

/// Every history row's summary columns, newest first; empty on a DB error.
fn history_summaries(qm: &crate::queue_manager::QueueManager) -> Vec<HistorySummary> {
    qm.history_summaries(&HistoryFilter::default())
        .unwrap_or_default()
}

fn history_is_unchanged(requested: Option<u64>, current: u64) -> bool {
    requested == Some(current)
}

fn unchanged_history_response() -> serde_json::Value {
    serde_json::json!({ "history": false })
}

fn history_slot_matches(slot: &SabHistorySlot, req: &SabApiRequest) -> bool {
    // RustNZB currently has no archived-history tier, so an archive-only
    // request correctly has no matches.
    if req.archive.as_deref().is_some_and(sab_query_bool) {
        return false;
    }

    if let Some(search) = req.search.as_deref().filter(|value| !value.is_empty()) {
        let search = search.to_lowercase();
        if !slot.name.to_lowercase().contains(&search)
            && !slot.nzb_name.to_lowercase().contains(&search)
        {
            return false;
        }
    }

    let categories = req.cat.as_deref().or(req.category.as_deref());
    let category_matches = categories.is_none_or(|values| {
        values.is_empty()
            || values.split(',').map(str::trim).any(|value| {
                sab_resolve_category(value)
                    .eq_ignore_ascii_case(sab_resolve_category(&slot.category))
            })
    });
    if !category_matches {
        return false;
    }

    let failed_only = req.failed_only.as_deref().is_some_and(sab_query_bool);
    if failed_only {
        if !slot.status.eq_ignore_ascii_case("Failed") {
            return false;
        }
    } else if !matches_csv(req.status.as_deref(), &slot.status) {
        return false;
    }

    req.nzo_ids.as_deref().is_none_or(|ids| {
        ids.is_empty()
            || ids.split(',').map(str::trim).any(|id| {
                let raw = slot.nzo_id.trim_prefix("SABnzbd_nzo_");
                let query = id.trim_prefix("SABnzbd_nzo_");
                id == slot.nzo_id || job_id_matches(raw, query)
            })
    })
}

fn matches_csv(values: Option<&str>, actual: &str) -> bool {
    values.is_none_or(|values| {
        values.is_empty()
            || values
                .split(',')
                .map(str::trim)
                .any(|value| value.eq_ignore_ascii_case(actual))
    })
}

fn sab_query_bool(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Handle mode=history&name=delete&value=nzo_ID (SABnzbd history delete)
/// `value` may be a comma-separated list of nzo_ids, matching SABnzbd's
/// `_api_history_delete`, or `all`, `failed` or `completed`, which `search`
/// narrows by job name. `search` is ignored when `value` names ids.
///
/// `del_files=1` additionally removes the output directories of the *failed*
/// entries it matched. As in SABnzbd 5.0.4, a completed download's files are
/// never deleted here, whether it was selected in bulk or by id.
///
/// With `general.keep_history_on_arr_delete` (the default) the History row
/// is kept, marked as removed by the calling client, and drops out of the
/// SABnzbd history the *arrs poll. An *arr's "Remove Completed" should not
/// erase rustnzb's own record of the download.
fn handle_history_delete(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let target = req.value.as_deref().unwrap_or("");
    if target.is_empty() {
        return Json(serde_json::json!({ "status": false, "error": "No job ID" }));
    }

    let qm = &state.queue_manager;
    let del_files = req.del_files.as_deref().is_some_and(sab_query_bool);
    let keep_rows = state.config().general.keep_history_on_arr_delete;
    let all_entries = history_summaries(qm);
    let entries = if keep_rows {
        without_client_removed(qm, all_entries.clone())
    } else {
        all_entries.clone()
    };

    // `value=all` selects everything; `value=failed` / `value=completed`
    // select every entry with that status (SABnzbd `_api_history_delete`).
    let status_filter = if target.eq_ignore_ascii_case("failed") {
        Some(JobStatus::Failed)
    } else if target.eq_ignore_ascii_case("completed") {
        Some(JobStatus::Completed)
    } else {
        None
    };
    let bulk = status_filter.is_some() || target.eq_ignore_ascii_case("all");
    let removed: Vec<HistorySummary> = if bulk {
        entries
            .iter()
            .filter(|entry| status_filter.is_none_or(|status| entry.status == status))
            .filter(|entry| history_name_matches(&entry.name, req.search.as_deref()))
            .cloned()
            .collect()
    } else {
        let mut matched: Vec<HistorySummary> = Vec::new();
        for raw_id in target.split(',').map(str::trim).filter(|id| !id.is_empty()) {
            let search_id = raw_id.trim_prefix("SABnzbd_nzo_");
            if let Some(entry) = entries
                .iter()
                .find(|entry| job_id_matches(&entry.id, search_id))
                && !matched.iter().any(|seen| seen.id == entry.id)
            {
                matched.push(entry.clone());
            }
        }
        matched
    };

    let mut removed_ok: Vec<HistorySummary> = Vec::new();
    let mut error = None;
    if keep_rows {
        let removed_by = req.client.as_deref().unwrap_or("SABnzbd API client");
        // Only failed entries lose their files, so only they are marked so.
        let (failed, others): (Vec<_>, Vec<_>) = removed
            .iter()
            .cloned()
            .partition(|entry| entry.status == JobStatus::Failed);
        for (group, files_deleted) in [(failed, del_files), (others, false)] {
            if group.is_empty() {
                continue;
            }
            let ids: Vec<String> = group.iter().map(|entry| entry.id.clone()).collect();
            match qm.history_mark_client_removed(&ids, removed_by, files_deleted) {
                Ok(_) => {
                    tracing::info!(
                        count = ids.len(),
                        client = removed_by,
                        files_deleted,
                        "History entries removed via arr API (mode=history); rows kept"
                    );
                    removed_ok.extend(group);
                }
                Err(e) => {
                    error = Some(e);
                    break;
                }
            }
        }
    } else {
        // Remove exactly the selected ids, even for `all`: clearing the whole
        // table would ignore `search` and drop jobs that finished meanwhile.
        for entry in &removed {
            match qm.history_remove(&entry.id) {
                Ok(()) => {
                    tracing::info!(id = %entry.id, "Entry removed from history via arr API (mode=history)");
                    removed_ok.push(entry.clone());
                }
                // A bulk clear stops at the first failure; a list of ids
                // skips the one that failed, as it always has.
                Err(e) if bulk => {
                    error = Some(e);
                    break;
                }
                Err(_) => {}
            }
        }
    }

    if del_files {
        // Completed entries keep their files even when their row was just
        // removed, or was hidden from the *arrs by an earlier delete, so a
        // directory they share with a failed entry must survive too.
        let visible: HashSet<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
        let gone: HashSet<&str> = removed_ok.iter().map(|entry| entry.id.as_str()).collect();
        let kept: Vec<_> = all_entries
            .into_iter()
            .filter(|entry| {
                let id = entry.id.as_str();
                entry.status != JobStatus::Failed || (visible.contains(id) && !gone.contains(id))
            })
            .collect();
        let failed: Vec<_> = removed_ok
            .iter()
            .filter(|entry| entry.status == JobStatus::Failed)
            .cloned()
            .collect();
        delete_history_files(qm, &failed, &kept);
    }

    match error {
        Some(error) => Json(serde_json::json!({
            "status": false,
            "error": error.to_string()
        })),
        None if bulk => Json(serde_json::json!({ "status": true })),
        None => Json(serde_json::json!({ "status": !removed_ok.is_empty() })),
    }
}

/// The history rows the *arrs see: every row but those an *arr already
/// removed and rustnzb kept. Empty on a DB error, like [`history_summaries`].
fn arr_history_summaries(qm: &crate::queue_manager::QueueManager) -> Vec<HistorySummary> {
    without_client_removed(qm, history_summaries(qm))
}

/// `summaries` less the rows an *arr already removed and rustnzb kept.
fn without_client_removed(
    qm: &crate::queue_manager::QueueManager,
    mut summaries: Vec<HistorySummary>,
) -> Vec<HistorySummary> {
    let removed = qm.history_client_removed_ids().unwrap_or_default();
    summaries.retain(|entry| !removed.contains(&entry.id));
    summaries
}

/// Whether a bulk history delete with this `search` selects a job named
/// `name`: a case-insensitive substring match, and no search selects all.
///
/// Unlike the listing filter in [`history_slot_matches`] this ignores the NZB
/// name, which is always `<name>.nzb`: `search=nzb` would match every entry.
fn history_name_matches(name: &str, search: Option<&str>) -> bool {
    search.is_none_or(|search| name.to_lowercase().contains(&search.to_lowercase()))
}

/// Remove the output directories of `removed`, but never a directory that an
/// entry in `kept` or a queued job still uses, and never a path that is not
/// strictly inside the complete directory or a category directory.
fn delete_history_files(
    qm: &crate::queue_manager::QueueManager,
    removed: &[HistorySummary],
    kept: &[HistorySummary],
) {
    let mut protected: Vec<std::path::PathBuf> = kept
        .iter()
        .map(|entry| entry.output_dir.clone())
        .chain(qm.get_jobs().into_iter().map(|job| job.output_dir))
        .collect();
    for entry in removed {
        if !history_output_dir_is_deletable(qm, &entry.output_dir, &protected) {
            tracing::warn!(
                dir = %entry.output_dir.display(),
                "Skipping history file deletion: directory is shared or outside the download roots"
            );
            continue;
        }
        if let Err(error) = std::fs::remove_dir_all(&entry.output_dir) {
            tracing::warn!(dir = %entry.output_dir.display(), %error, "History file deletion failed");
        }
        protected.push(entry.output_dir.clone());
    }
}

fn history_output_dir_is_deletable(
    qm: &crate::queue_manager::QueueManager,
    dir: &std::path::Path,
    protected: &[std::path::PathBuf],
) -> bool {
    if dir.as_os_str().is_empty() || protected.iter().any(|used| used == dir) {
        return false;
    }
    let Ok(canonical) = std::fs::canonicalize(dir) else {
        return false;
    };
    let mut roots = vec![qm.complete_dir()];
    for category in qm.categories() {
        if let Some(root) = category.output_dir {
            roots.push(if root.is_absolute() {
                root
            } else {
                qm.complete_dir().join(root)
            });
        }
    }
    roots.iter().any(|root| {
        std::fs::canonicalize(root)
            .is_ok_and(|root| canonical.starts_with(&root) && canonical != root)
    })
}

/// SAB `mode=set_config` error, the shape *arr clients already parse:
/// `{status: false, error: "..."}`.
fn sab_error(message: impl Into<String>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": false, "error": message.into() }))
}

/// Settings an *arr may change through `mode=set_config`.
///
/// Documented allowlist (decision D8: Normal keys that map one to one, plus
/// categories). Anything else, including Sensitive keys and paths, is refused.
///
/// | SAB section.keyword | Registry / store |
/// | --- | --- |
/// | `misc.bandwidth_max` | `general.speed_limit_bps` (K/M/G suffix, bytes/sec; `0` clears) |
/// | `misc.history_retention` | `general.history_retention` (non-negative integer) |
/// | `categories.<name>.name` | create or rename a category (Radarr/Sonarr) |
/// | `categories.<name>.dir` | that category's `output_dir` (`*` is the Default category) |
/// | `categories.<name>.pp` | that category's post-processing level `0`–`3` |
const SAB_SET_CONFIG_ALLOWLIST: &str = "misc.bandwidth_max, misc.history_retention, \
categories.<name>.{name,dir,pp}";

/// `mode=set_config&section=&keyword=&value=`.
///
/// Only [`SAB_SET_CONFIG_ALLOWLIST`] is writable. Writes go through
/// `AppState::update_config_and_apply`, the same path as `PATCH /api/config`:
/// registry type checks, override locks, and `RUSTNZB_ALLOWED_ROOTS`.
/// Sensitive keys are refused even when a future mapping would name them,
/// because the SAB API cannot step up.
async fn handle_set_config(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let section = req.section.as_deref().unwrap_or("").trim();
    let keyword = req.keyword.as_deref().unwrap_or("").trim();
    let value = req.value.as_deref().unwrap_or("").trim();
    if section.is_empty() || keyword.is_empty() {
        return sab_error("set_config requires section and keyword");
    }
    match section {
        "misc" => set_config_misc(state, keyword, value).await,
        "categories" => set_config_category(state, keyword, value).await,
        _ => sab_error(format!(
            "{section}.{keyword} is not writable through set_config; allowlist: {SAB_SET_CONFIG_ALLOWLIST}"
        )),
    }
}

async fn set_config_misc(state: &AppState, keyword: &str, value: &str) -> Json<serde_json::Value> {
    let (key, json_value) = match keyword {
        "bandwidth_max" => {
            let Some(bytes) = parse_sab_units(value).filter(|amount| *amount <= u64::MAX as f64)
            else {
                return sab_error(format!("Invalid speed limit: {value}"));
            };
            ("general.speed_limit_bps", serde_json::json!(bytes as u64))
        }
        "history_retention" => {
            let Ok(days) = value.parse::<u64>() else {
                return sab_error(format!("Invalid history retention: {value}"));
            };
            let stored = if days == 0 {
                serde_json::Value::Null
            } else {
                serde_json::json!(days)
            };
            ("general.history_retention", stored)
        }
        _ => {
            return sab_error(format!(
                "misc.{keyword} is not writable through set_config; allowlist: {SAB_SET_CONFIG_ALLOWLIST}"
            ));
        }
    };
    match apply_registry_setting(state, key, json_value).await {
        Ok(()) => Json(serde_json::json!({ "status": true })),
        Err(message) => sab_error(message),
    }
}

/// Write one registry leaf the way `PATCH /api/config` does: kind check,
/// locked-key refusal, then `update_config_and_apply` (path policy included).
async fn apply_registry_setting(
    state: &AppState,
    key: &str,
    value: serde_json::Value,
) -> Result<(), String> {
    if state.config_managed() {
        return Err("managed".to_string());
    }
    use crate::nzb_core::config_registry::{self, AuthClass};
    let setting = config_registry::get(key).ok_or_else(|| format!("unknown setting: {key}"))?;
    if setting.class == AuthClass::Sensitive {
        return Err(format!(
            "{key} is sensitive and cannot be changed through the SABnzbd API"
        ));
    }
    let checked = config_registry::validate_value(&setting.kind, &value)?;
    if let Some(over) = state.overrides().get(key) {
        return Err(format!("{key} is locked by {}", over.source));
    }
    let key = setting.key;
    state
        .update_config_and_apply(
            move |config| -> Result<(), anyhow::Error> {
                let mut document = serde_json::to_value(&*config)?;
                config_registry::set_leaf(&mut document, key, checked)
                    .map_err(anyhow::Error::msg)?;
                let next: crate::nzb_core::config::AppConfig = serde_json::from_value(document)?;
                let problems = next.validate();
                if let Some(problem) = problems.into_iter().next() {
                    anyhow::bail!(problem);
                }
                *config = next;
                Ok(())
            },
            move |live, ()| {
                let config = live.config();
                let general = &config.general;
                match key {
                    "general.speed_limit_bps" => {
                        live.queue_manager()
                            .set_speed_limit(general.speed_limit_bps);
                    }
                    "general.history_retention" => {
                        live.queue_manager()
                            .set_history_retention(general.history_retention);
                    }
                    _ => {}
                }
            },
        )
        .await
        .map_err(|error| error.to_string())
}

/// `section=categories&keyword=<name>.<field>`.
///
/// `name` creates the category when it is missing (Radarr/Sonarr send the
/// folder and the processing level as later keywords) and renames it when it
/// already exists. `dir` and `pp` update the existing category; `dir` is
/// confined by the same allowed-roots check as the native category API.
async fn set_config_category(
    state: &AppState,
    keyword: &str,
    value: &str,
) -> Json<serde_json::Value> {
    let Some((raw_name, field)) = keyword.rsplit_once('.') else {
        return sab_error("categories keyword must be <name>.name, <name>.dir or <name>.pp");
    };
    if raw_name.is_empty() || !matches!(field, "name" | "dir" | "pp") {
        return sab_error(format!(
            "categories.{keyword} is not writable through set_config; allowlist: {SAB_SET_CONFIG_ALLOWLIST}"
        ));
    }
    let current_name = sab_resolve_category(raw_name).to_string();
    let (field, value) = (field.to_string(), value.to_string());
    let result = state
        .update_config_and_apply(
            move |config| -> Result<(), anyhow::Error> {
                match field.as_str() {
                    "name" => {
                        let new_name = if value == SAB_DEFAULT_CATEGORY_SENTINEL {
                            "Default".to_string()
                        } else {
                            value.clone()
                        };
                        if let Some(existing) = config
                            .categories
                            .iter_mut()
                            .find(|category| category.name.eq_ignore_ascii_case(&current_name))
                        {
                            existing.name = new_name;
                        } else if !config
                            .categories
                            .iter()
                            .any(|category| category.name.eq_ignore_ascii_case(&new_name))
                        {
                            config
                                .categories
                                .push(crate::nzb_core::config::CategoryConfig {
                                    name: new_name,
                                    ..crate::nzb_core::config::CategoryConfig::default()
                                });
                        }
                    }
                    "dir" => {
                        let category = config
                            .categories
                            .iter_mut()
                            .find(|category| category.name.eq_ignore_ascii_case(&current_name))
                            .ok_or_else(|| {
                                anyhow::anyhow!("category '{current_name}' not found")
                            })?;
                        category.output_dir = if value.is_empty() {
                            None
                        } else {
                            Some(std::path::PathBuf::from(&value))
                        };
                    }
                    "pp" => {
                        let level: u8 = value.parse().map_err(|_| {
                            anyhow::anyhow!("Invalid post-processing level: {value}")
                        })?;
                        if level > 3 {
                            anyhow::bail!("Invalid post-processing level: {value}");
                        }
                        let category = config
                            .categories
                            .iter_mut()
                            .find(|category| category.name.eq_ignore_ascii_case(&current_name))
                            .ok_or_else(|| {
                                anyhow::anyhow!("category '{current_name}' not found")
                            })?;
                        category.post_processing = level;
                    }
                    _ => unreachable!(),
                }
                for category in &config.categories {
                    category.validate().map_err(anyhow::Error::msg)?;
                }
                Ok(())
            },
            |live, ()| {
                live.queue_manager()
                    .set_categories(live.config().categories.clone());
            },
        )
        .await;
    match result {
        Ok(()) => Json(serde_json::json!({ "status": true })),
        Err(error) => sab_error(error.to_string()),
    }
}

fn handle_get_config(state: &AppState) -> Json<serde_json::Value> {
    let config = state.config();
    let categories: Vec<serde_json::Value> = config
        .categories
        .iter()
        .map(|c| {
            serde_json::json!({
                "name": c.name,
                "dir": c.output_dir.as_deref().unwrap_or(std::path::Path::new("")).to_string_lossy(),
                "pp": c.post_processing.to_string(),
                "order": 0,
                "newzbin": "",
                "priority": 0,
            })
        })
        .collect();

    Json(serde_json::json!({
        "config": {
            "misc": {
                "complete_dir": config.general.complete_dir,
            },
            "categories": categories,
        }
    }))
}

fn handle_pause(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let qm = &state.queue_manager;

    // If `name` or `value` contains a specific nzo_id, pause just that job
    let target_id = req.name.as_deref().or(req.value.as_deref());

    if let Some(nzo_id) = target_id
        && !nzo_id.is_empty()
    {
        let search_id = nzo_id.trim_prefix("SABnzbd_nzo_");

        // Try to find and pause the job
        if let Some(job) = qm
            .get_jobs()
            .into_iter()
            .find(|job| job_id_matches(&job.id, search_id))
        {
            let _ = qm.pause_job(&job.id);
            tracing::info!(id = %job.id, "Job paused via arr API");
            return Json(serde_json::json!({ "status": true }));
        }
        // SABnzbd's `mode=pause` takes no job id; a value that names no job
        // (e.g. a duration) must still pause the queue, not be ignored.
    }

    // No specific ID -- pause all. Like SABnzbd's `_api_pause`
    // (`plan_resume(0)`), this is an indefinite pause: pause_all cancels
    // any pending timed resume.
    qm.pause_all();
    tracing::info!("All jobs paused via arr API");

    Json(serde_json::json!({ "status": true }))
}

fn handle_resume(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let qm = &state.queue_manager;

    let target_id = [req.name.as_deref(), req.value.as_deref()]
        .into_iter()
        .flatten()
        .find(|id| !id.is_empty());

    if let Some(nzo_id) = target_id {
        return resume_one_job(state, nzo_id);
    }

    // Resume all
    qm.resume_all();
    tracing::info!("All jobs resumed via arr API");

    Json(serde_json::json!({ "status": true }))
}

fn handle_delete(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let qm = &state.queue_manager;

    let target_id = req.name.as_deref().or(req.value.as_deref()).unwrap_or("");

    if target_id.is_empty() {
        return Json(serde_json::json!({
            "status": false,
            "error": "No job ID provided"
        }));
    }

    let search_id = target_id.trim_prefix("SABnzbd_nzo_");

    // Try to remove from queue
    let jobs = qm.get_jobs();
    let mut found = false;
    for job in &jobs {
        if job_id_matches(&job.id, search_id) {
            let _ = qm.remove_job(&job.id);
            tracing::info!(id = %job.id, "Job removed from queue via arr API");
            found = true;
            break;
        }
    }

    // Also try history if not found in queue
    if !found {
        let entries = history_summaries(qm);
        for entry in &entries {
            if job_id_matches(&entry.id, search_id) {
                let _ = qm.history_remove(&entry.id);
                tracing::info!(id = %entry.id, "Entry removed from history via arr API");
                found = true;
                break;
            }
        }
    }

    Json(serde_json::json!({ "status": found }))
}

fn handle_retry(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let target_id = req.name.as_deref().or(req.value.as_deref()).unwrap_or("");
    if target_id.is_empty() {
        return Json(serde_json::json!({
            "status": false,
            "error": "No history job ID provided"
        }));
    }

    let search_id = target_id.trim_prefix("SABnzbd_nzo_");
    let qm = &state.queue_manager;
    let Some(entry) = history_summaries(qm)
        .into_iter()
        .find(|entry| job_id_matches(&entry.id, search_id))
        .and_then(|summary| qm.history_get_listed(&[summary.id]).ok()?.pop())
    else {
        return Json(serde_json::json!({ "status": false, "error": "History job not found" }));
    };

    // At most one retry of an entry is in flight: a repeat while it is still
    // queued or running returns the existing job's nzo_id (status true)
    // rather than enqueueing a duplicate.
    match retry_history_job(state, &entry, req.password.clone(), false) {
        Ok(nzo_id) => Json(serde_json::json!({ "status": true, "nzo_ids": [nzo_id] })),
        Err(error) => Json(serde_json::json!({ "status": false, "error": error })),
    }
}

/// SABnzbd `_api_retry_all`: retry every history entry that history reports
/// as retryable (`retry: true`). SABnzbd 5.0.4 answers with
/// `{"status": [nzo_id, ...]}`, one element per attempted entry and `null`
/// where that retry failed, so this does the same.
fn handle_retry_all(state: &AppState) -> Json<serde_json::Value> {
    let failed = HistoryFilter {
        status: Some(JobStatus::Failed),
        ..Default::default()
    };
    let entries = state
        .queue_manager
        .history_page(&failed, 0, usize::MAX)
        .map(|(entries, _)| entries)
        .unwrap_or_default();
    let nzo_ids: Vec<Option<String>> = entries
        .iter()
        .filter(|entry| entry.status == JobStatus::Failed && entry.nzb_data.is_some())
        .map(|entry| {
            retry_history_job(state, entry, None, true)
                .inspect_err(|error| {
                    tracing::warn!(history_id = %entry.id, %error, "retry_all: retry failed");
                })
                .ok()
        })
        .collect();
    Json(serde_json::json!({ "status": nzo_ids }))
}

/// Re-queue one history entry from its stored NZB, returning the new SAB
/// `nzo_id`. Shared by `mode=retry` and `mode=retry_all`. A repeat while the
/// earlier retry is still queued or running returns that job's nzo_id instead
/// of enqueueing a duplicate. When `remove_on_start` is true (`retry_all`),
/// the original history row is removed from the DB once started (without
/// deleting any retained `work_dir` adopted by the new retry job) so a
/// repeated `retry_all` does not enqueue duplicates.
fn retry_history_job(
    state: &AppState,
    entry: &HistoryEntry,
    password: Option<String>,
    remove_on_start: bool,
) -> Result<String, String> {
    match state
        .queue_manager
        .retry_history_entry_with_password(entry, password)
    {
        Ok(HistoryRetryOutcome::Started(job_id)) => {
            if remove_on_start && let Err(error) = state.queue_manager.history_remove_row(&entry.id)
            {
                tracing::warn!(
                    history_id = %entry.id,
                    %error,
                    "Failed to remove retried history entry"
                );
            }
            Ok(format!("SABnzbd_nzo_{}", sab_id_prefix(&job_id)))
        }
        Ok(HistoryRetryOutcome::InProgress(job_id)) => {
            Ok(format!("SABnzbd_nzo_{}", sab_id_prefix(&job_id)))
        }
        Ok(HistoryRetryOutcome::NoNzbData) => {
            Err("The original NZB data is unavailable for this history job".into())
        }
        Err(error) => Err(error.to_string()),
    }
}

fn handle_switch(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let target = req.value.as_deref().unwrap_or("");
    let destination = req.value2.as_deref().or(req.name.as_deref()).unwrap_or("");
    if destination.is_empty() {
        return Json(serde_json::json!({
            "status": false,
            "error": "Missing or invalid target queue position"
        }));
    }
    if target.is_empty() {
        return Json(serde_json::json!({ "status": false, "error": "No job ID" }));
    }

    // Queue slots report a truncated `SABnzbd_nzo_<12 chars>` id, so resolve
    // it to the full job id by prefix -- as every other per-job handler does
    // -- before handing it to `move_job`, which matches ids exactly.
    let qm = &state.queue_manager;
    let find_job = |requested: &str| {
        let search_id = requested.trim_prefix("SABnzbd_nzo_");
        qm.get_active_jobs()
            .into_iter()
            .find(|job| job_id_matches(&job.id, search_id))
    };
    let Some(mut job) = find_job(target) else {
        return Json(serde_json::json!({ "status": false, "error": "Job not found" }));
    };

    // `value2` is either a queue index or, as in SABnzbd's
    // `NzbQueue.switch`, another job's nzo_id: the job then takes that job's
    // place in the queue and adopts its priority.
    let position = match destination.parse::<usize>() {
        Ok(position) => position,
        Err(_) => {
            let Some(other) = find_job(destination) else {
                return Json(serde_json::json!({
                    "status": false,
                    "error": "Missing or invalid target queue position"
                }));
            };
            if other.priority != job.priority {
                if let Err(error) = qm.set_job_priority_without_reorder(&job.id, other.priority) {
                    return Json(
                        serde_json::json!({ "status": false, "error": error.to_string() }),
                    );
                }
                job.priority = other.priority;
            }
            match qm
                .get_active_jobs()
                .iter()
                .position(|queued| queued.id == other.id)
            {
                Some(position) => position,
                None => {
                    return Json(serde_json::json!({ "status": false, "error": "Job not found" }));
                }
            }
        }
    };

    match qm.move_job(&job.id, position) {
        Ok(()) => {
            let new_position = qm
                .get_active_jobs()
                .iter()
                .position(|queued| queued.id == job.id)
                .unwrap_or(position);
            // SABnzbd answers `switch` with `{"result": {position, priority}}`;
            // keep `status` for existing callers of this compat layer.
            Json(serde_json::json!({
                "status": true,
                "result": {
                    "position": new_position,
                    "priority": sab_priority_code(job.priority),
                }
            }))
        }
        Err(error) => Json(serde_json::json!({ "status": false, "error": error.to_string() })),
    }
}

fn handle_priority(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let target = req.value.as_deref().unwrap_or("");
    let priority = req.value2.as_deref().or(req.name.as_deref()).unwrap_or("");
    if target.is_empty() || priority.is_empty() {
        return Json(serde_json::json!({
            "status": false,
            "error": "Missing job ID or priority"
        }));
    }

    let search_id = target.trim_prefix("SABnzbd_nzo_");
    let qm = &state.queue_manager;
    let Some(job) = qm
        .get_jobs()
        .into_iter()
        .find(|job| job_id_matches(&job.id, search_id))
    else {
        return Json(serde_json::json!({ "status": false, "error": "Job not found" }));
    };
    let result = if sab_priority_is_paused(priority) {
        qm.pause_job(&job.id)
    } else {
        qm.set_job_priority_resuming_paused(&job.id, sab_priority_to_priority(priority))
    };
    match result {
        Ok(()) => Json(serde_json::json!({ "status": true })),
        Err(error) => Json(serde_json::json!({ "status": false, "error": error.to_string() })),
    }
}

/// SABnzbd's `get_cats` reports the default category as the literal
/// sentinel `"*"`, not a display name -- verified against
/// `sabnzbd/sabnzbd@5.1.x`, `sabnzbd/api.py::list_cats(default=False)`.
/// RustNZB's own category model still names that category "Default"
/// internally, so translate at the API boundary in both directions.
const SAB_DEFAULT_CATEGORY_SENTINEL: &str = "*";

fn handle_get_cats(state: &AppState) -> Json<serde_json::Value> {
    let config = state.config();
    let mut cats: Vec<String> = config
        .categories
        .iter()
        .map(|c| {
            if c.name.eq_ignore_ascii_case("Default") {
                SAB_DEFAULT_CATEGORY_SENTINEL.to_string()
            } else {
                c.name.clone()
            }
        })
        .collect();
    if !cats.iter().any(|c| c == SAB_DEFAULT_CATEGORY_SENTINEL) {
        cats.insert(0, SAB_DEFAULT_CATEGORY_SENTINEL.into());
    }
    Json(serde_json::json!({ "categories": cats }))
}

/// Translate RustNZB's internal category name into the one SABnzbd reports
/// in queue/history slots, mapping the default category to `"*"`.
fn sab_category_label(category: &str) -> String {
    if category.eq_ignore_ascii_case("Default") {
        SAB_DEFAULT_CATEGORY_SENTINEL.to_string()
    } else {
        category.to_string()
    }
}

/// Resolve the `cat` of an `addfile`/`addurl` request to a configured
/// category. SABnzbd matches category names case-insensitively and falls
/// back to the default category for an unknown one, instead of storing the
/// client's string verbatim.
fn sab_add_category(state: &AppState, cat: &str) -> String {
    let config = state.config();
    let requested = sab_resolve_category(cat);
    config
        .categories
        .iter()
        .find(|category| category.name.eq_ignore_ascii_case(requested))
        .or_else(|| {
            config
                .categories
                .iter()
                .find(|category| category.name.eq_ignore_ascii_case("Default"))
        })
        .or_else(|| config.categories.first())
        .map_or_else(|| "Default".to_string(), |category| category.name.clone())
}

/// Translate a client-supplied category into RustNZB's internal name,
/// resolving SABnzbd's `"*"` default-category sentinel.
fn sab_resolve_category(cat: &str) -> &str {
    if cat == SAB_DEFAULT_CATEGORY_SENTINEL {
        "Default"
    } else {
        cat
    }
}

/// `value` may be a comma-separated list of nzo_ids, matching SABnzbd's
/// `_api_change_cat` (`nzo_ids = clean_comma_separated_list(kwargs.get("value"))`).
fn handle_change_cat(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let job_ids = req.value.as_deref().unwrap_or("");
    let new_cat = req.value2.as_deref().unwrap_or("");

    if job_ids.is_empty() || new_cat.is_empty() {
        return Json(serde_json::json!({
            "status": false,
            "error": "Missing value (job id) or value2 (category)"
        }));
    }

    let qm = &state.queue_manager;
    let resolved_cat = sab_resolve_category(new_cat);
    let mut changed = false;
    for raw_id in job_ids
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        let search_id = raw_id.trim_prefix("SABnzbd_nzo_");
        if qm.change_job_category(search_id, resolved_cat).is_ok() {
            changed = true;
        }
    }

    Json(serde_json::json!({ "status": changed }))
}

fn handle_rename(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let job_id = req.value.as_deref().unwrap_or("");
    let new_name = req.value2.as_deref().or(req.name.as_deref()).unwrap_or("");

    if job_id.is_empty() || new_name.is_empty() {
        return Json(serde_json::json!({
            "status": false,
            "error": "Missing value (job id) or value2/name (new name)"
        }));
    }

    let search_id = job_id.trim_prefix("SABnzbd_nzo_");

    let qm = &state.queue_manager;
    match qm.rename_job(search_id, new_name) {
        Ok(()) => Json(serde_json::json!({ "status": true })),
        Err(e) => Json(serde_json::json!({
            "status": false,
            "error": format!("{e}")
        })),
    }
}

/// SABnzbd's PAUSED_PRIORITY (`-2`). It is not a queue priority: adding or
/// re-prioritising a job with it pauses the job and leaves the job's
/// priority unchanged (`sabnzbd/nzbstuff.py::NzbObject.set_priority`).
fn sab_priority_is_paused(s: &str) -> bool {
    s.trim() == "-2"
}

/// Apply an `addfile`/`addurl` `priority` parameter to a freshly parsed job.
fn apply_sab_add_priority(job: &mut NzbJob, priority: &str) {
    if sab_priority_is_paused(priority) {
        job.status = JobStatus::Paused;
    } else {
        job.priority = sab_priority_to_priority(priority);
    }
}

/// Handle `mode=config`. With a `name`, this is SABnzbd's setter table
/// (`sabnzbd/api.py::_api_config_table`); without one it keeps returning
/// the configuration, as `mode=config` always has here.
fn handle_config(state: &AppState, req: &SabApiRequest) -> Json<serde_json::Value> {
    let value = req.value.as_deref().unwrap_or("").trim();
    match req.name.as_deref().unwrap_or("") {
        "" => handle_get_config(state),
        "speedlimit" => handle_config_speedlimit(state, value),
        "set_pause" => {
            // SABnzbd `plan_resume(minutes)`: a positive value pauses and
            // schedules a resume, 0 cancels the timed pause and resumes.
            let qm = &state.queue_manager;
            match value.parse::<u64>().unwrap_or(0) {
                0 => qm.resume_all(),
                minutes => qm.pause_for(minutes.saturating_mul(60)),
            }
            Json(serde_json::json!({ "status": true }))
        }
        _ => Json(serde_json::json!({ "status": false, "error": "not implemented" })),
    }
}

/// `mode=config&name=speedlimit&value=...`, following SABnzbd's
/// `Downloader.limit_speed`: a value ending in `%`, or a bare number from 1
/// to 100, is a percentage of the maximum bandwidth; anything else is an
/// absolute bytes/sec value with an optional K/M/G/T (1024-based) suffix.
/// An empty value or 0 removes the limit, as does exactly 100%.
fn handle_config_speedlimit(state: &AppState, value: &str) -> Json<serde_json::Value> {
    let qm = &state.queue_manager;
    let (number, explicit_percent) = match value.strip_suffix('%') {
        Some(number) => (number.trim(), true),
        None => (value, false),
    };
    let amount = if number.is_empty() {
        Some(0.0)
    } else {
        parse_sab_units(number)
    };
    let Some(amount) = amount else {
        return Json(serde_json::json!({
            "status": false,
            "error": format!("Invalid speed limit: {value}")
        }));
    };

    if explicit_percent || (amount > 0.0 && amount < 101.0) {
        // A percentage of the maximum bandwidth. RustNZB has no maximum
        // bandwidth setting, so only "no limit" (0% / 100%) can be applied.
        if amount == 0.0 || amount == 100.0 {
            qm.set_speed_limit(0);
            return Json(serde_json::json!({ "status": true }));
        }
        return Json(serde_json::json!({
            "status": false,
            "error": "A percentage speed limit requires a maximum bandwidth, which RustNZB \
                      does not have; use an absolute value such as 2M"
        }));
    }

    // The bandwidth limiter stores the limit as a u32.
    qm.set_speed_limit(amount.min(u32::MAX as f64) as u64);
    Json(serde_json::json!({ "status": true }))
}

/// Parse a SABnzbd `from_units` value: a number with an optional
/// K/M/G/T suffix (powers of 1024).
fn parse_sab_units(value: &str) -> Option<f64> {
    let value = value.trim();
    let (number, multiplier) = match value.chars().last()?.to_ascii_uppercase() {
        'K' => (&value[..value.len() - 1], 1024.0),
        'M' => (&value[..value.len() - 1], 1024.0 * 1024.0),
        'G' => (&value[..value.len() - 1], 1024.0 * 1024.0 * 1024.0),
        'T' => (&value[..value.len() - 1], 1024.0 * 1024.0 * 1024.0 * 1024.0),
        _ => (value, 1.0),
    };
    number
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|amount| amount.is_finite() && *amount >= 0.0)
        .map(|amount| amount * multiplier)
}

/// Map SABnzbd's `pp` add parameter onto RustNZB's post-processing level.
/// SABnzbd's scale is cumulative (0=download only, 1=+repair,
/// 2=+repair/unpack, 3=+repair/unpack/delete); RustNZB's is 0=none,
/// 1=repair, 2=unpack only, 3=repair+unpack, with source cleanup governed
/// separately. So SABnzbd 2 and 3 both map to 3. Anything else (absent,
/// `-1`/default, out of range) leaves the category's setting in force.
fn sab_pp_override(pp: Option<&str>) -> Option<u8> {
    match pp?.trim().parse::<i32>().ok()? {
        0 => Some(0),
        1 => Some(1),
        2 | 3 => Some(3),
        _ => None,
    }
}

/// The archive-deletion flag for SABnzbd's `pp`: 2 (+repair/unpack) keeps
/// the archives, 3 (+delete) removes them. Other values leave the default.
fn sab_pp_delete_archives(pp: Option<&str>) -> Option<bool> {
    match pp?.trim().parse::<i32>().ok()? {
        2 => Some(false),
        3 => Some(true),
        _ => None,
    }
}

/// The SABnzbd-scale level reported for a RustNZB level: an unpacking job
/// that keeps its archives (`delete_archives == Some(false)`) is SABnzbd's 2
/// (+repair/unpack without +delete), while unpacking jobs that delete
/// archives (including native level-2 jobs with `delete_archives == None`)
/// report SABnzbd's 3 (+delete).
fn sab_reported_level(level: u8, delete_archives: Option<bool>) -> u8 {
    match level {
        0 => 0,
        1 => 1,
        _ if delete_archives == Some(false) => 2,
        _ => 3,
    }
}

/// Convert arr-protocol priority string to our Priority enum.
fn sab_priority_to_priority(s: &str) -> Priority {
    match s.trim() {
        "-1" => Priority::Low,
        "0" | "-100" => Priority::Normal,
        "1" => Priority::High,
        // SABnzbd's Force (2) and Repair (3) priorities both mean "jump the
        // queue"; RustNZB has no separate Repair concept, so both map to
        // our highest priority.
        "2" | "3" => Priority::Force,
        _ => Priority::Normal,
    }
}

// ---------------------------------------------------------------------------
// Arr-compatible response types
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct SabQueueSlot {
    index: usize,
    nzo_id: String,
    unpackopts: String,
    script: String,
    filename: String,
    labels: Vec<String>,
    password: String,
    cat: String,
    status: String,
    priority: String,
    mb: String,
    mbleft: String,
    percentage: String,
    mbmissing: String,
    direct_unpack: Option<String>,
    timeleft: String,
    avg_age: String,
    size: String,
    sizeleft: String,
    time_added: i64,
}

impl SabQueueSlot {
    fn from_job(
        job: &NzbJob,
        index: usize,
        globally_paused: bool,
        running_bytes: u64,
        speed_bps: u64,
        pp_level: u8,
    ) -> Self {
        let size = queue_size_bytes(job);
        let mb = size as f64 / 1_048_576.0;
        let mbleft = remaining_bytes(job) as f64 / 1_048_576.0;
        let pct = if size > 0 {
            (job.downloaded_bytes as f64 / size as f64 * 100.0).min(100.0) as u32
        } else {
            0
        };
        let paused = globally_paused || job.status == JobStatus::Paused;

        Self {
            index,
            nzo_id: queue_nzo_id(job),
            unpackopts: sab_unpackopts(sab_reported_level(pp_level, job.delete_archives)).into(),
            script: "None".into(),
            filename: job.name.clone(),
            labels: Vec::new(),
            password: job.password.clone().unwrap_or_default(),
            cat: if job.category.is_empty() {
                "None".into()
            } else {
                sab_category_label(&job.category)
            },
            // RustNZB marks queued jobs Paused when the global gate is
            // applied. SABnzbd preserves their queue-facing `Queued` state
            // while reporting the gate through the envelope's `paused` key.
            status: if globally_paused && job.status == JobStatus::Paused {
                "Queued"
            } else {
                sab_queue_status(job.status)
            }
            .into(),
            priority: sab_priority_name(job.priority).into(),
            mb: format!("{mb:.2}"),
            mbleft: format!("{mbleft:.2}"),
            percentage: format!("{pct}"),
            mbmissing: "0.00".into(),
            direct_unpack: None,
            timeleft: if paused {
                "0:00:00".into()
            } else {
                format_timeleft(running_bytes, speed_bps)
            },
            avg_age: "-".into(),
            size: format_size_human(size),
            sizeleft: format_size_human(remaining_bytes(job)),
            time_added: job.added_at.timestamp(),
        }
    }
}

fn queue_nzo_id(job: &NzbJob) -> String {
    format!("SABnzbd_nzo_{}", sab_id_prefix(&job.id))
}

/// The job's size as the queue reports it: PAR2 recovery volumes held by
/// `par2.defer_volumes` are left out until released, as SABnzbd does.
fn queue_size_bytes(job: &NzbJob) -> u64 {
    job.total_bytes.saturating_sub(job.held_par2_bytes)
}

fn remaining_bytes(job: &NzbJob) -> u64 {
    queue_size_bytes(job).saturating_sub(job.downloaded_bytes)
}

fn sab_priority_name(priority: Priority) -> &'static str {
    match priority {
        Priority::Force => "Force",
        Priority::High => "High",
        Priority::Normal => "Normal",
        Priority::Low => "Low",
    }
}

/// Map internal lifecycle states to the status vocabulary accepted by the
/// SABnzbd clients in Sonarr and Radarr. In particular, `PostProcessing` is an
/// internal rustnzb state; SABnzbd reports custom post-processing as `Running`.
fn sab_queue_status(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Queued => "Queued",
        JobStatus::Downloading => "Downloading",
        JobStatus::Paused => "Paused",
        JobStatus::Verifying => "Verifying",
        JobStatus::Repairing => "Repairing",
        JobStatus::Extracting => "Extracting",
        JobStatus::PostProcessing => "Running",
        JobStatus::Completed => "Completed",
        JobStatus::Failed => "Failed",
    }
}

/// SABnzbd's queue `unpackopts` for an effective post-processing level: the
/// level as a string, on the scale `pp` is accepted on (see
/// [`sab_pp_override`]) and history reports (see [`sab_pp_label`]), so a job
/// re-added with its reported `unpackopts` keeps its level. Out-of-range
/// levels fall back to the default, 3.
fn sab_unpackopts(level: u8) -> &'static str {
    match level {
        0 => "0",
        1 => "1",
        2 => "2",
        _ => "3",
    }
}

/// SABnzbd's history `pp` label for an effective post-processing level
/// (`sabnzbd/constants.py::PP_LOOKUP`); unknown levels map to `"X"` as there.
fn sab_pp_label(level: u8) -> &'static str {
    match level {
        0 => "",
        1 => "R",
        2 => "U",
        3 => "D",
        _ => "X",
    }
}

#[derive(Serialize)]
struct SabHistorySlot {
    completed: i64,
    name: String,
    nzb_name: String,
    category: String,
    pp: String,
    script: String,
    report: String,
    url: String,
    status: String,
    nzo_id: String,
    storage: String,
    path: String,
    script_line: String,
    download_time: u64,
    postproc_time: u64,
    stage_log: Vec<SabStageLog>,
    downloaded: u64,
    completeness: Option<u8>,
    fail_message: String,
    url_info: String,
    bytes: u64,
    meta: Option<String>,
    series: String,
    duplicate_key: String,
    md5sum: String,
    password: String,
    action_line: String,
    size: String,
    loaded: bool,
    retry: bool,
    archive: bool,
    time_added: i64,
    #[serde(skip)]
    postprocessing: bool,
}

#[derive(Serialize)]
struct SabStageLog {
    name: String,
    actions: Vec<String>,
}

impl SabHistorySlot {
    fn from_entry(entry: &HistoryEntry) -> Self {
        let mut stage_log: Vec<SabStageLog> = entry
            .stages
            .iter()
            .map(|s| SabStageLog {
                name: s.name.clone(),
                actions: vec![s.message.clone().unwrap_or_default()],
            })
            .collect();
        if let (Some(fetched), Some(available)) =
            (entry.par2_volumes_fetched, entry.par2_volumes_available)
        {
            let action = format!("PAR2 recovery volumes fetched: {fetched} of {available}");
            match stage_log.iter_mut().find(|stage| stage.name == "Download") {
                Some(stage) => stage.actions.push(action),
                None => stage_log.insert(
                    0,
                    SabStageLog {
                        name: "Download".into(),
                        actions: vec![action],
                    },
                ),
            }
        }

        let storage = entry.output_dir.to_string_lossy().to_string();
        let bytes = entry.downloaded_bytes;
        Self {
            completed: entry.completed_at.timestamp(),
            name: entry.name.clone(),
            nzb_name: format!("{}.nzb", entry.name),
            category: sab_category_label(&entry.category),
            // Rows written before the level was recorded keep reporting "D".
            pp: entry
                .post_processing
                .map_or("D", |level| {
                    sab_pp_label(sab_reported_level(level, entry.delete_archives))
                })
                .into(),
            script: String::new(),
            report: String::new(),
            url: String::new(),
            status: match entry.status {
                JobStatus::Completed => "Completed".into(),
                JobStatus::Failed => "Failed".into(),
                _ => entry.status.to_string(),
            },
            nzo_id: sab_nzo_id(&entry.id),
            storage: storage.clone(),
            path: storage,
            script_line: String::new(),
            download_time: entry
                .download_time_secs
                .unwrap_or_else(|| {
                    (entry.completed_at - entry.added_at).num_seconds().max(0) as f64
                })
                .round()
                .max(0.0) as u64,
            postproc_time: entry
                .stages
                .iter()
                .map(|stage| stage.duration_secs.max(0.0))
                .sum::<f64>()
                .round() as u64,
            stage_log,
            downloaded: bytes,
            completeness: None,
            fail_message: entry.error_message.clone().unwrap_or_default(),
            url_info: String::new(),
            bytes,
            meta: None,
            series: String::new(),
            duplicate_key: String::new(),
            md5sum: "00000000000000000000000000000000".into(),
            password: String::new(),
            action_line: String::new(),
            size: format_size_human(bytes),
            loaded: false,
            retry: entry.status == JobStatus::Failed && entry.nzb_data.is_some(),
            archive: false,
            time_added: entry.added_at.timestamp(),
            postprocessing: false,
        }
    }

    fn from_postprocessing(job: &NzbJob, pp_level: u8) -> Self {
        let path = job.work_dir.to_string_lossy().to_string();
        Self {
            completed: job
                .completed_at
                .unwrap_or_else(chrono::Utc::now)
                .timestamp(),
            name: job.name.clone(),
            nzb_name: format!("{}.nzb", job.name),
            category: sab_category_label(&job.category),
            pp: sab_pp_label(sab_reported_level(pp_level, job.delete_archives)).into(),
            script: String::new(),
            report: String::new(),
            url: String::new(),
            status: sab_queue_status(job.status).into(),
            nzo_id: sab_nzo_id(&job.id),
            storage: String::new(),
            path,
            script_line: String::new(),
            download_time: 0,
            postproc_time: 0,
            stage_log: Vec::new(),
            downloaded: job.downloaded_bytes,
            completeness: None,
            fail_message: job.error_message.clone().unwrap_or_default(),
            url_info: String::new(),
            bytes: job.downloaded_bytes,
            meta: None,
            series: String::new(),
            duplicate_key: String::new(),
            md5sum: "00000000000000000000000000000000".into(),
            password: job.password.clone().unwrap_or_default(),
            action_line: job.status.to_string(),
            size: format_size_human(job.downloaded_bytes),
            loaded: true,
            retry: false,
            archive: false,
            time_added: job.added_at.timestamp(),
            postprocessing: true,
        }
    }
}

fn sab_nzo_id(id: &str) -> String {
    if id.starts_with("SABnzbd_nzo_") {
        id.to_string()
    } else {
        format!("SABnzbd_nzo_{}", sab_id_prefix(id))
    }
}

/// The first 12 bytes of an id, without splitting a multibyte character.
fn sab_id_prefix(id: &str) -> &str {
    let mut end = 12.min(id.len());
    while !id.is_char_boundary(end) {
        end -= 1;
    }
    &id[..end]
}

/// Format bytes to human-readable size string.
fn format_size_human(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".into();
    }
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut i = 0;
    while val >= 1024.0 && i < units.len() - 1 {
        val /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{val:.0} {}", units[i])
    } else {
        format!("{val:.1} {}", units[i])
    }
}

/// Format speed as a human-readable string.
fn format_speed(bps: u64) -> String {
    if bps >= 1_073_741_824 {
        format!("{:.1} GB/s", bps as f64 / 1_073_741_824.0)
    } else if bps >= 1_048_576 {
        format!("{:.1} MB/s", bps as f64 / 1_048_576.0)
    } else if bps >= 1024 {
        format!("{:.1} KB/s", bps as f64 / 1024.0)
    } else {
        format!("{bps} B/s")
    }
}

fn format_timeleft(bytes_left: u64, speed_bps: u64) -> String {
    if bytes_left == 0 || speed_bps == 0 {
        return "0:00:00".into();
    }

    let seconds = bytes_left / speed_bps;
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    format!("{hours}:{minutes:02}:{seconds:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_refusal_matches_sabnzbd_so_arrs_blocklist_it() {
        // WI-2165: `status: false` made Sonarr retry forever; an empty
        // `nzo_ids` with `status: true` is a rejected release it blocklists.
        let response = sab_duplicate_refusal();
        assert_eq!(response["status"], serde_json::json!(true));
        assert_eq!(response["nzo_ids"], serde_json::json!([]));
        assert!(response.get("error").is_none());
    }
    use std::path::Path;

    use arc_swap::ArcSwap;
    use chrono::TimeZone;

    use tracing_subscriber::layer::SubscriberExt;

    use crate::auth::{CredentialStore, TokenStore};
    use crate::log_buffer::{LogBuffer, LogBufferLayer};
    use crate::nzb_core::config::{AppConfig, CategoryConfig};
    use crate::nzb_core::db::Database;
    use crate::queue_manager::QueueManager;

    mod sab_contract {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/sab_contract.rs"
        ));
    }

    const VERSION_GOLDEN: &str = include_str!("../tests/fixtures/sabnzbd-5.0.4/version.json");
    const QUEUE_GOLDEN: &str = include_str!("../tests/fixtures/sabnzbd-5.0.4/queue.json");
    const HISTORY_GOLDEN: &str = include_str!("../tests/fixtures/sabnzbd-5.0.4/history.json");
    const FULLSTATUS_GOLDEN: &str = include_str!("../tests/fixtures/sabnzbd-5.0.4/fullstatus.json");
    const SERVER_STATS_GOLDEN: &str =
        include_str!("../tests/fixtures/sabnzbd-5.0.4/server_stats.json");

    #[test]
    fn clean_nzb_name_does_not_panic_on_non_ascii() {
        // The last four bytes of each fall inside the final multibyte
        // character, so a byte slice at `len - 4` panics.
        for name in ["Amélie", "Pokémon", "Amélie.nzb", "Pokémon.nzb"] {
            let cleaned = clean_nzb_name(name);
            assert!(cleaned.is_some(), "{name}");
            assert!(
                !cleaned.unwrap().to_ascii_lowercase().ends_with(".nzb"),
                "{name}"
            );
        }
        assert_eq!(clean_nzb_name("Show.nzb").as_deref(), Some("Show"));
    }

    struct TestState {
        state: AppState,
        _tempdir: tempfile::TempDir,
    }

    fn make_state() -> TestState {
        test_state()
    }

    fn test_state() -> TestState {
        let tempdir = tempfile::tempdir().expect("create SAB conformance tempdir");
        let mut config = AppConfig::default();
        config.general.api_key = Some("contract-api-key".into());
        config.general.data_dir = tempdir.path().join("data");
        config.general.incomplete_dir = tempdir.path().join("incomplete");
        config.general.complete_dir = tempdir.path().join("complete");
        config.general.cache_size = 512 * 1024 * 1024;
        config.general.speed_limit_bps = 8 * 1024 * 1024;

        let log_buffer = LogBuffer::default();
        let queue_manager = QueueManager::new(
            Vec::new(),
            Database::open_memory().expect("open in-memory conformance database"),
            config.general.incomplete_dir.clone(),
            config.general.complete_dir.clone(),
            log_buffer.clone(),
            1,
            Vec::new(),
            0,
            config.general.speed_limit_bps,
            false,
            5,
            false,
            false,
            100.0,
            30,
        );
        let config_path = tempdir.path().join("sab-conformance.toml");
        let state = AppState::new(
            Arc::new(ArcSwap::from_pointee(config)),
            config_path,
            queue_manager,
            log_buffer,
            Arc::new(TokenStore::new()),
            Arc::new(CredentialStore::new(tempdir.path().to_path_buf())),
        );

        TestState {
            state,
            _tempdir: tempdir,
        }
    }

    fn queue_job(id: &str, name: &str, category: &str, status: JobStatus) -> NzbJob {
        NzbJob {
            slice_map: None,
            held_par2_bytes: 0,
            id: id.into(),
            name: name.into(),
            category: category.into(),
            status,
            priority: Priority::Normal,
            total_bytes: 10 * 1_048_576,
            downloaded_bytes: 2 * 1_048_576,
            file_count: 2,
            files_completed: 0,
            article_count: 10,
            articles_downloaded: 2,
            articles_failed: 0,
            added_at: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            completed_at: None,
            work_dir: "/downloads/incomplete".into(),
            output_dir: "/downloads/complete".into(),
            password: Some("secret".into()),
            error_message: None,
            speed_bps: 0,
            pp_override: None,
            delete_archives: None,
            server_stats: Vec::new(),
            files: Vec::new(),
        }
    }

    fn history_entry(
        id: &str,
        name: &str,
        category: &str,
        status: JobStatus,
        seconds_ago: i64,
    ) -> HistoryEntry {
        let completed_at = chrono::Utc::now() - chrono::Duration::seconds(seconds_ago);
        HistoryEntry {
            client_removal: None,
            id: id.into(),
            name: name.into(),
            category: category.into(),
            status,
            total_bytes: 10_000,
            downloaded_bytes: 9_000,
            added_at: completed_at - chrono::Duration::seconds(20),
            completed_at,
            download_time_secs: Some(12.4),
            output_dir: format!("/downloads/{name}").into(),
            stages: vec![StageResult {
                name: "Unpack".into(),
                status: StageStatus::Success,
                message: Some("Unpacked".into()),
                duration_secs: 3.6,
            }],
            error_message: (status == JobStatus::Failed).then(|| "broken archive".into()),
            failure_code: (status == JobStatus::Failed).then_some(JobFailureCode::ArchiveInvalid),
            post_processing: None,
            delete_archives: None,
            server_stats: Vec::new(),
            nzb_data: (status == JobStatus::Failed).then(Vec::new),
            retry_data: None,
            par2_volumes_fetched: None,
            par2_volumes_available: None,
        }
    }

    fn postprocessing_job() -> NzbJob {
        let now = chrono::Utc::now();
        NzbJob {
            slice_map: None,
            held_par2_bytes: 0,
            id: "postprocessing-job".into(),
            name: "Still Unpacking".into(),
            category: "tv".into(),
            status: JobStatus::PostProcessing,
            priority: Priority::Normal,
            total_bytes: 20_000,
            downloaded_bytes: 20_000,
            file_count: 1,
            files_completed: 1,
            article_count: 2,
            articles_downloaded: 2,
            articles_failed: 0,
            added_at: now - chrono::Duration::minutes(1),
            completed_at: Some(now),
            work_dir: "/downloads/incomplete/postprocessing-job".into(),
            output_dir: "/downloads/complete/Still Unpacking".into(),
            password: None,
            error_message: None,
            speed_bps: 0,
            pp_override: None,
            delete_archives: None,
            server_stats: Vec::new(),
            files: Vec::new(),
        }
    }

    #[test]
    fn queue_statuses_use_sabnzbd_vocabulary() {
        let cases = [
            (JobStatus::Queued, "Queued"),
            (JobStatus::Downloading, "Downloading"),
            (JobStatus::Paused, "Paused"),
            (JobStatus::Verifying, "Verifying"),
            (JobStatus::Repairing, "Repairing"),
            (JobStatus::Extracting, "Extracting"),
            (JobStatus::PostProcessing, "Running"),
            (JobStatus::Completed, "Completed"),
            (JobStatus::Failed, "Failed"),
        ];

        for (status, expected) in cases {
            assert_eq!(sab_queue_status(status), expected);
        }
    }

    fn queue_sizes(job: &NzbJob) -> (serde_json::Value, serde_json::Value) {
        let response = build_queue_response(
            std::slice::from_ref(job),
            false,
            1_048_576,
            0,
            &SabApiRequest::default(),
            |_| 3,
        );
        let queue = &response["queue"];
        let slot = &queue["slots"][0];
        assert_eq!(queue["mb"], slot["mb"]);
        assert_eq!(queue["mbleft"], slot["mbleft"]);
        (slot["mb"].clone(), slot["mbleft"].clone())
    }

    #[test]
    fn held_par2_volumes_stay_out_of_queue_size_until_released() {
        // 10 MiB in the NZB, 3 MiB of it recovery volumes held back.
        let mut job = queue_job("held-par2", "Held", "tv", JobStatus::Downloading);
        job.held_par2_bytes = 3 * 1_048_576;
        assert_eq!(queue_sizes(&job), ("7.00".into(), "5.00".into()));

        // Releasing a 2 MiB volume grows the size by that volume.
        job.held_par2_bytes = 1_048_576;
        assert_eq!(queue_sizes(&job), ("9.00".into(), "7.00".into()));

        job.held_par2_bytes = 0;
        assert_eq!(queue_sizes(&job), ("10.00".into(), "8.00".into()));
    }

    #[test]
    fn history_stage_log_reports_par2_volumes_fetched_of_available() {
        let mut entry = history_entry("vols", "Vols", "tv", JobStatus::Completed, 5);
        entry.par2_volumes_fetched = Some(2);
        entry.par2_volumes_available = Some(5);
        let slot = serde_json::to_value(SabHistorySlot::from_entry(&entry)).unwrap();
        let download = slot["stage_log"]
            .as_array()
            .unwrap()
            .iter()
            .find(|stage| stage["name"] == "Download")
            .expect("Download stage");
        assert_eq!(
            download["actions"],
            serde_json::json!(["PAR2 recovery volumes fetched: 2 of 5"])
        );

        entry.par2_volumes_fetched = None;
        entry.par2_volumes_available = None;
        let slot = serde_json::to_value(SabHistorySlot::from_entry(&entry)).unwrap();
        assert!(
            slot["stage_log"]
                .as_array()
                .unwrap()
                .iter()
                .all(|stage| stage["name"] != "Download")
        );
    }

    #[test]
    fn queue_envelope_and_slot_fields_match_sab_types() {
        let jobs = vec![queue_job(
            "1234567890abcdef",
            "Example.Show",
            "tv",
            JobStatus::Downloading,
        )];
        let response = build_queue_response(
            &jobs,
            false,
            1_048_576,
            2_097_152,
            &SabApiRequest::default(),
            |_| 3,
        );
        let queue = &response["queue"];
        let slot = &queue["slots"][0];

        assert_eq!(queue["status"], "Downloading");
        assert_eq!(queue["noofslots_total"], 1);
        assert_eq!(queue["noofslots"], 1);
        assert_eq!(queue["timeleft"], "0:00:08");
        assert_eq!(queue["speedlimit_abs"], "2097152");
        assert!(queue["paused"].is_boolean());
        assert!(queue["slots"].is_array());

        assert_eq!(slot["index"], 0);
        assert_eq!(slot["nzo_id"], "SABnzbd_nzo_1234567890ab");
        assert!(slot["unpackopts"].is_string());
        assert_eq!(slot["script"], "None");
        assert_eq!(slot["labels"], serde_json::json!([]));
        assert_eq!(slot["password"], "secret");
        assert_eq!(slot["mbmissing"], "0.00");
        assert!(slot["direct_unpack"].is_null());
        assert_eq!(slot["time_added"], 1_700_000_000_i64);
    }

    #[test]
    fn queue_status_is_idle_when_unpaused_and_nothing_downloads() {
        let response = build_queue_response(
            &[queue_job("idle", "Idle job", "tv", JobStatus::Queued)],
            false,
            0,
            0,
            &SabApiRequest::default(),
            |_| 3,
        );
        assert_eq!(response["queue"]["status"], "Idle");
        assert_eq!(response["queue"]["timeleft"], "0:00:00");
    }

    /// The instantaneous speed sample is routinely 0 between bursts of an
    /// active download; the queue status must not flap to Idle then.
    #[test]
    fn queue_status_stays_downloading_at_zero_instantaneous_speed() {
        let response = build_queue_response(
            &[queue_job(
                "active",
                "Active job",
                "tv",
                JobStatus::Downloading,
            )],
            false,
            0,
            0,
            &SabApiRequest::default(),
            |_| 3,
        );
        assert_eq!(response["queue"]["status"], "Downloading");

        let paused = build_queue_response(
            &[queue_job(
                "active",
                "Active job",
                "tv",
                JobStatus::Downloading,
            )],
            true,
            0,
            0,
            &SabApiRequest::default(),
            |_| 3,
        );
        assert_eq!(paused["queue"]["status"], "Paused");
    }

    #[test]
    fn empty_and_paused_queues_have_sab_statuses() {
        let empty = build_queue_response(&[], false, 0, 0, &SabApiRequest::default(), |_| 3);
        assert_eq!(empty["queue"]["status"], "Idle");
        assert_eq!(empty["queue"]["slots"], serde_json::json!([]));
        assert_eq!(empty["queue"]["noofslots_total"], 0);

        let paused = build_queue_response(
            &[queue_job("paused", "Paused job", "tv", JobStatus::Paused)],
            true,
            1_048_576,
            0,
            &SabApiRequest::default(),
            |_| 3,
        );
        assert_eq!(paused["queue"]["status"], "Paused");
        assert_eq!(paused["queue"]["slots"][0]["timeleft"], "0:00:00");
    }

    #[test]
    fn sab_pause_int_is_minutes_and_seconds() {
        for (remaining, expected) in [
            (None, "0"),
            (Some(-1), "0:00"),
            (Some(0), "0:00"),
            (Some(5), "0:05"),
            (Some(600), "10:00"),
            (Some(3661), "61:01"),
        ] {
            assert_eq!(sab_pause_int(remaining), expected, "{remaining:?}");
        }
    }

    /// The queue must report the live speed limit and the time left of
    /// a timed pause, as fullstatus already does.
    #[tokio::test]
    async fn queue_reports_speed_limit_and_timed_pause_remaining() {
        let test_state = test_state();
        let qm = &test_state.state.queue_manager;
        qm.set_speed_limit(2 * 1024 * 1024);
        qm.pause_for(600);

        let queue = dispatch_mode(&test_state.state, "queue", &SabApiRequest::default()).0;
        let fullstatus =
            dispatch_mode(&test_state.state, "fullstatus", &SabApiRequest::default()).0;
        assert_eq!(queue["queue"]["speedlimit_abs"], "2097152");
        assert_eq!(
            queue["queue"]["speedlimit"],
            fullstatus["status"]["speedlimit"]
        );
        assert_ne!(queue["queue"]["speedlimit"], "0");
        for pause_int in [
            &queue["queue"]["pause_int"],
            &fullstatus["status"]["pause_int"],
        ] {
            let (minutes, seconds) = pause_int
                .as_str()
                .and_then(|value| value.split_once(':'))
                .unwrap_or_else(|| panic!("pause_int is not M:SS: {pause_int}"));
            assert_eq!(seconds.len(), 2, "pause_int={pause_int}");
            let remaining = minutes.parse::<u64>().unwrap() * 60 + seconds.parse::<u64>().unwrap();
            assert!((590..=600).contains(&remaining), "pause_int={pause_int}");
        }

        qm.resume_all();
        qm.set_speed_limit(0);
        let queue = dispatch_mode(&test_state.state, "queue", &SabApiRequest::default()).0;
        assert_eq!(queue["queue"]["pause_int"], "0");
        assert_eq!(queue["queue"]["speedlimit"], "0");
        let fullstatus =
            dispatch_mode(&test_state.state, "fullstatus", &SabApiRequest::default()).0;
        assert_eq!(fullstatus["status"]["pause_int"], "0");
    }

    #[test]
    fn queue_applies_filters_before_pagination() {
        let jobs = vec![
            queue_job("one", "Show.One", "tv", JobStatus::Queued),
            queue_job("two", "Movie.One", "movies", JobStatus::Downloading),
            queue_job("three", "Show.Two", "tv", JobStatus::Paused),
            queue_job("four", "Show.Three", "tv", JobStatus::Downloading),
        ];
        let req = SabApiRequest {
            search: Some("show".into()),
            cat: Some("tv".into()),
            start: Some(1),
            limit: Some(1),
            ..SabApiRequest::default()
        };
        let response = build_queue_response(&jobs, false, 0, 0, &req, |_| 3);
        let queue = &response["queue"];

        assert_eq!(queue["noofslots_total"], 4);
        assert_eq!(queue["noofslots"], 3);
        assert_eq!(queue["start"], 1);
        assert_eq!(queue["limit"], 1);
        assert_eq!(queue["finish"], 2);
        assert_eq!(queue["slots"].as_array().unwrap().len(), 1);
        assert_eq!(queue["slots"][0]["filename"], "Show.Two");
        assert_eq!(queue["slots"][0]["index"], 1);
    }

    #[test]
    fn queue_supports_status_priority_and_id_filters() {
        let mut high = queue_job("high-priority", "First", "tv", JobStatus::Downloading);
        high.priority = Priority::High;
        let normal = queue_job("normal", "Second", "tv", JobStatus::Downloading);
        let req = SabApiRequest {
            priority: Some("1".into()),
            status: Some("downloading".into()),
            nzo_ids: Some("SABnzbd_nzo_high-priorit".into()),
            ..SabApiRequest::default()
        };
        let response = build_queue_response(&[high, normal], false, 0, 0, &req, |_| 3);

        assert_eq!(response["queue"]["noofslots"], 1);
        assert_eq!(response["queue"]["slots"][0]["filename"], "First");
    }

    #[test]
    fn history_reports_active_download_time_to_arr_clients() {
        let now = chrono::Utc::now();
        let entry = HistoryEntry {
            client_removal: None,
            id: "history-active-time".into(),
            name: "queued item".into(),
            category: "sonarr".into(),
            status: JobStatus::Completed,
            total_bytes: 10_000,
            downloaded_bytes: 10_000,
            added_at: now - chrono::Duration::hours(4),
            completed_at: now,
            download_time_secs: Some(2.4),
            output_dir: "/downloads/complete".into(),
            stages: Vec::new(),
            error_message: None,
            failure_code: None,
            post_processing: None,
            delete_archives: None,
            server_stats: Vec::new(),
            nzb_data: None,
            retry_data: None,
            par2_volumes_fetched: None,
            par2_volumes_available: None,
        };

        assert_eq!(SabHistorySlot::from_entry(&entry).download_time, 2);
    }

    #[test]
    fn history_completed_and_failed_slots_have_sab_field_types() {
        let entries = [
            history_entry(
                "completed-item",
                "Completed Item",
                "movies",
                JobStatus::Completed,
                1,
            ),
            history_entry("failed-item", "Failed Item", "tv", JobStatus::Failed, 2),
        ];
        let response = build_history_response(&entries, &[], &SabApiRequest::default(), 7);
        let history = &response["history"];
        let slots = history["slots"].as_array().unwrap();

        assert_eq!(history["noofslots"], 2);
        assert_eq!(history["ppslots"], 0);
        assert_eq!(history["last_history_update"], 7);
        for slot in slots {
            for field in [
                "completed",
                "name",
                "nzb_name",
                "category",
                "pp",
                "script",
                "report",
                "url",
                "status",
                "nzo_id",
                "storage",
                "path",
                "script_line",
                "download_time",
                "postproc_time",
                "stage_log",
                "downloaded",
                "completeness",
                "fail_message",
                "url_info",
                "bytes",
                "meta",
                "series",
                "duplicate_key",
                "md5sum",
                "password",
                "action_line",
                "size",
                "loaded",
                "retry",
                "archive",
                "time_added",
            ] {
                assert!(slot.get(field).is_some(), "missing field {field}");
            }
        }
        assert_eq!(slots[0]["status"], "Completed");
        assert_eq!(slots[1]["status"], "Failed");
        assert_eq!(slots[1]["fail_message"], "broken archive");
        assert_eq!(slots[1]["retry"], true);
        assert!(slots[0]["bytes"].is_u64());
        assert!(slots[0]["loaded"].is_boolean());
        assert!(slots[0]["completeness"].is_null());
    }

    /// SABnzbd's queue `unpackopts` is the job's post-processing level on the
    /// SAB scale: native level 2 with default archive deletion reports "3",
    /// while `delete_archives == Some(false)` reports "2".
    #[test]
    fn queue_slot_unpackopts_reflects_the_effective_level() {
        for (level, delete_archives, expected) in [
            (0_u8, None, "0"),
            (1, None, "1"),
            (2, Some(false), "2"),
            (2, None, "3"),
            (3, None, "3"),
        ] {
            let mut job = queue_job("upk", "Upk", "tv", JobStatus::Queued);
            job.delete_archives = delete_archives;
            let jobs = vec![job];
            let response =
                build_queue_response(&jobs, false, 0, 0, &SabApiRequest::default(), |_| level);
            assert_eq!(
                response["queue"]["slots"][0]["unpackopts"], expected,
                "level {level}, delete_archives {delete_archives:?}"
            );
        }
    }

    /// A job added with SABnzbd `pp=2` (repair+unpack, keep the archives)
    /// reports `unpackopts` "2" in the queue and `pp` "U" in history, so a
    /// client re-adding it with what it reads back gets the same behaviour.
    #[tokio::test]
    async fn addfile_pp2_reports_unpack_without_delete() {
        let job = addfile_multipart(SabApiRequest::default(), &[("pp", "2")]).await;
        assert_eq!(job.delete_archives, Some(false));
        let level = job.pp_override.expect("pp override");

        let queue = build_queue_response(
            std::slice::from_ref(&job),
            false,
            0,
            0,
            &SabApiRequest::default(),
            |_| level,
        );
        assert_eq!(queue["queue"]["slots"][0]["unpackopts"], "2");

        let running =
            build_history_response(&[], &[(job.clone(), level)], &SabApiRequest::default(), 1);
        assert_eq!(running["history"]["slots"][0]["pp"], "U");

        let mut entry = history_entry("keep", "Keep", "movies", JobStatus::Completed, 1);
        entry.post_processing = Some(level);
        entry.delete_archives = job.delete_archives;
        assert_eq!(SabHistorySlot::from_entry(&entry).pp, "U");
        // The default (delete) still reports "D".
        entry.delete_archives = Some(true);
        assert_eq!(SabHistorySlot::from_entry(&entry).pp, "D");
    }

    /// The live queue resolves the level from the job's `pp` override, else
    /// its category.
    #[tokio::test]
    async fn queue_unpackopts_uses_job_override_then_category() {
        let test_state = test_state();
        test_state
            .state
            .queue_manager
            .set_categories(vec![CategoryConfig {
                name: "unpackonly".into(),
                post_processing: 2,
                ..CategoryConfig::default()
            }]);
        add_live_job_with_category(&test_state, "upk-category", "unpackonly");
        let mut job = queue_job("upk-override", "Override", "unpackonly", JobStatus::Queued);
        job.pp_override = Some(0);
        let general = &test_state.state.config().general;
        job.work_dir = general.incomplete_dir.join("upk-override");
        job.output_dir = general.complete_dir.join("upk-override");
        test_state
            .state
            .queue_manager
            .add_job(job, None)
            .expect("add override job");

        let queue = dispatch_mode(&test_state.state, "queue", &SabApiRequest::default()).0;
        let slots = queue["queue"]["slots"].as_array().expect("slots");
        let unpackopts = |nzo_id: &str| {
            slots
                .iter()
                .find(|slot| {
                    slot["nzo_id"]
                        .as_str()
                        .is_some_and(|id| id.starts_with(nzo_id))
                })
                .map(|slot| slot["unpackopts"].clone())
                .expect("slot present")
        };
        assert_eq!(unpackopts("SABnzbd_nzo_upk-category"), "3");
        assert_eq!(unpackopts("SABnzbd_nzo_upk-override"), "0");
    }

    /// SABnzbd reports the job's post-processing level as
    /// `PP_LOOKUP = {0: "", 1: "R", 2: "U", 3: "D"}`: native level 2 with
    /// default archive deletion maps to "D", while `delete_archives == Some(false)`
    /// maps to "U".
    #[test]
    fn history_slot_pp_reflects_the_effective_level() {
        for (level, delete_archives, label) in [
            (0, None, ""),
            (1, None, "R"),
            (2, Some(false), "U"),
            (2, None, "D"),
            (3, None, "D"),
        ] {
            let mut entry = history_entry("pp", "PP", "movies", JobStatus::Completed, 1);
            entry.post_processing = Some(level);
            entry.delete_archives = delete_archives;
            assert_eq!(
                SabHistorySlot::from_entry(&entry).pp,
                label,
                "level {level}, delete_archives {delete_archives:?}"
            );
        }
        // Rows recorded before the level was stored keep the old answer.
        let legacy = history_entry("legacy", "Legacy", "movies", JobStatus::Completed, 1);
        assert_eq!(SabHistorySlot::from_entry(&legacy).pp, "D");

        let response = build_history_response(
            &[],
            &[(postprocessing_job(), 1)],
            &SabApiRequest::default(),
            1,
        );
        assert_eq!(response["history"]["slots"][0]["pp"], "R");
    }

    #[test]
    fn history_includes_postprocessing_before_terminal_slots() {
        let response = build_history_response(
            &[history_entry(
                "completed-item",
                "Completed Item",
                "movies",
                JobStatus::Completed,
                1,
            )],
            &[(postprocessing_job(), 3)],
            &SabApiRequest::default(),
            4,
        );

        assert_eq!(response["history"]["ppslots"], 1);
        assert_eq!(response["history"]["noofslots"], 2);
        assert_eq!(response["history"]["slots"][0]["status"], "Running");
        assert_eq!(response["history"]["slots"][0]["loaded"], true);
    }

    #[test]
    fn history_filters_before_paging_and_reports_total_matches() {
        let entries = [
            history_entry(
                "first-movie",
                "First Movie",
                "movies",
                JobStatus::Completed,
                1,
            ),
            history_entry(
                "second-movie",
                "Second Movie",
                "movies",
                JobStatus::Failed,
                2,
            ),
            history_entry("tv-episode", "TV Episode", "tv", JobStatus::Failed, 3),
        ];
        let request = SabApiRequest {
            start: Some(1),
            limit: Some(1),
            search: Some("movie".into()),
            cat: Some("movies".into()),
            status: Some("Completed,Failed".into()),
            ..Default::default()
        };
        let response = build_history_response(&entries, &[], &request, 3);

        assert_eq!(response["history"]["noofslots"], 2);
        assert_eq!(response["history"]["slots"].as_array().unwrap().len(), 1);
        assert_eq!(response["history"]["slots"][0]["name"], "Second Movie");

        let id_request = SabApiRequest {
            nzo_ids: Some("SABnzbd_nzo_tv-episode".into()),
            failed_only: Some("1".into()),
            ..Default::default()
        };
        let id_response = build_history_response(&entries, &[], &id_request, 3);
        assert_eq!(id_response["history"]["noofslots"], 1);
        assert_eq!(id_response["history"]["slots"][0]["name"], "TV Episode");
    }

    #[test]
    fn history_loads_full_rows_only_for_the_requested_page() {
        let mut entries: Vec<HistoryEntry> = (0..6)
            .map(|i| {
                history_entry(
                    &format!("job-{i}"),
                    &format!("Job {i}"),
                    "tv",
                    JobStatus::Failed,
                    i,
                )
            })
            .collect();
        for entry in &mut entries {
            entry.nzb_data = Some(Vec::new());
        }
        let summaries: Vec<HistorySummary> = entries.iter().map(history_summary_of).collect();
        let request = SabApiRequest {
            start: Some(2),
            limit: Some(2),
            ..Default::default()
        };
        let mut loaded = Vec::new();
        let response = build_history_response_with(&summaries, &[], &request, 1, |ids| {
            loaded = ids.to_vec();
            ids.iter()
                .filter_map(|id| entries.iter().find(|e| &e.id == id).cloned())
                .collect()
        });

        assert_eq!(loaded, ["job-2", "job-3"]);
        let history = &response["history"];
        assert_eq!(history["noofslots"], 6);
        let slots = history["slots"].as_array().unwrap();
        assert_eq!(slots.len(), 2);
        // Fields only the full row carries come through on the page.
        assert_eq!(slots[0]["name"], "Job 2");
        assert_eq!(slots[0]["retry"], true);
    }

    #[test]
    fn matching_history_generation_uses_unchanged_response_contract() {
        assert!(history_is_unchanged(Some(42), 42));
        assert!(!history_is_unchanged(Some(41), 42));
        assert!(!history_is_unchanged(None, 42));
        assert_eq!(
            unchanged_history_response(),
            serde_json::json!({ "history": false })
        );
    }

    #[tokio::test]
    async fn version_matches_sabnzbd_golden_contract() {
        let state = test_state();
        let expected = sab_contract::golden(VERSION_GOLDEN);
        let actual = dispatch_mode(&state.state, "version", &SabApiRequest::default()).0;

        sab_contract::assert_matches_golden(actual, &expected);
    }

    #[tokio::test]
    async fn fullstatus_matches_sabnzbd_golden_contract() {
        let state = test_state();
        let expected = sab_contract::golden(FULLSTATUS_GOLDEN);
        let actual = dispatch_mode(&state.state, "fullstatus", &SabApiRequest::default()).0;

        sab_contract::assert_matches_golden(actual, &expected);
    }

    #[tokio::test]
    async fn queue_matches_sabnzbd_golden_contract() {
        let state = test_state();
        state.state.queue_manager.pause_all();
        let added_at = chrono::Utc
            .timestamp_opt(1_700_000_000, 0)
            .single()
            .expect("valid fixture time");
        let job = NzbJob {
            slice_map: None,
            held_par2_bytes: 0,
            id: "contract-queue-job".into(),
            name: "SAB contract fixture".into(),
            category: "tv".into(),
            status: JobStatus::Queued,
            priority: Priority::Normal,
            total_bytes: 1_048_576,
            downloaded_bytes: 0,
            file_count: 1,
            files_completed: 0,
            article_count: 1,
            articles_downloaded: 0,
            articles_failed: 0,
            added_at,
            completed_at: None,
            work_dir: state
                .state
                .config()
                .general
                .incomplete_dir
                .join("contract-queue-job"),
            output_dir: state
                .state
                .config()
                .general
                .complete_dir
                .join("contract-queue-job"),
            password: None,
            error_message: None,
            speed_bps: 0,
            pp_override: None,
            delete_archives: None,
            server_stats: Vec::new(),
            files: Vec::new(),
        };
        state
            .state
            .queue_manager
            .add_job(job, None)
            .expect("add queue fixture");
        let request = SabApiRequest {
            limit: Some(1),
            ..SabApiRequest::default()
        };
        let actual = dispatch_mode(&state.state, "queue", &request).0;

        sab_contract::assert_matches_golden(actual, &sab_contract::golden(QUEUE_GOLDEN));
    }

    #[tokio::test]
    async fn history_matches_sabnzbd_golden_contract() {
        let state = test_state();
        let added_at = chrono::Utc
            .timestamp_opt(1_700_000_000, 0)
            .single()
            .expect("valid fixture time");
        let entry = HistoryEntry {
            client_removal: None,
            id: "contract-history-job".into(),
            name: "SAB history fixture".into(),
            category: "tv".into(),
            status: JobStatus::Completed,
            total_bytes: 1_048_576,
            downloaded_bytes: 1_048_576,
            added_at,
            completed_at: added_at + chrono::Duration::seconds(10),
            download_time_secs: Some(5.0),
            output_dir: state
                .state
                .config()
                .general
                .complete_dir
                .join("contract-history-job"),
            stages: Vec::new(),
            error_message: None,
            failure_code: None,
            post_processing: None,
            delete_archives: None,
            server_stats: Vec::new(),
            nzb_data: None,
            retry_data: None,
            par2_volumes_fetched: None,
            par2_volumes_available: None,
        };
        state.state.queue_manager.with_db(|database| {
            database
                .history_insert(&entry)
                .expect("insert history fixture")
        });
        let request = SabApiRequest {
            limit: Some(1),
            ..SabApiRequest::default()
        };
        let actual = dispatch_mode(&state.state, "history", &request).0;

        sab_contract::assert_matches_golden(actual, &sab_contract::golden(HISTORY_GOLDEN));
    }

    #[test]
    fn checked_in_sabnzbd_goldens_are_valid_json() {
        let fixture_dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sabnzbd-5.0.4");

        for name in [
            "queue.json",
            "history.json",
            "fullstatus.json",
            "version.json",
            "server_stats.json",
        ] {
            let contents = std::fs::read_to_string(fixture_dir.join(name))
                .unwrap_or_else(|error| panic!("read {name}: {error}"));
            sab_contract::golden(&contents);
        }
    }

    /// Numeric priority codes per SABnzbd 5.1.x `sabnzbd/constants.py`:
    /// FORCE_PRIORITY=2, HIGH_PRIORITY=1, NORMAL_PRIORITY=0, LOW_PRIORITY=-1,
    /// DEFAULT_PRIORITY=-100 (displayed/treated as Normal), REPAIR_PRIORITY=3.
    #[test]
    fn sab_priority_to_priority_matches_upstream_numeric_codes() {
        assert_eq!(sab_priority_to_priority("-1"), Priority::Low);
        assert_eq!(sab_priority_to_priority("0"), Priority::Normal);
        assert_eq!(sab_priority_to_priority("1"), Priority::High);
        assert_eq!(sab_priority_to_priority("2"), Priority::Force);
        assert_eq!(sab_priority_to_priority("3"), Priority::Force);
        assert_eq!(sab_priority_to_priority("-100"), Priority::Normal);
    }

    /// The numeric codes accepted when *setting* a priority must agree with
    /// the codes `sab_priority_matches` uses when *filtering* the queue by
    /// priority -- a prior regression let these two tables diverge silently.
    #[test]
    fn sab_priority_to_priority_agrees_with_sab_priority_matches() {
        for (priority, numeric) in [
            (Priority::Low, "-1"),
            (Priority::Normal, "0"),
            (Priority::High, "1"),
            (Priority::Force, "2"),
        ] {
            assert_eq!(sab_priority_to_priority(numeric), priority);
            assert!(sab_priority_matches(priority, numeric));
        }
    }

    fn add_live_job(test_state: &TestState, id: &str) {
        let job = NzbJob {
            slice_map: None,
            held_par2_bytes: 0,
            id: id.into(),
            name: "Compat Layer Fixture".into(),
            category: "tv".into(),
            status: JobStatus::Queued,
            priority: Priority::Normal,
            total_bytes: 1_048_576,
            downloaded_bytes: 0,
            file_count: 1,
            files_completed: 0,
            article_count: 1,
            articles_downloaded: 0,
            articles_failed: 0,
            added_at: chrono::Utc::now(),
            completed_at: None,
            work_dir: test_state.state.config().general.incomplete_dir.join(id),
            output_dir: test_state.state.config().general.complete_dir.join(id),
            password: None,
            error_message: None,
            speed_bps: 0,
            pp_override: None,
            delete_archives: None,
            server_stats: Vec::new(),
            files: Vec::new(),
        };
        test_state
            .state
            .queue_manager
            .add_job(job, None)
            .expect("add live queue fixture");
    }

    fn add_live_job_with_category(test_state: &TestState, id: &str, category: &str) {
        let job = NzbJob {
            slice_map: None,
            held_par2_bytes: 0,
            id: id.into(),
            name: "Change Cat Fixture".into(),
            category: category.into(),
            status: JobStatus::Queued,
            priority: Priority::Normal,
            total_bytes: 1_048_576,
            downloaded_bytes: 0,
            file_count: 1,
            files_completed: 0,
            article_count: 1,
            articles_downloaded: 0,
            articles_failed: 0,
            added_at: chrono::Utc::now(),
            completed_at: None,
            work_dir: test_state.state.config().general.incomplete_dir.join(id),
            output_dir: test_state.state.config().general.complete_dir.join(id),
            password: None,
            error_message: None,
            speed_bps: 0,
            pp_override: None,
            delete_archives: None,
            server_stats: Vec::new(),
            files: Vec::new(),
        };
        test_state
            .state
            .queue_manager
            .add_job(job, None)
            .expect("add live queue fixture");
    }

    /// SABnzbd's real priority endpoint is `mode=queue&name=priority`, not
    /// the top-level `mode=priority` this compat layer also accepts.
    #[tokio::test]
    async fn queue_priority_subcommand_changes_job_priority() {
        let test_state = test_state();
        add_live_job(&test_state, "queue-priority-job");

        let req = SabApiRequest {
            mode: Some("queue".into()),
            name: Some("priority".into()),
            value: Some("queue-priority-job".into()),
            value2: Some("1".into()),
            ..SabApiRequest::default()
        };
        let response = dispatch_mode(&test_state.state, "queue", &req).0;
        assert_eq!(response["status"], serde_json::json!(true));

        let job = test_state
            .state
            .queue_manager
            .get_jobs()
            .into_iter()
            .find(|job| job.id == "queue-priority-job")
            .expect("job still queued");
        // This test covers routing (does mode=queue&name=priority reach the
        // queue manager at all?), not the value mapping itself -- that's
        // covered separately by sab_priority_to_priority's own tests.
        assert_eq!(job.priority, sab_priority_to_priority("1"));
    }

    fn job_status(test_state: &TestState, id: &str) -> JobStatus {
        test_state
            .state
            .queue_manager
            .get_job(id)
            .expect("job still queued")
            .status
    }

    fn resume_request(route: &str, id: &str) -> (&'static str, SabApiRequest) {
        if route == "queue" {
            let req = SabApiRequest {
                name: Some("resume".into()),
                value: Some(id.into()),
                ..SabApiRequest::default()
            };
            ("queue", req)
        } else {
            let req = SabApiRequest {
                value: Some(id.into()),
                ..SabApiRequest::default()
            };
            ("resume", req)
        }
    }

    #[tokio::test]
    async fn resume_rejects_an_unknown_job_id_and_changes_nothing() {
        for route in ["resume", "queue"] {
            let test_state = test_state();
            let id = "aaaaaaaa-1111-0000-0000-000000000001";
            add_live_job(&test_state, id);
            test_state.state.queue_manager.pause_job(id).unwrap();

            let (mode, req) = resume_request(route, "SABnzbd_nzo_doesnotexist");
            let response = dispatch_mode(&test_state.state, mode, &req).0;
            assert_eq!(response["status"], serde_json::json!(false), "{route}");
            assert_eq!(response["error"], "Job not found", "{route}");
            assert_eq!(job_status(&test_state, id), JobStatus::Paused, "{route}");

            let (mode, req) = resume_request(route, "SABnzbd_nzo_aaaaaaaa-111");
            let response = dispatch_mode(&test_state.state, mode, &req).0;
            assert_eq!(response["status"], serde_json::json!(true), "{route}");
            assert_eq!(
                job_status(&test_state, id),
                JobStatus::Downloading,
                "{route}"
            );
        }
    }

    #[tokio::test]
    async fn resume_without_an_id_resumes_everything() {
        let test_state = test_state();
        add_live_job(&test_state, "resume-all-job");
        test_state.state.queue_manager.pause_all();

        let response = dispatch_mode(&test_state.state, "resume", &SabApiRequest::default()).0;
        assert_eq!(response["status"], serde_json::json!(true));
        assert!(!test_state.state.queue_manager.is_paused());
        assert_eq!(
            job_status(&test_state, "resume-all-job"),
            JobStatus::Downloading
        );
    }

    #[tokio::test]
    async fn resume_of_one_job_fails_during_a_global_pause() {
        for route in ["resume", "queue"] {
            let test_state = test_state();
            add_live_job(&test_state, "held-job");
            test_state.state.queue_manager.pause_all();

            let (mode, req) = resume_request(route, "held-job");
            let response = dispatch_mode(&test_state.state, mode, &req).0;
            assert_eq!(response["status"], serde_json::json!(false), "{route}");
            assert_eq!(job_status(&test_state, "held-job"), JobStatus::Paused);
            assert!(test_state.state.queue_manager.is_paused());
        }
    }

    /// Set a priority through one of the two SAB routes and expect success.
    fn set_priority_via(test_state: &TestState, route: &str, id: &str, priority: &str) {
        let req = SabApiRequest {
            name: (route == "queue").then(|| "priority".into()),
            value: Some(id.into()),
            value2: Some(priority.into()),
            ..SabApiRequest::default()
        };
        let response = dispatch_mode(&test_state.state, route, &req).0;
        assert_eq!(response["status"], serde_json::json!(true), "{response:?}");
    }

    #[tokio::test]
    async fn changing_priority_resumes_a_paused_job() {
        for route in ["priority", "queue"] {
            let test_state = test_state();
            add_live_job(&test_state, "paused-job");
            set_priority_via(&test_state, route, "paused-job", "-2");
            assert_eq!(job_status(&test_state, "paused-job"), JobStatus::Paused);

            set_priority_via(&test_state, route, "paused-job", "1");
            assert_eq!(
                job_status(&test_state, "paused-job"),
                JobStatus::Downloading,
                "{route}"
            );
        }
    }

    #[tokio::test]
    async fn setting_the_same_priority_leaves_a_job_paused() {
        for route in ["priority", "queue"] {
            let test_state = test_state();
            add_live_job(&test_state, "paused-job");
            set_priority_via(&test_state, route, "paused-job", "-2");

            set_priority_via(&test_state, route, "paused-job", "0");
            assert_eq!(
                job_status(&test_state, "paused-job"),
                JobStatus::Paused,
                "{route}"
            );
        }
    }

    #[tokio::test]
    async fn changing_priority_at_the_download_limit_queues_the_job() {
        for route in ["priority", "queue"] {
            let test_state = test_state();
            add_live_job(&test_state, "running-job");
            add_live_job(&test_state, "paused-job");
            set_priority_via(&test_state, route, "paused-job", "-2");

            set_priority_via(&test_state, route, "paused-job", "1");
            assert_eq!(
                job_status(&test_state, "paused-job"),
                JobStatus::Queued,
                "{route}"
            );
            assert_eq!(
                job_status(&test_state, "running-job"),
                JobStatus::Downloading,
                "{route}"
            );
        }
    }

    #[tokio::test]
    async fn changing_priority_during_a_global_pause_waits_for_resume_all() {
        for route in ["priority", "queue"] {
            let test_state = test_state();
            add_live_job(&test_state, "paused-job");
            set_priority_via(&test_state, route, "paused-job", "-2");
            test_state.state.queue_manager.pause_all();

            set_priority_via(&test_state, route, "paused-job", "1");
            assert_eq!(
                job_status(&test_state, "paused-job"),
                JobStatus::Paused,
                "{route}"
            );

            test_state.state.queue_manager.resume_all();
            assert_eq!(
                job_status(&test_state, "paused-job"),
                JobStatus::Downloading,
                "{route}"
            );
        }
    }

    /// Queue slots expose a truncated `SABnzbd_nzo_<12 chars>` id; `switch`
    /// must resolve it by prefix like every other per-job command.
    #[tokio::test]
    async fn switch_accepts_truncated_sab_nzo_id() {
        let test_state = test_state();
        add_live_job(&test_state, "aaaaaaaa-1111-0000-0000-000000000001");
        add_live_job(&test_state, "bbbbbbbb-2222-0000-0000-000000000002");

        let queue = handle_queue(&test_state.state, &SabApiRequest::default()).0;
        let second_nzo_id = queue["queue"]["slots"][1]["nzo_id"]
            .as_str()
            .expect("second slot nzo_id")
            .to_string();
        assert_eq!(second_nzo_id, "SABnzbd_nzo_bbbbbbbb-222");

        let req = SabApiRequest {
            mode: Some("switch".into()),
            value: Some(second_nzo_id),
            value2: Some("0".into()),
            ..SabApiRequest::default()
        };
        let response = dispatch_mode(&test_state.state, "switch", &req).0;
        assert_eq!(response["status"], serde_json::json!(true), "{response:?}");
        assert_eq!(response["result"]["position"], serde_json::json!(0));
        assert_eq!(response["result"]["priority"], serde_json::json!(0));

        let order: Vec<String> = test_state
            .state
            .queue_manager
            .get_jobs()
            .into_iter()
            .map(|job| job.id)
            .collect();
        assert_eq!(
            order,
            vec![
                "bbbbbbbb-2222-0000-0000-000000000002".to_string(),
                "aaaaaaaa-1111-0000-0000-000000000001".to_string(),
            ]
        );
    }

    fn queue_order(test_state: &TestState) -> Vec<String> {
        test_state
            .state
            .queue_manager
            .get_jobs()
            .into_iter()
            .map(|job| job.id)
            .collect()
    }

    /// SABnzbd's `switch` also accepts another job's nzo_id as `value2`,
    /// moving `value` into that job's queue position (`NzbQueue.switch`).
    #[tokio::test]
    async fn switch_accepts_target_nzo_id_as_value2() {
        let test_state = test_state();
        let a = "aaaaaaaa-1111-0000-0000-000000000001";
        let b = "bbbbbbbb-2222-0000-0000-000000000002";
        let c = "cccccccc-3333-0000-0000-000000000003";
        for id in [a, b, c] {
            add_live_job(&test_state, id);
        }

        let req = SabApiRequest {
            mode: Some("switch".into()),
            value: Some("SABnzbd_nzo_cccccccc-333".into()),
            value2: Some("SABnzbd_nzo_aaaaaaaa-111".into()),
            ..SabApiRequest::default()
        };
        let response = dispatch_mode(&test_state.state, "switch", &req).0;
        assert_eq!(response["status"], serde_json::json!(true), "{response:?}");
        assert_eq!(response["result"]["position"], serde_json::json!(0));
        assert_eq!(response["result"]["priority"], serde_json::json!(0));
        assert_eq!(queue_order(&test_state), vec![c, a, b]);

        // Moving down: the moved job lands in the target's old slot.
        let req = SabApiRequest {
            mode: Some("switch".into()),
            value: Some(format!("SABnzbd_nzo_{}", &c[..12])),
            value2: Some(b.into()),
            ..SabApiRequest::default()
        };
        let response = dispatch_mode(&test_state.state, "switch", &req).0;
        assert_eq!(response["status"], serde_json::json!(true), "{response:?}");
        assert_eq!(response["result"]["position"], serde_json::json!(2));
        assert_eq!(queue_order(&test_state), vec![a, b, c]);
    }

    /// Like SABnzbd, a job switched next to a job of another priority adopts
    /// the target's priority, and the response reports it.
    #[tokio::test]
    async fn switch_to_nzo_id_adopts_target_priority() {
        let test_state = test_state();
        let a = "aaaaaaaa-1111-0000-0000-000000000001";
        let b = "bbbbbbbb-2222-0000-0000-000000000002";
        add_live_job(&test_state, a);
        add_live_job(&test_state, b);
        test_state
            .state
            .queue_manager
            .set_job_priority(a, Priority::High)
            .expect("raise priority");

        let req = SabApiRequest {
            mode: Some("switch".into()),
            value: Some(b.into()),
            value2: Some(a.into()),
            ..SabApiRequest::default()
        };
        let response = dispatch_mode(&test_state.state, "switch", &req).0;
        assert_eq!(response["status"], serde_json::json!(true), "{response:?}");
        assert_eq!(response["result"]["position"], serde_json::json!(0));
        assert_eq!(
            response["result"]["priority"],
            serde_json::json!(sab_priority_code(Priority::High))
        );
        assert_eq!(queue_order(&test_state), vec![b, a]);
        let moved = test_state
            .state
            .queue_manager
            .get_jobs()
            .into_iter()
            .find(|job| job.id == b)
            .expect("job b queued");
        assert_eq!(moved.priority, Priority::High);
    }

    /// A `value2` that is neither a number nor a known job id fails without
    /// touching the queue.
    #[tokio::test]
    async fn switch_rejects_unknown_target_nzo_id() {
        let test_state = test_state();
        let a = "aaaaaaaa-1111-0000-0000-000000000001";
        let b = "bbbbbbbb-2222-0000-0000-000000000002";
        add_live_job(&test_state, a);
        add_live_job(&test_state, b);

        for value2 in ["SABnzbd_nzo_ffffffff-999", "SABnzbd_nzo_", "bbbb", "x"] {
            let req = SabApiRequest {
                mode: Some("switch".into()),
                value: Some(b.into()),
                value2: Some(value2.into()),
                ..SabApiRequest::default()
            };
            let response = dispatch_mode(&test_state.state, "switch", &req).0;
            assert_eq!(
                response["status"],
                serde_json::json!(false),
                "value2={value2} resp={response:?}"
            );
            assert_eq!(queue_order(&test_state), vec![a, b]);
        }
    }

    /// An empty or bare `SABnzbd_nzo_` id must not resolve to any job:
    /// `starts_with("")` is always true, which previously let a missing
    /// `value` pause or delete whichever job was first in the queue.
    #[tokio::test]
    async fn empty_or_bare_nzo_id_never_matches_a_job() {
        let test_state = test_state();
        add_live_job(&test_state, "cccccccc-3333-0000-0000-000000000003");

        for value in [None, Some(""), Some("SABnzbd_nzo_"), Some("cccc")] {
            for name in ["pause", "delete", "priority", "rename"] {
                let req = SabApiRequest {
                    mode: Some("queue".into()),
                    name: Some(name.into()),
                    value: value.map(Into::into),
                    value2: Some("1".into()),
                    ..SabApiRequest::default()
                };
                let response = dispatch_mode(&test_state.state, "queue", &req).0;
                assert_eq!(
                    response["status"],
                    serde_json::json!(false),
                    "name={name} value={value:?} resp={response:?}"
                );
            }
        }

        let jobs = test_state.state.queue_manager.get_jobs();
        assert_eq!(jobs.len(), 1, "job must not be deleted");
        assert_ne!(jobs[0].status, JobStatus::Paused, "job must not be paused");
        assert_eq!(jobs[0].priority, Priority::Normal);
        assert_eq!(jobs[0].name, "Compat Layer Fixture");
    }

    #[test]
    fn job_id_matches_requires_exact_id_or_sab_length_prefix() {
        let id = "dddddddd-4444-0000-0000-000000000004";
        assert!(job_id_matches(id, id));
        assert!(job_id_matches(id, "dddddddd-444"));
        assert!(!job_id_matches(id, ""));
        assert!(!job_id_matches(id, "dddd"));
        assert!(!job_id_matches(id, "eeeeeeee-444"));
    }

    /// SABnzbd's real rename endpoint is `mode=queue&name=rename`.
    #[tokio::test]
    async fn queue_rename_subcommand_renames_job() {
        let test_state = test_state();
        add_live_job(&test_state, "queue-rename-job");

        let req = SabApiRequest {
            mode: Some("queue".into()),
            name: Some("rename".into()),
            value: Some("queue-rename-job".into()),
            value2: Some("New Name".into()),
            ..SabApiRequest::default()
        };
        let response = dispatch_mode(&test_state.state, "queue", &req).0;
        assert_eq!(response["status"], serde_json::json!(true));

        let job = test_state
            .state
            .queue_manager
            .get_jobs()
            .into_iter()
            .find(|job| job.id == "queue-rename-job")
            .expect("job still queued");
        assert_eq!(job.name, "New Name");
    }

    /// SABnzbd's queue rename sets the archive password through `value3`.
    #[tokio::test]
    async fn queue_rename_value3_sets_the_password() {
        let test_state = test_state();
        add_live_job(&test_state, "queue-password-job");
        for (value3, expected) in [
            (Some("s3cr3t"), Some("s3cr3t")),
            (None, Some("s3cr3t")),
            (Some(""), None),
        ] {
            let req = SabApiRequest {
                name: Some("rename".into()),
                value: Some("queue-password-job".into()),
                value2: Some("Same Name".into()),
                value3: value3.map(str::to_string),
                ..SabApiRequest::default()
            };
            let response = dispatch_mode(&test_state.state, "queue", &req).0;
            assert_eq!(response["status"], serde_json::json!(true), "{response}");
            let job = test_state.state.queue_manager.get_jobs().pop().unwrap();
            assert_eq!(job.password.as_deref(), expected, "{value3:?}");
        }
    }

    /// SABnzbd's real `get_cats` reports the default category as `"*"`, not
    /// a display name -- verified against `sabnzbd/api.py::list_cats(default=False)`.
    #[tokio::test]
    async fn get_cats_reports_default_category_as_sabnzbd_sentinel() {
        let test_state = test_state();
        let response = handle_get_cats(&test_state.state).0;
        let cats = response["categories"].as_array().expect("categories array");
        assert_eq!(cats, &vec![serde_json::json!("*")]);
    }

    /// `get_cats` advertises the default category as `"*"`, so queue and
    /// history slots must report it the same way, and `cat=*` must filter
    /// on it.
    #[test]
    fn default_category_is_reported_and_filtered_as_sabnzbd_sentinel() {
        let jobs = vec![
            queue_job("default-job", "Default Job", "Default", JobStatus::Queued),
            queue_job("tv-job", "TV Job", "tv", JobStatus::Queued),
        ];
        let all = build_queue_response(&jobs, false, 0, 0, &SabApiRequest::default(), |_| 3);
        assert_eq!(all["queue"]["slots"][0]["cat"], "*");
        assert_eq!(all["queue"]["slots"][1]["cat"], "tv");

        let star = SabApiRequest {
            cat: Some("*".into()),
            ..SabApiRequest::default()
        };
        let filtered = build_queue_response(&jobs, false, 0, 0, &star, |_| 3);
        assert_eq!(filtered["queue"]["noofslots"], 1);
        assert_eq!(filtered["queue"]["slots"][0]["filename"], "Default Job");

        let entries = [
            history_entry(
                "default-hist",
                "Default Hist",
                "Default",
                JobStatus::Completed,
                1,
            ),
            history_entry("tv-hist", "TV Hist", "tv", JobStatus::Completed, 2),
        ];
        let history = build_history_response(&entries, &[], &SabApiRequest::default(), 1);
        assert_eq!(history["history"]["slots"][0]["category"], "*");
        assert_eq!(history["history"]["slots"][1]["category"], "tv");

        let filtered = build_history_response(&entries, &[], &star, 1);
        assert_eq!(filtered["history"]["noofslots"], 1);
        assert_eq!(filtered["history"]["slots"][0]["name"], "Default Hist");
    }

    #[tokio::test]
    async fn change_cat_accepts_sabnzbd_default_sentinel() {
        let test_state = test_state();
        add_live_job(&test_state, "sentinel-cat-job");
        test_state
            .state
            .queue_manager
            .change_job_category("sentinel-cat-job", "movies")
            .expect("seed non-default category");

        let req = SabApiRequest {
            value: Some("sentinel-cat-job".into()),
            value2: Some("*".into()),
            ..SabApiRequest::default()
        };
        let response = handle_change_cat(&test_state.state, &req).0;
        assert_eq!(response["status"], serde_json::json!(true));

        let job = test_state
            .state
            .queue_manager
            .get_jobs()
            .into_iter()
            .find(|job| job.id == "sentinel-cat-job")
            .expect("job still queued");
        assert_eq!(job.category, "Default");
    }

    /// SABnzbd's real `_api_change_cat` accepts a comma-separated `value`
    /// list, applying the category change to every matching job.
    #[tokio::test]
    async fn change_cat_applies_to_multiple_comma_separated_ids() {
        let test_state = test_state();
        add_live_job_with_category(&test_state, "multi-cat-one", "tv");
        add_live_job_with_category(&test_state, "multi-cat-two", "tv");

        let req = SabApiRequest {
            value: Some("multi-cat-one,multi-cat-two".into()),
            value2: Some("movies".into()),
            ..SabApiRequest::default()
        };
        let response = handle_change_cat(&test_state.state, &req).0;
        assert_eq!(response["status"], serde_json::json!(true));

        let jobs = test_state.state.queue_manager.get_jobs();
        for id in ["multi-cat-one", "multi-cat-two"] {
            let job = jobs
                .iter()
                .find(|job| job.id == id)
                .unwrap_or_else(|| panic!("job {id} still queued"));
            assert_eq!(job.category, "movies");
        }
    }

    /// Real SABnzbd's `mode=get_scripts` always answers with at least
    /// `["None"]` (sabnzbd/api.py::_api_get_scripts,
    /// filesystem.py::list_scripts) -- clients that fetch categories and
    /// scripts together to populate an "add download" dialog may fail to
    /// populate the whole dialog if this call errors, as it previously did.
    #[tokio::test]
    async fn get_scripts_reports_none_when_unsupported() {
        let test_state = test_state();
        let req = SabApiRequest::default();
        let response = dispatch_mode(&test_state.state, "get_scripts", &req).0;
        assert_eq!(response["scripts"], serde_json::json!(["None"]));
    }

    #[tokio::test]
    async fn rejected_requests_keep_the_error_envelope() {
        let test_state = test_state();

        for provided in [None, Some("wrong-key")] {
            let response = validate_api_key(&test_state.state, provided)
                .expect_err("invalid credentials must be rejected")
                .0;
            assert_eq!(response["status"], serde_json::json!(false));
            assert!(response["error"].is_string());
        }

        let response = dispatch_mode(
            &test_state.state,
            "unknown-contract-mode",
            &SabApiRequest::default(),
        )
        .0;
        assert_eq!(response["status"], serde_json::json!(false));
        assert!(response["error"].as_str().unwrap().contains("Unknown mode"));
    }

    #[tokio::test]
    async fn representative_read_modes_keep_stable_top_level_types() {
        let test_state = test_state();

        let config = dispatch_mode(&test_state.state, "get_config", &SabApiRequest::default()).0;
        assert!(config["config"]["misc"]["complete_dir"].is_string());
        assert!(config["config"]["categories"].is_array());

        let categories = dispatch_mode(&test_state.state, "get_cats", &SabApiRequest::default()).0;
        assert!(categories["categories"].is_array());

        let scripts = dispatch_mode(&test_state.state, "get_scripts", &SabApiRequest::default()).0;
        assert!(scripts["scripts"].is_array());
    }

    #[tokio::test]
    async fn addfile_reports_success_and_parse_errors_as_json() {
        let test_state = test_state();
        let success = dispatch_post(
            &test_state.state,
            "addfile".into(),
            None,
            None,
            None,
            Some(("contract.nzb".into(), SAMPLE_NZB.as_bytes().to_vec())),
            None,
            None,
            SabApiRequest::default(),
        )
        .await
        .expect("addfile response")
        .0;
        assert_eq!(success["status"], serde_json::json!(true));
        assert_eq!(success["nzo_ids"].as_array().unwrap().len(), 1);

        let missing = dispatch_post(
            &test_state.state,
            "addfile".into(),
            None,
            None,
            None,
            None,
            None,
            None,
            SabApiRequest::default(),
        )
        .await
        .expect("missing-file response")
        .0;
        assert_eq!(missing["status"], serde_json::json!(false));
        assert!(missing["error"].is_string());

        let malformed = dispatch_post(
            &test_state.state,
            "addfile".into(),
            None,
            None,
            None,
            Some(("malformed.nzb".into(), b"not an nzb".to_vec())),
            None,
            None,
            SabApiRequest::default(),
        )
        .await
        .expect("malformed-file response")
        .0;
        assert_eq!(malformed["status"], serde_json::json!(false));
        assert!(malformed["error"].is_string());
    }

    /// Point `local_import_dir` at `dir` in the live config.
    fn set_local_import_dir(test_state: &TestState, dir: Option<&Path>) {
        let mut config = (*test_state.state.config()).clone();
        config.general.local_import_dir = dir.map(Path::to_path_buf);
        test_state.state.config.store(Arc::new(config));
    }

    async fn addlocalfile_value(test_state: &TestState, path: &str) -> serde_json::Value {
        handle_addlocalfile(
            &test_state.state,
            Some(path.to_string()),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("addlocalfile response")
        .0
    }

    /// `addlocalfile` enqueues an absolute-path NZB from `local_import_dir`
    /// the same way an upload is, and refuses relative paths, missing files
    /// and the directory itself.
    #[tokio::test]
    async fn addlocalfile_enqueues_an_nzb_from_the_import_dir() {
        let test_state = test_state();
        let dir = tempfile::tempdir().expect("local NZB tempdir");
        let path = dir.path().join("local-release.nzb");
        std::fs::write(&path, SAMPLE_NZB).expect("write local NZB");
        set_local_import_dir(&test_state, Some(dir.path()));

        let response = addlocalfile_value(&test_state, &path.to_string_lossy()).await;
        assert_eq!(
            response["status"],
            serde_json::json!(true),
            "resp={response}"
        );
        assert!(
            response["nzo_ids"][0]
                .as_str()
                .is_some_and(|id| id.starts_with("SABnzbd_nzo_")),
            "resp={response}"
        );
        assert_eq!(queued_names(&test_state), vec!["local-release".to_string()]);

        for name in [
            "local-release.nzb".to_string(),
            dir.path()
                .join("missing.nzb")
                .to_string_lossy()
                .into_owned(),
            dir.path().to_string_lossy().into_owned(),
        ] {
            let refused = addlocalfile_value(&test_state, &name).await;
            assert_eq!(
                refused["status"],
                serde_json::json!(false),
                "resp={refused}"
            );
            assert!(refused["error"].is_string(), "resp={refused}");
        }
        assert_eq!(queued_names(&test_state).len(), 1);
    }

    /// Files outside the import directory are refused, whether named directly
    /// or reached through `..` in the path.
    #[tokio::test]
    async fn addlocalfile_refuses_paths_outside_the_import_dir() {
        let test_state = test_state();
        let root = tempfile::tempdir().expect("root tempdir");
        let import = root.path().join("import");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&import).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.nzb"), SAMPLE_NZB).unwrap();
        set_local_import_dir(&test_state, Some(&import));

        let direct =
            addlocalfile_value(&test_state, &outside.join("secret.nzb").to_string_lossy()).await;
        assert_eq!(direct["status"], serde_json::json!(false), "resp={direct}");
        assert!(
            direct["error"]
                .as_str()
                .unwrap()
                .contains("outside local_import_dir"),
            "resp={direct}"
        );

        let traversal = addlocalfile_value(
            &test_state,
            &import.join("../outside/secret.nzb").to_string_lossy(),
        )
        .await;
        assert_eq!(
            traversal["status"],
            serde_json::json!(false),
            "resp={traversal}"
        );
        assert!(queued_names(&test_state).is_empty());
    }

    /// A symlink inside the import directory that points outside it is
    /// refused: the canonical target is what gets checked.
    #[cfg(unix)]
    #[tokio::test]
    async fn addlocalfile_refuses_symlinks_that_leave_the_import_dir() {
        let test_state = test_state();
        let root = tempfile::tempdir().expect("root tempdir");
        let import = root.path().join("import");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&import).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.nzb"), SAMPLE_NZB).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.nzb"), import.join("link.nzb")).unwrap();
        set_local_import_dir(&test_state, Some(&import));

        let linked =
            addlocalfile_value(&test_state, &import.join("link.nzb").to_string_lossy()).await;
        assert_eq!(linked["status"], serde_json::json!(false), "resp={linked}");
        assert!(queued_names(&test_state).is_empty());
    }

    /// `addlocalfile` is refused when no import directory is configured, and
    /// when no API key is configured, even with an import directory set.
    #[tokio::test]
    async fn addlocalfile_is_refused_without_import_dir_or_api_key() {
        let test_state = test_state();
        let dir = tempfile::tempdir().expect("local NZB tempdir");
        let path = dir.path().join("local-release.nzb");
        std::fs::write(&path, SAMPLE_NZB).unwrap();
        let path = path.to_string_lossy().into_owned();

        let unset = addlocalfile_value(&test_state, &path).await;
        assert_eq!(unset["status"], serde_json::json!(false), "resp={unset}");
        assert!(
            unset["error"]
                .as_str()
                .unwrap()
                .contains("local_import_dir"),
            "resp={unset}"
        );

        set_local_import_dir(&test_state, Some(dir.path()));
        let mut config = (*test_state.state.config()).clone();
        config.general.api_key = None;
        test_state.state.config.store(Arc::new(config));
        let keyless = addlocalfile_value(&test_state, &path).await;
        assert_eq!(
            keyless["status"],
            serde_json::json!(false),
            "resp={keyless}"
        );
        assert!(
            keyless["error"].as_str().unwrap().contains("API key"),
            "resp={keyless}"
        );
        assert!(queued_names(&test_state).is_empty());
    }

    /// SABnzbd's PAUSED_PRIORITY (-2) adds the job paused rather than at a
    /// queue priority; the slot keeps reporting a normal priority.
    #[tokio::test]
    async fn addfile_with_paused_priority_adds_job_paused() {
        let test_state = test_state();
        let response = dispatch_post(
            &test_state.state,
            "addfile".into(),
            None,
            None,
            Some("-2".into()),
            Some(("paused.nzb".into(), SAMPLE_NZB.as_bytes().to_vec())),
            None,
            None,
            SabApiRequest::default(),
        )
        .await
        .expect("addfile response")
        .0;
        assert_eq!(response["status"], serde_json::json!(true));

        let jobs = test_state.state.queue_manager.get_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].status, JobStatus::Paused);
        assert_eq!(jobs[0].priority, Priority::Normal);

        let queue = dispatch_mode(&test_state.state, "queue", &SabApiRequest::default()).0;
        assert_eq!(queue["queue"]["slots"][0]["status"], "Paused");
        assert_eq!(queue["queue"]["slots"][0]["priority"], "Normal");
    }

    /// `mode=queue&name=priority&value2=-2` pauses the job, as in SABnzbd.
    #[tokio::test]
    async fn queue_priority_paused_value_pauses_job() {
        let test_state = test_state();
        add_live_job(&test_state, "queue-paused-priority");

        let req = SabApiRequest {
            mode: Some("queue".into()),
            name: Some("priority".into()),
            value: Some("SABnzbd_nzo_queue-paused".into()),
            value2: Some("-2".into()),
            ..SabApiRequest::default()
        };
        let response = dispatch_mode(&test_state.state, "queue", &req).0;
        assert_eq!(response["status"], serde_json::json!(true));

        let job = test_state
            .state
            .queue_manager
            .get_jobs()
            .into_iter()
            .find(|job| job.id == "queue-paused-priority")
            .expect("job still queued");
        assert_eq!(job.status, JobStatus::Paused);
        assert_eq!(job.priority, Priority::Normal);
    }

    async fn addfile_with_category(test_state: &TestState, cat: &str) -> String {
        let response = dispatch_post(
            &test_state.state,
            "addfile".into(),
            None,
            Some(cat.into()),
            None,
            Some((format!("{cat}.nzb"), SAMPLE_NZB.as_bytes().to_vec())),
            None,
            None,
            SabApiRequest::default(),
        )
        .await
        .expect("addfile response")
        .0;
        assert_eq!(
            response["status"],
            serde_json::json!(true),
            "resp={response}"
        );
        let nzo_id = response["nzo_ids"][0].as_str().expect("nzo_id").to_string();
        let raw = nzo_id.strip_prefix("SABnzbd_nzo_").expect("nzo prefix");
        test_state
            .state
            .queue_manager
            .get_jobs()
            .into_iter()
            .find(|job| job.id.starts_with(raw))
            .expect("added job")
            .category
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn bzip2(data: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write as _;
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, data) in entries {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    async fn addfile_upload(
        test_state: &TestState,
        file_name: &str,
        data: Vec<u8>,
    ) -> serde_json::Value {
        dispatch_post(
            &test_state.state,
            "addfile".into(),
            None,
            None,
            None,
            Some((file_name.into(), data)),
            None,
            None,
            SabApiRequest::default(),
        )
        .await
        .expect("addfile response")
        .0
    }

    fn queued_names(test_state: &TestState) -> Vec<String> {
        let mut names: Vec<String> = test_state
            .state
            .queue_manager
            .get_jobs()
            .into_iter()
            .map(|job| job.name)
            .collect();
        names.sort();
        names
    }

    /// `addfile` accepts the same compressed uploads as the native add
    /// endpoint: `.nzb.gz`, `.nzb.bz2` and `.zip` (one job per NZB inside).
    #[tokio::test]
    async fn addfile_accepts_compressed_nzbs() {
        let test_state = test_state();
        let gz = addfile_upload(&test_state, "Gz.Show.nzb.gz", gzip(SAMPLE_NZB.as_bytes())).await;
        assert_eq!(gz["status"], serde_json::json!(true), "gz: {gz}");
        let bz = addfile_upload(&test_state, "Bz.Show.nzb.bz2", bzip2(SAMPLE_NZB.as_bytes())).await;
        assert_eq!(bz["status"], serde_json::json!(true), "bz2: {bz}");
        assert_eq!(queued_names(&test_state), vec!["Bz.Show", "Gz.Show"]);

        let test_state = self::test_state();
        let archive = zip_of(&[
            ("First.nzb", SAMPLE_NZB.as_bytes()),
            ("folder/Second.nzb", SAMPLE_NZB.as_bytes()),
            ("readme.txt", b"not an nzb"),
        ]);
        let zip = addfile_upload(&test_state, "pack.zip", archive).await;
        assert_eq!(zip["status"], serde_json::json!(true), "zip: {zip}");
        assert_eq!(zip["nzo_ids"].as_array().unwrap().len(), 2);
        assert_eq!(queued_names(&test_state), vec!["First", "Second"]);

        let broken =
            addfile_upload(&self::test_state(), "broken.nzb.gz", b"not gzip".to_vec()).await;
        assert_eq!(broken["status"], serde_json::json!(false));
        assert!(broken["error"].is_string());
    }

    /// Serves `body` once on a loopback port at `path`.
    async fn spawn_bytes_server(body: Vec<u8>, path: &str) -> String {
        spawn_bytes_server_with_headers(body, path, "").await
    }

    /// Like [`spawn_bytes_server`], adding `extra_headers` (each line ending
    /// in `\r\n`) to the response.
    async fn spawn_bytes_server_with_headers(
        body: Vec<u8>,
        path: &str,
        extra_headers: &'static str,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral test server");
        let addr = listener.local_addr().expect("test server local addr");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept test connection");
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let mut response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            response.extend_from_slice(&body);
            let _ = socket.write_all(&response).await;
            let _ = socket.shutdown().await;
        });
        format!("http://{addr}{path}")
    }

    /// `addurl` unpacks a fetched `.nzb.gz` the same way.
    ///
    /// Adapted: loopback is admitted through the test state's
    /// `fetch_allowed_hosts` rather than the upstream cfg(test) task-local
    /// seam, which this tree does not have.
    #[tokio::test]
    async fn addurl_accepts_gzipped_nzb() {
        let test_state = test_state();
        let mut config = (*test_state.state.config()).clone();
        config.general.fetch_allowed_hosts = vec!["127.0.0.1".into()];
        test_state.state.config.store(Arc::new(config));

        let url = spawn_bytes_server(gzip(SAMPLE_NZB.as_bytes()), "/Url.Show.nzb.gz").await;
        let response = dispatch_post(
            &test_state.state,
            "addurl".into(),
            None,
            None,
            None,
            None,
            Some(url),
            None,
            SabApiRequest::default(),
        )
        .await
        .expect("addurl response")
        .0;
        assert_eq!(
            response["status"],
            serde_json::json!(true),
            "resp={response}"
        );
        assert_eq!(queued_names(&test_state), vec!["Url.Show"]);
    }

    /// Run `addurl` for a loopback `url` and return the only queued job.
    async fn addurl_single_job(url: String) -> NzbJob {
        let test_state = test_state();
        let mut config = (*test_state.state.config()).clone();
        config.general.fetch_allowed_hosts = vec!["127.0.0.1".into()];
        test_state.state.config.store(Arc::new(config));
        let response = dispatch_post(
            &test_state.state,
            "addurl".into(),
            None,
            None,
            None,
            None,
            Some(url.clone()),
            None,
            SabApiRequest::default(),
        )
        .await
        .expect("addurl response")
        .0;
        assert_eq!(
            response["status"],
            serde_json::json!(true),
            "{url}: {response}"
        );
        let mut jobs = test_state.state.queue_manager.get_jobs();
        assert_eq!(jobs.len(), 1, "{url}");
        jobs.remove(0)
    }

    /// #411: the format and the job name come from the parsed URL path, never
    /// from the query string or the fragment.
    #[tokio::test]
    async fn addurl_file_name_comes_from_the_url_path() {
        let plain = || SAMPLE_NZB.as_bytes().to_vec();
        for (body, path, name, password) in [
            (gzip(&plain()), "/Frag.nzb.gz#x", "Frag", None),
            (gzip(&plain()), "/Query.nzb.gz?next=/foo/bar", "Query", None),
            (
                zip_of(&[("Inner.nzb", SAMPLE_NZB.as_bytes())]),
                "/get.zip?path=a/b",
                "Inner",
                None,
            ),
            (plain(), "/Plain.nzb?x=/a.zip", "Plain", None),
            (plain(), "/My%20File.nzb", "My File", None),
            (plain(), "/Enc%7B%7Bpw%7D%7D.nzb", "Enc", Some("pw")),
            (plain(), "/dir%2FSlash.nzb", "Slash", None),
            (plain(), "/Trail.nzb/", "Trail", None),
        ] {
            let job = addurl_single_job(spawn_bytes_server(body, path).await).await;
            assert_eq!(job.name, name, "{path}");
            assert_eq!(job.password.as_deref(), password, "{path}");
        }
    }

    /// #408: a URL without an archive suffix is unpacked according to the
    /// `Content-Disposition` name, whose suffix does not end up in the job.
    #[tokio::test]
    async fn addurl_takes_the_archive_type_from_content_disposition() {
        for (body, headers, name) in [
            (
                gzip(SAMPLE_NZB.as_bytes()),
                "Content-Disposition: attachment; filename=\"Gz; Show.nzb.gz\"\r\n",
                "Gz; Show",
            ),
            (
                bzip2(SAMPLE_NZB.as_bytes()),
                "Content-Disposition: attachment; filename*=UTF-8''Bz%20Show.NZB.BZ2\r\n",
                "Bz Show",
            ),
            (
                zip_of(&[("Inner.nzb", SAMPLE_NZB.as_bytes())]),
                "Content-Disposition: attachment; filename=Pack.zip\r\n",
                "Pack",
            ),
        ] {
            let url = spawn_bytes_server_with_headers(body, "/download?id=1", headers).await;
            assert_eq!(addurl_single_job(url).await.name, name, "{headers}");
        }
    }

    #[test]
    fn fetched_archive_name_prefers_an_archive_url() {
        let pick = |url: &str, disposition| fetched_archive_name(url.to_string(), disposition);
        assert_eq!(pick("a.nzb.gz", Some("b.zip")), "a.nzb.gz");
        assert_eq!(pick("get", Some("b.zip")), "b.zip");
        assert_eq!(pick("get", Some("dir/b.nzb.GZ")), "b.nzb.GZ");
        assert_eq!(pick("get", Some("b.nzb")), "get");
        assert_eq!(pick("get", None), "get");
    }

    /// #408: quoting, escapes and character sets of `Content-Disposition`.
    #[test]
    fn content_disposition_filename_parses_quotes_and_charsets() {
        for (header, expected) in [
            // Quoted values.
            (
                r#"attachment; filename="Show; Part 1.nzb""#,
                Some("Show; Part 1.nzb"),
            ),
            (
                r#"attachment; filename="A \"B; C\" D.nzb"; size=1"#,
                Some(r#"A "B; C" D.nzb"#),
            ),
            (r#"attachment; filename="a\\b.nzb""#, Some(r"a\b.nzb")),
            (
                r#"attachment; filename="C:\dir\b.nzb""#,
                Some(r"C:\dir\b.nzb"),
            ),
            (
                r#"attachment; filename="Show; Part 1.nzb"#,
                Some("Show; Part 1.nzb"),
            ),
            (
                r#"attachment; name="filename=x"; FileName = y.nzb"#,
                Some("y.nzb"),
            ),
            // Character sets.
            (
                "attachment; filename*=ISO-8859-1''caf%E9.nzb",
                Some("caf\u{e9}.nzb"),
            ),
            (
                "attachment; filename*=utf-8'en'caf%C3%A9.nzb",
                Some("caf\u{e9}.nzb"),
            ),
            // `filename*` wins in either order.
            (
                r#"attachment; filename="plain.nzb"; filename*=UTF-8''ext.nzb"#,
                Some("ext.nzb"),
            ),
            (
                r#"attachment; filename*=UTF-8''ext.nzb; filename="plain.nzb""#,
                Some("ext.nzb"),
            ),
            // An unusable `filename*` falls back to `filename`.
            (
                "attachment; filename*=KOI8-R''x%C1.nzb; filename=plain.nzb",
                Some("plain.nzb"),
            ),
            (
                "attachment; filename*=UTF-8''x%FF.nzb; filename=plain.nzb",
                Some("plain.nzb"),
            ),
            (
                "attachment; filename*=UTF-8''x%+1.nzb; filename=plain.nzb",
                Some("plain.nzb"),
            ),
            (
                "attachment; filename*=UTF-8''x%4; filename=plain.nzb",
                Some("plain.nzb"),
            ),
            (
                "attachment; filename*=noquotes.nzb; filename=plain.nzb",
                Some("plain.nzb"),
            ),
            (
                "attachment; filename*=UTF-8''; filename=plain.nzb",
                Some("plain.nzb"),
            ),
            // Nothing usable.
            ("attachment; filename*=KOI8-R''x%C1.nzb", None),
            (r#"attachment; filename="..""#, None),
            (r#"attachment; filename=""#, None),
            ("attachment", None),
            ("", None),
        ] {
            assert_eq!(
                content_disposition_filename(header).as_deref(),
                expected,
                "{header}"
            );
        }
    }

    /// #408: an unusable header falls back to the URL, and a path in the
    /// header is reduced to its last component.
    #[test]
    fn addurl_job_name_handles_bad_and_traversing_dispositions() {
        let url = reqwest::Url::parse("https://indexer.example/get/FromUrl.nzb").unwrap();
        for (header, expected) in [
            ("attachment; filename*=KOI8-R''x%C1.nzb", "FromUrl"),
            (r#"attachment; filename="../../evil.nzb""#, "evil"),
            (r#"attachment; filename="..\..\evil.nzb""#, "evil"),
            ("attachment; filename*=UTF-8''..%2F..%2Fevil.nzb", "evil"),
        ] {
            assert_eq!(addurl_job_name(None, Some(header), &url).0, expected);
        }
    }

    /// #409: an upload is unpacked off the async worker. On this
    /// single-threaded runtime, unpacking inline would starve `other`.
    #[tokio::test]
    async fn unpacking_an_upload_does_not_block_other_tasks() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let started_tx = parking_lot::Mutex::new(Some(started_tx));
        let release_rx = parking_lot::Mutex::new(release_rx);
        crate::nzb_archive::test_hooks::on_extract("addfile-blocking.nzb.gz", move || {
            if let Some(started) = started_tx.lock().take() {
                let _ = started.send(());
            }
            release_rx
                .lock()
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("no other task ran while the archive was unpacked");
        });

        let test_state = test_state();
        let upload = addfile_upload(
            &test_state,
            "addfile-blocking.nzb.gz",
            gzip(SAMPLE_NZB.as_bytes()),
        );
        let other = async {
            started_rx.await.expect("extraction started");
            release_tx.send(()).expect("extraction is waiting");
        };
        let (response, ()) = tokio::join!(upload, other);
        assert_eq!(
            response["status"],
            serde_json::json!(true),
            "resp={response}"
        );
    }

    /// #409: a crash while unpacking is a server fault, not `status: false`.
    #[tokio::test]
    async fn a_failed_unpacking_task_is_an_internal_error() {
        crate::nzb_archive::test_hooks::on_extract("addfile-panics.nzb.gz", || {
            panic!("simulated decoder crash")
        });
        let test_state = test_state();
        let error = dispatch_post(
            &test_state.state,
            "addfile".into(),
            None,
            None,
            None,
            Some(("addfile-panics.nzb.gz".into(), Vec::new())),
            None,
            None,
            SabApiRequest::default(),
        )
        .await
        .expect_err("the task failed");
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// #410: `addurl` unpacks a zip of several NZBs once and enqueues the
    /// unpacked members directly, with the request's options on each job.
    #[tokio::test]
    async fn addurl_unpacks_a_multi_nzb_zip_once() {
        use crate::nzb_archive::test_hooks::count_extractions;
        use std::sync::atomic::Ordering;

        for (archive, nzbname, names) in [
            ("addurl-pack-a.zip", None, ["Once.One", "Once.Two"]),
            ("addurl-pack-b.zip", Some("Chosen"), ["Chosen", "Once.Two"]),
        ] {
            let archive_count = count_extractions(archive);
            let member_counts = ["Once.One.nzb", "Once.Two.nzb"].map(count_extractions);

            let test_state = test_state();
            let mut config = (*test_state.state.config()).clone();
            config.general.fetch_allowed_hosts = vec!["127.0.0.1".into()];
            config.categories.push(CategoryConfig {
                name: "tv".into(),
                ..CategoryConfig::default()
            });
            test_state.state.config.store(Arc::new(config));

            let body = zip_of(&[
                ("Once.One.nzb", SAMPLE_NZB.as_bytes()),
                ("folder/Once.Two.nzb", SAMPLE_NZB.as_bytes()),
            ]);
            let url = spawn_bytes_server(body, &format!("/{archive}")).await;
            let response = dispatch_post(
                &test_state.state,
                "addurl".into(),
                None,
                Some("tv".into()),
                Some("1".into()),
                None,
                Some(url),
                Some("secret".into()),
                SabApiRequest {
                    nzbname: nzbname.map(str::to_string),
                    pp: Some("2".into()),
                    ..SabApiRequest::default()
                },
            )
            .await
            .expect("addurl response")
            .0;
            assert_eq!(
                response["status"],
                serde_json::json!(true),
                "resp={response}"
            );
            assert_eq!(response["nzo_ids"].as_array().map(Vec::len), Some(2));

            assert_eq!(archive_count.load(Ordering::SeqCst), 1, "{archive}");
            for count in member_counts {
                assert_eq!(count.load(Ordering::SeqCst), 0, "{archive} member");
            }
            assert_eq!(queued_names(&test_state), names);
            for job in test_state.state.queue_manager.get_jobs() {
                assert_eq!(job.category, "tv");
                assert_eq!(job.priority, Priority::High);
                assert_eq!(job.password.as_deref(), Some("secret"));
                assert_eq!(job.pp_override, Some(3));
                assert_eq!(job.delete_archives, Some(false));
            }
        }
    }

    /// SABnzbd falls back to the default category when `addfile`/`addurl`
    /// name a category that is not configured, and matches configured
    /// category names case-insensitively.
    #[tokio::test]
    async fn add_with_unknown_category_falls_back_to_default() {
        let test_state = test_state();
        let mut config = (*test_state.state.config()).clone();
        config.categories.push(CategoryConfig {
            name: "tv".into(),
            ..CategoryConfig::default()
        });
        test_state.state.config.store(Arc::new(config));

        assert_eq!(
            addfile_with_category(&test_state, "no-such-cat").await,
            "Default"
        );
        assert_eq!(addfile_with_category(&test_state, "TV").await, "tv");
        assert_eq!(addfile_with_category(&test_state, "*").await, "Default");
    }

    fn config_request(name: &str, value: &str) -> SabApiRequest {
        SabApiRequest {
            mode: Some("config".into()),
            name: Some(name.into()),
            value: Some(value.into()),
            ..SabApiRequest::default()
        }
    }

    /// `mode=config&name=speedlimit` sets the live limit, accepting an
    /// absolute value with an optional K/M/G suffix as SABnzbd does. Values
    /// of 1-100 (or with `%`) are percentages of the maximum bandwidth.
    #[tokio::test]
    async fn config_speedlimit_sets_the_live_limit() {
        let test_state = test_state();
        let qm = &test_state.state.queue_manager;

        for (value, expected) in [
            ("512K", 512 * 1024),
            ("2M", 2 * 1024 * 1024),
            ("1.5M", 1024 * 1024 * 3 / 2),
            ("1048576", 1_048_576),
            ("0", 0),
            ("3M", 3 * 1024 * 1024),
            ("100", 0),
        ] {
            let response = dispatch_mode(
                &test_state.state,
                "config",
                &config_request("speedlimit", value),
            )
            .0;
            assert_eq!(
                response,
                serde_json::json!({ "status": true }),
                "value={value}"
            );
            assert_eq!(qm.get_speed_limit(), expected, "value={value}");
        }

        // RustNZB has no maximum-bandwidth setting, so a partial percentage
        // cannot be applied; report that instead of silently ignoring it.
        qm.set_speed_limit(4096);
        let response = dispatch_mode(
            &test_state.state,
            "config",
            &config_request("speedlimit", "50%"),
        )
        .0;
        assert_eq!(response["status"], serde_json::json!(false));
        assert!(response["error"].is_string());
        assert_eq!(qm.get_speed_limit(), 4096);
    }

    /// Only exactly 0% and 100% mean "no limit"; a larger percentage must
    /// not remove the current limit.
    #[tokio::test]
    async fn config_speedlimit_only_clears_on_exact_zero_or_hundred() {
        let test_state = test_state();
        let qm = &test_state.state.queue_manager;
        let set = |value: &str| {
            dispatch_mode(
                &test_state.state,
                "config",
                &config_request("speedlimit", value),
            )
            .0
        };

        for value in ["150%", "101%", "100.1%", "100.5"] {
            qm.set_speed_limit(4096);
            let response = set(value);
            assert_eq!(response["status"], false, "value={value}");
            assert!(response["error"].is_string(), "value={value}");
            assert_eq!(qm.get_speed_limit(), 4096, "value={value}");
        }
        for value in ["0", "0%", "100", "100%"] {
            qm.set_speed_limit(4096);
            assert_eq!(set(value)["status"], true, "value={value}");
            assert_eq!(qm.get_speed_limit(), 0, "value={value}");
        }
        // A bare 101 is an absolute value in bytes per second.
        assert_eq!(set("101")["status"], true);
        assert_eq!(qm.get_speed_limit(), 101);
    }

    /// `mode=config&name=set_pause&value=<minutes>` is SABnzbd's timed
    /// pause; `value=0` cancels it and resumes.
    #[tokio::test]
    async fn config_set_pause_starts_and_cancels_a_timed_pause() {
        let test_state = test_state();
        let qm = &test_state.state.queue_manager;

        let response = dispatch_mode(
            &test_state.state,
            "config",
            &config_request("set_pause", "5"),
        )
        .0;
        assert_eq!(response, serde_json::json!({ "status": true }));
        assert!(qm.is_paused());
        let remaining = qm.pause_remaining_secs().expect("timed pause");
        assert!((290..=300).contains(&remaining), "remaining={remaining}");

        let response = dispatch_mode(
            &test_state.state,
            "config",
            &config_request("set_pause", "0"),
        )
        .0;
        assert_eq!(response, serde_json::json!({ "status": true }));
        assert!(!qm.is_paused());
        assert_eq!(qm.pause_remaining_secs(), None);
    }

    fn set_config_request(section: &str, keyword: &str, value: &str) -> SabApiRequest {
        SabApiRequest {
            mode: Some("set_config".into()),
            section: Some(section.into()),
            keyword: Some(keyword.into()),
            value: Some(value.into()),
            ..SabApiRequest::default()
        }
    }

    /// Recorded *arr `mode=set_config` shapes.
    ///
    /// Radarr `SabnzbdProxy.SetConfigAsync` posts
    /// `mode=set_config&section=categories&keyword={name}.name&value={name}`
    /// and then `{name}.dir` / `{name}.pp` (Servarr `NzbDrone.Core.Download.Clients.Sabnzbd`).
    /// Sonarr uses the same proxy. `misc.bandwidth_max` is nzb360's speed
    /// write. None of these call a live server; the strings are the request.
    #[tokio::test]
    async fn set_config_category_round_trips_and_misc_maps_to_the_registry() {
        let test_state = test_state();
        let created = handle_set_config(
            &test_state.state,
            &set_config_request("categories", "tv.name", "tv"),
        )
        .await
        .0;
        assert_eq!(created, serde_json::json!({ "status": true }));

        let directory = handle_set_config(
            &test_state.state,
            &set_config_request("categories", "tv.dir", "series"),
        )
        .await
        .0;
        assert_eq!(directory, serde_json::json!({ "status": true }));

        let processing = handle_set_config(
            &test_state.state,
            &set_config_request("categories", "tv.pp", "1"),
        )
        .await
        .0;
        assert_eq!(processing, serde_json::json!({ "status": true }));

        let renamed = handle_set_config(
            &test_state.state,
            &set_config_request("categories", "tv.name", "series-tv"),
        )
        .await
        .0;
        assert_eq!(renamed, serde_json::json!({ "status": true }));

        let category = test_state
            .state
            .config()
            .categories
            .iter()
            .find(|category| category.name == "series-tv")
            .expect("renamed category")
            .clone();
        assert_eq!(
            category.output_dir.as_deref(),
            Some(std::path::Path::new("series"))
        );
        assert_eq!(category.post_processing, 1);

        let shown = dispatch_mode(&test_state.state, "get_config", &SabApiRequest::default()).0;
        let listed = shown["config"]["categories"]
            .as_array()
            .expect("categories")
            .iter()
            .find(|entry| entry["name"] == "series-tv")
            .expect("get_config lists the category");
        assert_eq!(listed["dir"], "series");
        assert_eq!(listed["pp"], "1");

        let speed = handle_set_config(
            &test_state.state,
            &set_config_request("misc", "bandwidth_max", "2M"),
        )
        .await
        .0;
        assert_eq!(speed, serde_json::json!({ "status": true }));
        assert_eq!(
            test_state.state.config().general.speed_limit_bps,
            2 * 1024 * 1024
        );
        assert_eq!(
            test_state.state.queue_manager.get_speed_limit(),
            2 * 1024 * 1024
        );

        let retention = handle_set_config(
            &test_state.state,
            &set_config_request("misc", "history_retention", "14"),
        )
        .await
        .0;
        assert_eq!(retention, serde_json::json!({ "status": true }));
        assert_eq!(
            test_state.state.config().general.history_retention,
            Some(14)
        );
    }

    /// Off-allowlist, sensitive, locked and unsafe category paths come back
    /// as SAB `{status:false, error}` and leave the stored config alone.
    #[tokio::test]
    async fn set_config_refuses_locked_sensitive_and_paths_outside_roots() {
        let test_state = test_state();
        let before = test_state.state.config().general.api_key.clone();

        let refused = handle_set_config(
            &test_state.state,
            &set_config_request("misc", "api_key", "stolen"),
        )
        .await
        .0;
        assert_eq!(refused["status"], serde_json::json!(false));
        assert!(
            refused["error"]
                .as_str()
                .unwrap_or("")
                .contains("allowlist"),
            "{refused}"
        );
        assert_eq!(test_state.state.config().general.api_key, before);

        let sensitive_section = handle_set_config(
            &test_state.state,
            &set_config_request("misc", "host", "0.0.0.0"),
        )
        .await
        .0;
        assert_eq!(sensitive_section["status"], serde_json::json!(false));

        // The allowlist cannot name a sensitive registry key. A sensitive
        // mapping is still refused inside the shared writer.
        let sensitive_direct = super::apply_registry_setting(
            &test_state.state,
            "general.api_key",
            serde_json::json!("stolen"),
        )
        .await;
        let sensitive_message = sensitive_direct.expect_err("sensitive key must be refused");
        assert!(
            sensitive_message.contains("sensitive"),
            "{sensitive_message}"
        );
        assert_eq!(test_state.state.config().general.api_key, before);

        // Allowlisted keys are AuthClass::Normal and have no override
        // variant, so a running process cannot lock them. `dav.enabled` is
        // Normal and is locked by RUSTNZB_DAV_ENABLED. It is not on the
        // allowlist; the shared writer still refuses it before saving.
        let mut extra = crate::nzb_core::overrides::OverrideSet::default();
        extra.set(
            crate::nzb_core::overrides::OverrideValue::DavEnabled(false),
            crate::nzb_core::overrides::OverrideSource::Env("RUSTNZB_DAV_ENABLED"),
        );
        let locked_holder = make_state();
        let locked_state = locked_holder.state.with_extra_overrides_for_test(extra);
        let locked =
            super::apply_registry_setting(&locked_state, "dav.enabled", serde_json::json!(true))
                .await;
        let locked_message = locked.expect_err("locked key must be refused");
        assert!(locked_message.contains("locked"), "{locked_message}");
        assert!(!locked_state.config().dav.enabled);

        let created = handle_set_config(
            &test_state.state,
            &set_config_request("categories", "tv.name", "tv"),
        )
        .await
        .0;
        assert_eq!(created["status"], serde_json::json!(true));

        // Absolute category dirs are a valid shape until RUSTNZB_ALLOWED_ROOTS
        // is set. With roots, a path outside them is refused and not stored.
        let rooted = make_state();
        let rooted_state = rooted.state.with_path_policy_for_test(
            crate::path_policy::ConfigPathPolicy::from_value(Some("/downloads")),
        );
        let made = handle_set_config(
            &rooted_state,
            &set_config_request("categories", "tv.name", "tv"),
        )
        .await
        .0;
        assert_eq!(made["status"], serde_json::json!(true), "{made}");
        let escaped = handle_set_config(
            &rooted_state,
            &set_config_request("categories", "tv.dir", "/etc/passwd"),
        )
        .await
        .0;
        assert_eq!(escaped["status"], serde_json::json!(false), "{escaped}");
        assert!(
            escaped["error"]
                .as_str()
                .unwrap_or("")
                .contains("output_dir"),
            "{escaped}"
        );
        assert!(
            rooted_state
                .config()
                .categories
                .iter()
                .find(|category| category.name == "tv")
                .expect("category")
                .output_dir
                .is_none(),
            "out-of-roots category dir must not be stored"
        );
        assert!(
            test_state
                .state
                .config()
                .categories
                .iter()
                .find(|category| category.name == "tv")
                .expect("category")
                .output_dir
                .is_none(),
            "unsafe category dir must not be stored"
        );
        let traversal = handle_set_config(
            &test_state.state,
            &set_config_request("categories", "tv.dir", "../outside"),
        )
        .await
        .0;
        assert_eq!(traversal["status"], serde_json::json!(false), "{traversal}");
    }

    /// `mode=config` without a setter keeps returning the configuration;
    /// unknown setters are reported as not implemented, not ignored.
    #[tokio::test]
    async fn config_without_setter_still_returns_configuration() {
        let test_state = test_state();
        let config = dispatch_mode(&test_state.state, "config", &SabApiRequest::default()).0;
        assert!(config["config"]["categories"].is_array());

        let unknown = dispatch_mode(
            &test_state.state,
            "config",
            &config_request("no_such_setter", "1"),
        )
        .0;
        assert_eq!(unknown["status"], serde_json::json!(false));
    }

    /// SABnzbd's `mode=pause` pauses the whole queue and cancels any
    /// scheduled resume (`_api_pause` calls `plan_resume(0)`); a `value`
    /// that is not a job id must not turn it into a no-op.
    #[tokio::test]
    async fn pause_with_non_job_value_pauses_all_and_cancels_timed_resume() {
        let test_state = test_state();
        let qm = &test_state.state.queue_manager;
        qm.pause_for(600);
        qm.resume_all();
        assert!(!qm.is_paused());

        let req = SabApiRequest {
            value: Some("30".into()),
            ..SabApiRequest::default()
        };
        let response = dispatch_mode(&test_state.state, "pause", &req).0;
        assert_eq!(response["status"], serde_json::json!(true));
        assert!(qm.is_paused());

        qm.pause_for(600);
        let response = dispatch_mode(&test_state.state, "pause", &SabApiRequest::default()).0;
        assert_eq!(response["status"], serde_json::json!(true));
        assert_eq!(qm.pause_remaining_secs(), None);
        assert!(qm.is_paused());
    }

    fn assert_real_gigabytes(value: &serde_json::Value, field: &str) {
        let gigabytes: f64 = value[field]
            .as_str()
            .unwrap_or_else(|| panic!("{field} is a string"))
            .parse()
            .unwrap_or_else(|_| panic!("{field} is numeric"));
        assert!(gigabytes > 0.0, "{field} should report real disk space");
    }

    /// queue and fullstatus must report real free/total space for the
    /// incomplete (1) and complete (2) directories, not hardcoded zeros.
    #[tokio::test]
    async fn queue_and_fullstatus_report_real_disk_space() {
        let test_state = test_state();
        let queue = dispatch_mode(&test_state.state, "queue", &SabApiRequest::default()).0;
        let fullstatus =
            dispatch_mode(&test_state.state, "fullstatus", &SabApiRequest::default()).0;
        for section in [&queue["queue"], &fullstatus["status"]] {
            for field in [
                "diskspace1",
                "diskspace2",
                "diskspacetotal1",
                "diskspacetotal2",
            ] {
                assert_real_gigabytes(section, field);
            }
            assert_ne!(section["diskspace1_norm"], "0 B");
            assert_ne!(section["diskspace2_norm"], "0 B");
        }
    }

    /// fullstatus reports uptime since start in SABnzbd's `calc_age` form
    /// and lists the configured servers.
    #[tokio::test]
    async fn fullstatus_reports_uptime_and_configured_servers() {
        let mut test_state = test_state();
        test_state.state.started_at -= std::time::Duration::from_secs(2 * 3600 + 120);
        let mut config = (*test_state.state.config()).clone();
        let mut server = crate::nzb_core::config::ServerConfig::new("srv-1", "news.example.com");
        server.name = "Primary".into();
        server.connections = 12;
        config.servers = vec![server];
        test_state.state.config.store(Arc::new(config));

        let status = dispatch_mode(&test_state.state, "fullstatus", &SabApiRequest::default()).0;
        let status = &status["status"];
        assert_eq!(status["uptime"], "2h");
        let servers = status["servers"].as_array().expect("servers array");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["servername"], "Primary");
        assert_eq!(servers[0]["servertotalconn"], 12);
        assert_eq!(servers[0]["serveractive"], true);
    }

    /// Each fullstatus server entry has SABnzbd's keys and JSON types:
    /// 0/1 for `serverssl` and `serveroptional`, a boolean `serveractive`.
    #[tokio::test]
    async fn fullstatus_server_entries_have_sabnzbd_shape() {
        let test_state = test_state();
        let mut config = (*test_state.state.config()).clone();
        let mut first = crate::nzb_core::config::ServerConfig::new("srv-1", "news.example.com");
        first.name = "Primary".into();
        first.connections = 12;
        first.ssl = true;
        first.optional = false;
        first.enabled = true;
        first.priority = 0;
        let mut second = first.clone();
        second.id = "srv-2".into();
        second.name = "Backup".into();
        second.ssl = false;
        second.optional = true;
        second.enabled = false;
        second.priority = 1;
        config.servers = vec![first, second];
        test_state.state.config.store(Arc::new(config));

        let status = dispatch_mode(&test_state.state, "fullstatus", &SabApiRequest::default()).0;
        let entry = |name: &str, ssl: u8, active: bool, priority: u8, optional: u8| {
            serde_json::json!({
                "servername": name,
                "serveractive": active,
                "serveractiveconn": 0,
                "servertotalconn": 12,
                "serverconnections": [],
                "serverssl": ssl,
                "serversslinfo": "",
                "serveripaddress": null,
                "servercanonname": null,
                "serverwarning": "",
                "servererror": "",
                "serverpriority": priority,
                "serveroptional": optional,
                "serverbps": "0 ",
            })
        };
        assert_eq!(
            status["status"]["servers"],
            serde_json::json!([
                entry("Primary", 1, true, 0, 0),
                entry("Backup", 0, false, 1, 1),
            ])
        );
    }

    /// `serveractive` and `servererror` follow each server's live health.
    #[test]
    fn fullstatus_server_entries_report_live_health() {
        let server = |id: &str| crate::nzb_core::config::ServerConfig::new(id, "news.example.com");
        let ids = ["healthy", "disabled", "auth", "cooling", "recovered"];
        let mut servers: Vec<_> = ids.iter().map(|id| server(id)).collect();
        servers[1].enabled = false;
        let failed = |available: bool, error: &str| ServerHealthSnapshot {
            available,
            error: Some(error.into()),
        };
        let health = vec![
            ("disabled".into(), failed(false, "Connection failed")),
            ("auth".into(), failed(false, "Authentication failed")),
            ("cooling".into(), failed(false, "Service unavailable")),
            ("recovered".into(), ServerHealthSnapshot::default()),
        ];

        let entries = sab_server_entries(&servers, &[], &health);
        let live: Vec<_> = entries
            .iter()
            .map(|entry| (entry["serveractive"].clone(), entry["servererror"].clone()))
            .collect();
        let expected =
            |active: bool, error: &str| (serde_json::json!(active), serde_json::json!(error));
        assert_eq!(
            live,
            [
                expected(true, ""),
                expected(false, ""),
                expected(false, "Authentication failed"),
                expected(false, "Service unavailable"),
                expected(true, ""),
            ]
        );
    }

    #[test]
    fn sab_age_matches_sabnzbd_calc_age() {
        assert_eq!(format_sab_age(0), "0m");
        assert_eq!(format_sab_age(3599), "59m");
        assert_eq!(format_sab_age(3600), "1h");
        assert_eq!(format_sab_age(2 * 86_400 + 5), "2d");
    }

    /// Run a multipart `mode=addfile` with `query` as the query string and
    /// `fields` as extra text fields, returning the queued job.
    async fn addfile_multipart(query: SabApiRequest, fields: &[(&str, &str)]) -> NzbJob {
        let TestState { state, _tempdir } = test_state();
        let state = Arc::new(state);
        let boundary = "sabboundary";
        let mut body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"mode\"\r\n\r\naddfile\r\n"
        );
        for (name, value) in fields {
            body.push_str(&format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            ));
        }
        body.push_str(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"name\"; filename=\"upload.nzb\"\r\nContent-Type: application/x-nzb\r\n\r\n{SAMPLE_NZB}\r\n--{boundary}--\r\n"
        ));
        let query = SabApiRequest {
            apikey: Some("contract-api-key".into()),
            ..query
        };
        let request = Request::builder()
            .method("POST")
            .uri("/sabnzbd/api")
            .header(
                CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(axum::body::Body::from(body))
            .expect("build request");
        let response = h_sabnzbd_api_post(State(state.clone()), Query(query), request)
            .await
            .expect("addfile over multipart")
            .into_response();
        let value = json_body(response).await;
        assert_eq!(value["status"], serde_json::json!(true), "resp={value}");
        let mut jobs = state.queue_manager.get_jobs();
        assert_eq!(jobs.len(), 1);
        jobs.remove(0)
    }

    /// SABnzbd's `pp` (0-3) overrides the category's post-processing for
    /// the added job; `script` is accepted and ignored.
    #[tokio::test]
    async fn addfile_applies_pp_override_and_ignores_script() {
        let from_query = addfile_multipart(
            SabApiRequest {
                pp: Some("1".into()),
                ..SabApiRequest::default()
            },
            &[("script", "Notify.py")],
        )
        .await;
        assert_eq!(from_query.pp_override, Some(1));

        let from_field = addfile_multipart(SabApiRequest::default(), &[("pp", "0")]).await;
        assert_eq!(from_field.pp_override, Some(0));

        // SABnzbd's cumulative 2 (+repair/unpack) is RustNZB's 3.
        let repair_unpack = addfile_multipart(SabApiRequest::default(), &[("pp", "2")]).await;
        assert_eq!(repair_unpack.pp_override, Some(3));
        // ... but without SABnzbd's "+Delete": the archives are kept.
        assert_eq!(repair_unpack.delete_archives, Some(false));

        let repair_unpack_delete =
            addfile_multipart(SabApiRequest::default(), &[("pp", "3")]).await;
        assert_eq!(repair_unpack_delete.pp_override, Some(3));
        assert_eq!(repair_unpack_delete.delete_archives, Some(true));
        assert_eq!(from_query.delete_archives, None);

        let invalid = addfile_multipart(SabApiRequest::default(), &[("pp", "7")]).await;
        assert_eq!(invalid.pp_override, None);
        assert_eq!(invalid.delete_archives, None);

        let absent = addfile_multipart(SabApiRequest::default(), &[]).await;
        assert_eq!(absent.pp_override, None);
    }

    /// `mode=server_stats` has its own shape in SABnzbd
    /// (`api.py::_api_server_stats`): byte totals plus a per-server map, not
    /// the fullstatus envelope.
    #[tokio::test]
    async fn server_stats_uses_sabnzbd_shape() {
        let test_state = test_state();
        let mut config = (*test_state.state.config()).clone();
        let mut server = crate::nzb_core::config::ServerConfig::new("srv-1", "news.example.com");
        server.name = "Primary".into();
        config.servers = vec![server];
        test_state.state.config.store(Arc::new(config));

        let mut entry = history_entry("stats-job", "Stats Job", "tv", JobStatus::Completed, 60);
        entry.server_stats = vec![ServerArticleStats {
            server_id: "srv-1".into(),
            server_name: "Primary".into(),
            articles_downloaded: 9,
            articles_failed: 1,
            bytes_downloaded: 4096,
        }];
        test_state
            .state
            .queue_manager
            .with_db(|database| database.history_insert(&entry).expect("insert history"));

        let stats = dispatch_mode(&test_state.state, "server_stats", &SabApiRequest::default()).0;
        assert!(
            stats.get("status").is_none(),
            "not the fullstatus envelope: {stats}"
        );
        for field in ["total", "month", "week", "day"] {
            assert_eq!(stats[field], 4096, "{field}");
        }
        let primary = &stats["servers"]["Primary"];
        for field in ["total", "month", "week", "day"] {
            assert_eq!(primary[field], 4096, "Primary.{field}");
        }
        assert!(primary["daily"].is_object());
        assert_eq!(primary["articles_tried"], serde_json::json!({}));
        assert_eq!(primary["articles_success"], serde_json::json!({}));
        sab_contract::assert_matches_golden(stats, &sab_contract::golden(SERVER_STATS_GOLDEN));
    }

    #[tokio::test]
    async fn server_stats_without_history_matches_golden() {
        let test_state = test_state();
        let mut config = (*test_state.state.config()).clone();
        let mut server = crate::nzb_core::config::ServerConfig::new("srv-1", "news.example.com");
        server.name = "Primary".into();
        config.servers = vec![server];
        test_state.state.config.store(Arc::new(config));

        let stats = dispatch_mode(&test_state.state, "server_stats", &SabApiRequest::default()).0;
        sab_contract::assert_matches_golden(stats, &sab_contract::golden(SERVER_STATS_GOLDEN));
    }

    /// `mode=warnings` is a real SABnzbd mode (`api.py::_api_warnings`);
    /// it must answer with a `warnings` list, consistent with fullstatus,
    /// and `name=clear` must succeed.
    #[tokio::test]
    async fn warnings_mode_matches_fullstatus_warnings() {
        let test_state = test_state();
        let warnings = dispatch_mode(&test_state.state, "warnings", &SabApiRequest::default()).0;
        let fullstatus =
            dispatch_mode(&test_state.state, "fullstatus", &SabApiRequest::default()).0;
        assert!(warnings["warnings"].is_array(), "resp={warnings}");
        assert_eq!(warnings["warnings"], fullstatus["status"]["warnings"]);

        let clear = SabApiRequest {
            name: Some("clear".into()),
            ..SabApiRequest::default()
        };
        let cleared = dispatch_mode(&test_state.state, "warnings", &clear).0;
        assert_eq!(cleared, serde_json::json!({ "status": true }));
    }

    /// SABnzbd lists warnings for no name or `show`, clears them for
    /// `clear`, and refuses any other name without touching them.
    #[tokio::test]
    async fn warnings_mode_refuses_unknown_names() {
        let test_state = test_state();
        let subscriber = tracing_subscriber::registry()
            .with(LogBufferLayer::new(test_state.state.log_buffer.clone()));
        tracing::dispatcher::with_default(&tracing::Dispatch::new(subscriber), || {
            tracing::warn!("a problem");
        });
        let call = |name: Option<&str>| {
            let req = SabApiRequest {
                name: name.map(Into::into),
                ..SabApiRequest::default()
            };
            dispatch_mode(&test_state.state, "warnings", &req).0
        };

        assert_eq!(
            call(Some("anything")),
            serde_json::json!({ "status": false, "error": "not implemented" })
        );
        for name in [None, Some(""), Some("show")] {
            let list = call(name);
            assert_eq!(list["warnings"][0]["text"], "a problem", "name={name:?}");
        }
        assert_eq!(call(Some("clear")), serde_json::json!({ "status": true }));
        assert_eq!(call(None)["warnings"], serde_json::json!([]));
    }

    /// `change_complete_action` takes `script_<name>` from the scripts
    /// directory, reports it as `finishaction`, refuses power actions, and an
    /// empty value clears it (both the mode and the `queue` sub-command).
    #[tokio::test]
    async fn change_complete_action_sets_and_reports_queue_script() {
        let test_state = test_state();
        let scripts = tempfile::tempdir().expect("scripts tempdir");
        std::fs::write(scripts.path().join("done.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        test_state.state.queue_manager.set_postproc_scripts(
            Some(scripts.path().to_path_buf()),
            None,
            None,
            5,
            4096,
        );
        let with_value = |value: &str| SabApiRequest {
            value: Some(value.into()),
            ..SabApiRequest::default()
        };

        let refused = dispatch_mode(
            &test_state.state,
            "change_complete_action",
            &with_value("shutdown_pc"),
        )
        .0;
        assert_eq!(refused["status"], false, "resp={refused}");
        let accepted = dispatch_mode(
            &test_state.state,
            "change_complete_action",
            &with_value("script_done.sh"),
        )
        .0;
        assert_eq!(accepted, serde_json::json!({ "status": true }));
        let fullstatus =
            dispatch_mode(&test_state.state, "fullstatus", &SabApiRequest::default()).0;
        assert_eq!(fullstatus["status"]["finishaction"], "script_done.sh");

        let cleared = SabApiRequest {
            name: Some("change_complete_action".into()),
            ..with_value("")
        };
        let queue = dispatch_mode(&test_state.state, "queue", &cleared).0;
        assert_eq!(queue, serde_json::json!({ "status": true }));
        let fullstatus =
            dispatch_mode(&test_state.state, "fullstatus", &SabApiRequest::default()).0;
        assert!(
            fullstatus["status"]["finishaction"].is_null(),
            "resp={fullstatus}"
        );
    }

    /// Logged WARN and ERROR events are listed (newest first) with SAB's
    /// `type`/`text`/`time` shape, INFO is not, and `name=clear` dismisses
    /// what was logged so far while later warnings are reported again.
    #[tokio::test]
    async fn warnings_mode_lists_logged_warnings_until_cleared() {
        let test_state = test_state();
        let subscriber = tracing_subscriber::registry()
            .with(LogBufferLayer::new(test_state.state.log_buffer.clone()));
        let dispatch = tracing::Dispatch::new(subscriber);
        tracing::dispatcher::with_default(&dispatch, || {
            tracing::info!("routine progress");
            tracing::warn!("first problem");
            tracing::error!("second problem");
        });

        let list = dispatch_mode(&test_state.state, "warnings", &SabApiRequest::default()).0;
        let warnings = list["warnings"].as_array().expect("warnings list");
        assert_eq!(warnings.len(), 2, "resp={list}");
        assert_eq!(warnings[0]["type"], "ERROR");
        assert_eq!(warnings[0]["text"], "second problem");
        assert!(warnings[0]["origin"].is_string(), "resp={list}");
        assert_eq!(warnings[1]["type"], "WARNING");
        assert_eq!(warnings[1]["text"], "first problem");
        assert!(warnings[1]["time"].as_i64().is_some(), "resp={list}");
        assert!(warnings[1]["origin"].is_string(), "resp={list}");

        let clear = SabApiRequest {
            name: Some("clear".into()),
            ..SabApiRequest::default()
        };
        let cleared = dispatch_mode(&test_state.state, "warnings", &clear).0;
        assert_eq!(cleared, serde_json::json!({ "status": true }));
        let after_clear = dispatch_mode(&test_state.state, "warnings", &SabApiRequest::default()).0;
        assert_eq!(after_clear["warnings"], serde_json::json!([]));
        let queue = dispatch_mode(&test_state.state, "queue", &SabApiRequest::default()).0;
        assert_eq!(queue["queue"]["have_warnings"], "0");

        tracing::dispatcher::with_default(&dispatch, || {
            tracing::warn!("third problem");
        });
        let relisted = dispatch_mode(&test_state.state, "warnings", &SabApiRequest::default()).0;
        assert_eq!(relisted["warnings"][0]["text"], "third problem");
        assert_eq!(relisted["warnings"].as_array().unwrap().len(), 1);
    }

    /// SABnzbd's real `_api_queue_delete` accepts a comma-separated `value`
    /// list, removing every matching job in one call.
    #[tokio::test]
    async fn queue_delete_removes_multiple_comma_separated_ids() {
        let test_state = test_state();
        add_live_job(&test_state, "multi-delete-one");
        add_live_job(&test_state, "multi-delete-two");

        let req = SabApiRequest {
            value: Some("multi-delete-one,multi-delete-two".into()),
            ..SabApiRequest::default()
        };
        let response = handle_queue_delete(&test_state.state, &req).0;
        assert_eq!(response["status"], serde_json::json!(true));

        let remaining = test_state.state.queue_manager.get_jobs();
        assert!(
            remaining
                .iter()
                .all(|job| job.id != "multi-delete-one" && job.id != "multi-delete-two")
        );
    }

    fn insert_history_fixture(test_state: &TestState, id: &str, output_dir: std::path::PathBuf) {
        let entry = HistoryEntry {
            client_removal: None,
            id: id.into(),
            name: id.into(),
            category: "tv".into(),
            status: JobStatus::Completed,
            total_bytes: 10_000,
            downloaded_bytes: 10_000,
            added_at: chrono::Utc::now() - chrono::Duration::seconds(20),
            completed_at: chrono::Utc::now(),
            download_time_secs: Some(1.0),
            output_dir,
            stages: Vec::new(),
            error_message: None,
            failure_code: None,
            post_processing: None,
            delete_archives: None,
            server_stats: Vec::new(),
            nzb_data: None,
            retry_data: None,
            par2_volumes_fetched: None,
            par2_volumes_available: None,
        };
        test_state.state.queue_manager.with_db(|database| {
            database
                .history_insert(&entry)
                .expect("insert history fixture")
        });
    }

    /// SABnzbd 5.0.4 deletes files only for failed jobs, so `del_files=1` on a
    /// completed entry's id leaves the finished download alone.
    #[tokio::test]
    async fn history_delete_with_del_files_keeps_completed_output_directory() {
        let test_state = test_state();
        let output_dir = test_state
            .state
            .config()
            .general
            .complete_dir
            .join("tv")
            .join("del-files-job");
        std::fs::create_dir_all(&output_dir).expect("create fixture output dir");
        std::fs::write(output_dir.join("file.mkv"), b"data").expect("write fixture file");
        insert_history_fixture(&test_state, "del-files-job", output_dir.clone());

        let req = SabApiRequest {
            value: Some("del-files-job".into()),
            del_files: Some("1".into()),
            ..SabApiRequest::default()
        };
        let response = handle_history_delete(&test_state.state, &req).0;
        assert_eq!(response["status"], serde_json::json!(true));
        assert!(
            output_dir.join("file.mkv").is_file(),
            "completed output survives"
        );
    }

    /// A partial download left in `incomplete/` by an older version must be
    /// freed when its history entry is deleted, with or without `del_files`.
    #[tokio::test]
    async fn history_delete_removes_retained_incomplete_work_dir() {
        let test_state = test_state();
        set_keep_history_on_arr_delete(&test_state, false).await;
        let incomplete = test_state.state.queue_manager.incomplete_dir();
        for (id, del_files) in [("sab-failed-keep", None), ("sab-failed-del", Some("1"))] {
            insert_history_status(&test_state, id, JobStatus::Failed, 10);
            let work_dir = incomplete.join(id);
            std::fs::create_dir_all(&work_dir).expect("create retained work dir");
            std::fs::write(work_dir.join("partial.rar"), b"partial").expect("write partial");

            let req = SabApiRequest {
                value: Some(id.into()),
                del_files: del_files.map(Into::into),
                ..SabApiRequest::default()
            };
            let response = handle_history_delete(&test_state.state, &req).0;
            assert_eq!(response["status"], serde_json::json!(true));
            assert!(
                !work_dir.exists(),
                "{id}: retained work dir must be removed"
            );
        }
        assert!(incomplete.is_dir(), "the incomplete root itself is kept");
    }

    fn insert_history_status(test_state: &TestState, id: &str, status: JobStatus, age_secs: i64) {
        let mut entry = history_entry(id, id, "tv", status, age_secs);
        entry.output_dir = test_state.state.config().general.complete_dir.join(id);
        test_state
            .state
            .queue_manager
            .with_db(|database| database.history_insert(&entry).expect("insert history"));
    }

    fn history_ids(test_state: &TestState) -> Vec<String> {
        let mut ids: Vec<String> = test_state
            .state
            .queue_manager
            .history_list(i64::MAX as usize)
            .expect("list history")
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        ids.sort();
        ids
    }

    /// A Failed entry and a Completed entry (a retry of the same release) share
    /// one output directory. Clearing failed history with `del_files=1` must
    /// not remove the completed payload.
    #[tokio::test]
    async fn history_delete_failed_keeps_directory_shared_with_completed_entry() {
        let test_state = test_state();
        set_keep_history_on_arr_delete(&test_state, false).await;
        let shared = test_state
            .state
            .config()
            .general
            .complete_dir
            .join("tv")
            .join("same-release");
        std::fs::create_dir_all(&shared).expect("create shared output dir");
        std::fs::write(shared.join("file.mkv"), b"payload").expect("write payload");

        let mut failed = history_entry("job-failed", "same-release", "tv", JobStatus::Failed, 2);
        failed.output_dir = shared.clone();
        let mut completed =
            history_entry("job-done", "same-release", "tv", JobStatus::Completed, 1);
        completed.output_dir = shared.clone();
        test_state.state.queue_manager.with_db(|database| {
            database.history_insert(&failed).expect("insert failed");
            database
                .history_insert(&completed)
                .expect("insert completed");
        });

        let response = handle_history_delete(
            &test_state.state,
            &SabApiRequest {
                value: Some("failed".into()),
                del_files: Some("1".into()),
                ..SabApiRequest::default()
            },
        )
        .0;
        assert_eq!(response["status"], serde_json::json!(true));
        assert!(
            shared.join("file.mkv").is_file(),
            "completed payload survives"
        );
        assert_eq!(history_ids(&test_state), vec!["job-done".to_string()]);
    }

    /// Insert a history row whose output directory holds one file, and return
    /// that file. Entries given the same `dir` share the directory.
    fn insert_history_with_payload(
        test_state: &TestState,
        id: &str,
        name: &str,
        status: JobStatus,
        dir: &str,
    ) -> std::path::PathBuf {
        let mut entry = history_entry(id, name, "tv", status, 1);
        entry.output_dir = test_state
            .state
            .config()
            .general
            .complete_dir
            .join("tv")
            .join(dir);
        std::fs::create_dir_all(&entry.output_dir).expect("create output dir");
        let payload = entry.output_dir.join("file.mkv");
        std::fs::write(&payload, b"payload").expect("write payload");
        test_state
            .state
            .queue_manager
            .with_db(|database| database.history_insert(&entry).expect("insert history"));
        payload
    }

    fn delete_history_with_files(
        test_state: &TestState,
        value: &str,
        search: Option<&str>,
    ) -> serde_json::Value {
        let req = SabApiRequest {
            name: Some("delete".into()),
            value: Some(value.into()),
            search: search.map(Into::into),
            del_files: Some("1".into()),
            ..SabApiRequest::default()
        };
        dispatch_mode(&test_state.state, "history", &req).0
    }

    /// Whether the entry was removed for the *arrs: its row is gone, or with
    /// `keep_rows` it is still there and marked. The mark's `files_deleted`
    /// comes with it.
    fn history_removal(test_state: &TestState, id: &str, keep_rows: bool) -> (bool, Option<bool>) {
        let row = test_state
            .state
            .queue_manager
            .history_get(id)
            .expect("read history");
        if !keep_rows {
            return (row.is_none(), None);
        }
        let removal = row.expect("the row is kept").client_removal;
        (
            removal.is_some(),
            removal.map(|removal| removal.files_deleted),
        )
    }

    /// `del_files=1` on a bulk clear deletes the files of failed jobs only,
    /// and each kept row says whether its own files went.
    #[tokio::test]
    async fn bulk_history_delete_with_del_files_keeps_completed_output() {
        for keep_rows in [true, false] {
            for (value, failed_removed, completed_removed) in [
                ("all", true, true),
                ("completed", false, true),
                ("failed", true, false),
            ] {
                let case = format!("value={value} keep_rows={keep_rows}");
                let test_state = test_state();
                set_keep_history_on_arr_delete(&test_state, keep_rows).await;
                let done = insert_history_with_payload(
                    &test_state,
                    "job-done",
                    "done",
                    JobStatus::Completed,
                    "done",
                );
                let failed = insert_history_with_payload(
                    &test_state,
                    "job-failed",
                    "failed",
                    JobStatus::Failed,
                    "failed",
                );

                let response = delete_history_with_files(&test_state, value, None);
                assert_eq!(response["status"], serde_json::json!(true), "{case}");
                assert!(done.is_file(), "{case}: completed output survives");
                assert_eq!(failed.exists(), !failed_removed, "{case}: failed output");
                assert_eq!(
                    history_removal(&test_state, "job-done", keep_rows),
                    (
                        completed_removed,
                        (keep_rows && completed_removed).then_some(false)
                    ),
                    "{case}: completed row"
                );
                assert_eq!(
                    history_removal(&test_state, "job-failed", keep_rows),
                    (
                        failed_removed,
                        (keep_rows && failed_removed).then_some(true)
                    ),
                    "{case}: failed row"
                );
            }
        }
    }

    /// A failed and a completed entry share one directory. Whichever way the
    /// failed one is deleted, even with the completed one, the payload stays.
    #[tokio::test]
    async fn history_delete_keeps_directory_shared_with_a_removed_completed_entry() {
        for keep_rows in [true, false] {
            for value in ["all", "failed", "job-failed", "job-failed,job-done"] {
                let case = format!("value={value} keep_rows={keep_rows}");
                let test_state = test_state();
                set_keep_history_on_arr_delete(&test_state, keep_rows).await;
                insert_history_with_payload(
                    &test_state,
                    "job-failed",
                    "same-release",
                    JobStatus::Failed,
                    "same-release",
                );
                let payload = insert_history_with_payload(
                    &test_state,
                    "job-done",
                    "same-release",
                    JobStatus::Completed,
                    "same-release",
                );

                let response = delete_history_with_files(&test_state, value, None);
                assert_eq!(response["status"], serde_json::json!(true), "{case}");
                assert!(payload.is_file(), "{case}: completed payload survives");
                assert!(
                    history_removal(&test_state, "job-failed", keep_rows).0,
                    "{case}: failed row"
                );
            }
        }
    }

    /// A completed row an *arr removed earlier is hidden from later deletes
    /// but kept, files and all, so it still protects a shared directory.
    #[tokio::test]
    async fn history_delete_keeps_directory_shared_with_a_hidden_completed_entry() {
        let test_state = test_state();
        insert_history_with_payload(
            &test_state,
            "job-failed",
            "same-release",
            JobStatus::Failed,
            "same-release",
        );
        let payload = insert_history_with_payload(
            &test_state,
            "job-done",
            "same-release",
            JobStatus::Completed,
            "same-release",
        );

        for value in ["job-done", "job-failed"] {
            let response = delete_history_with_files(&test_state, value, None);
            assert_eq!(response["status"], serde_json::json!(true), "value={value}");
            assert!(payload.is_file(), "value={value}: completed payload");
        }
    }

    /// `search` narrows every bulk value by job name, for rows and files
    /// alike; without a match nothing is touched. `all` with `keep_rows` off
    /// must not clear the whole table.
    #[tokio::test]
    async fn bulk_history_delete_respects_search() {
        let jobs = [
            ("show-done", "Show.One", JobStatus::Completed),
            ("show-failed", "Show.Two", JobStatus::Failed),
            ("film-done", "Film.One", JobStatus::Completed),
            ("film-failed", "Film.Two", JobStatus::Failed),
        ];
        let everything = ["show-done", "show-failed", "film-done", "film-failed"];
        for keep_rows in [true, false] {
            for (value, search, expected) in [
                ("all", "show", &["show-done", "show-failed"][..]),
                ("failed", "show", &["show-failed"][..]),
                ("completed", "SHOW", &["show-done"][..]),
                ("all", "missing", &[][..]),
                ("failed", "missing", &[][..]),
                ("completed", "missing", &[][..]),
                // Every NZB name ends in `.nzb`; only the job name counts.
                ("all", "nzb", &[][..]),
                ("failed", "nzb", &[][..]),
                ("completed", "nzb", &[][..]),
                // An empty search is no search.
                ("all", "", &everything[..]),
                ("failed", "", &["show-failed", "film-failed"][..]),
                ("completed", "", &["show-done", "film-done"][..]),
            ] {
                let case = format!("value={value} search={search:?} keep_rows={keep_rows}");
                let test_state = test_state();
                set_keep_history_on_arr_delete(&test_state, keep_rows).await;
                let payloads: Vec<_> = jobs
                    .iter()
                    .map(|(id, name, status)| {
                        insert_history_with_payload(&test_state, id, name, *status, id)
                    })
                    .collect();

                let response = delete_history_with_files(&test_state, value, Some(search));
                assert_eq!(response["status"], serde_json::json!(true), "{case}");
                for ((id, _, status), payload) in jobs.iter().zip(&payloads) {
                    let selected = expected.contains(id);
                    let deleted = selected && *status == JobStatus::Failed;
                    assert_eq!(
                        history_removal(&test_state, id, keep_rows),
                        (selected, (keep_rows && selected).then_some(deleted)),
                        "{case}: row {id}"
                    );
                    assert_eq!(payload.exists(), !deleted, "{case}: files of {id}");
                }
            }
        }
    }

    /// SABnzbd ignores `search` when `value` names ids.
    #[tokio::test]
    async fn history_delete_by_id_ignores_search() {
        for keep_rows in [true, false] {
            let test_state = test_state();
            set_keep_history_on_arr_delete(&test_state, keep_rows).await;
            let failed = insert_history_with_payload(
                &test_state,
                "job-failed",
                "failed",
                JobStatus::Failed,
                "failed",
            );
            let response = delete_history_with_files(&test_state, "job-failed", Some("missing"));
            assert_eq!(response["status"], serde_json::json!(true));
            assert!(history_removal(&test_state, "job-failed", keep_rows).0);
            assert!(!failed.exists());
        }
    }

    /// `mode=config&name=set_pause` with a value past chrono's range must clamp
    /// instead of panicking, and still pause.
    #[tokio::test]
    async fn config_set_pause_clamps_huge_duration() {
        let test_state = test_state();
        let response = dispatch_mode(
            &test_state.state,
            "config",
            &config_request("set_pause", &u64::MAX.to_string()),
        )
        .0;
        assert_eq!(response, serde_json::json!({ "status": true }));
        let qm = &test_state.state.queue_manager;
        assert!(qm.is_paused());
        let remaining = qm.pause_remaining_secs().expect("timed pause");
        assert!(
            (364 * 86_400..365 * 86_400).contains(&remaining),
            "remaining={remaining}"
        );
    }

    /// SABnzbd's `_api_history_delete` accepts `value=failed` and
    /// `value=completed` to clear every entry with that status.
    #[tokio::test]
    async fn history_delete_by_status_removes_only_matching_entries() {
        for (value, kept) in [("failed", "job-done"), ("completed", "job-failed")] {
            let test_state = test_state();
            set_keep_history_on_arr_delete(&test_state, false).await;
            insert_history_status(&test_state, "job-done", JobStatus::Completed, 1);
            insert_history_status(&test_state, "job-failed", JobStatus::Failed, 2);

            let req = SabApiRequest {
                value: Some(value.into()),
                ..SabApiRequest::default()
            };
            let response = handle_history_delete(&test_state.state, &req).0;
            assert_eq!(response["status"], serde_json::json!(true), "value={value}");
            assert_eq!(
                history_ids(&test_state),
                vec![kept.to_string()],
                "value={value}"
            );
        }
    }

    /// `mode=delete` and `mode=retry` must find history entries beyond the
    /// most recent 1000.
    #[tokio::test]
    async fn delete_and_retry_find_history_entries_older_than_the_newest_thousand() {
        let test_state = test_state();
        insert_history_status(&test_state, "oldest-failed", JobStatus::Failed, 100_000);
        for index in 0..1000 {
            insert_history_status(
                &test_state,
                &format!("newer-{index:04}"),
                JobStatus::Completed,
                index,
            );
        }

        let retry = handle_retry(
            &test_state.state,
            &SabApiRequest {
                value: Some("SABnzbd_nzo_oldest-faile".into()),
                ..SabApiRequest::default()
            },
        )
        .0;
        assert_ne!(retry["error"], "History job not found", "retry={retry}");

        let delete = handle_delete(
            &test_state.state,
            &SabApiRequest {
                value: Some("SABnzbd_nzo_oldest-faile".into()),
                ..SabApiRequest::default()
            },
        )
        .0;
        assert_eq!(delete["status"], serde_json::json!(true));
        assert!(!history_ids(&test_state).contains(&"oldest-failed".to_string()));
    }

    const RETRY_NZB: &[u8] = br#"<?xml version="1.0" encoding="utf-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p" date="0" subject="&quot;retry.bin&quot; yEnc (1/1)">
    <groups><group>alt.binaries.test</group></groups>
    <segments><segment bytes="5" number="1">retry-1@test</segment></segments>
  </file>
</nzb>"#;

    fn insert_retryable_history(test_state: &TestState, id: &str) {
        let mut entry = history_entry(id, id, "tv", JobStatus::Failed, 1);
        entry.output_dir = test_state.state.config().general.complete_dir.join(id);
        entry.nzb_data = Some(RETRY_NZB.to_vec());
        test_state
            .state
            .queue_manager
            .with_db(|database| database.history_insert(&entry).expect("insert history"));
    }

    /// BUG-64: concurrent `mode=retry` calls for one history entry must
    /// enqueue exactly one job; every caller gets that job's nzo_id.
    #[tokio::test]
    async fn concurrent_retries_of_one_history_entry_enqueue_one_job() {
        let test_state = test_state();
        insert_retryable_history(&test_state, "failed-once");
        let barrier = std::sync::Barrier::new(5);
        let runtime = tokio::runtime::Handle::current();
        let responses: Vec<serde_json::Value> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..5)
                .map(|_| {
                    scope.spawn(|| {
                        let _runtime = runtime.enter();
                        barrier.wait();
                        handle_retry(
                            &test_state.state,
                            &SabApiRequest {
                                value: Some("failed-once".into()),
                                ..SabApiRequest::default()
                            },
                        )
                        .0
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        assert_eq!(test_state.state.queue_manager.get_jobs().len(), 1);
        let first = &responses[0]["nzo_ids"][0];
        for response in &responses {
            assert_eq!(response["status"], serde_json::json!(true), "{response}");
            assert_eq!(&response["nzo_ids"][0], first, "{response}");
        }
    }

    /// SABnzbd `mode=retry` takes the archive password for the new job.
    #[tokio::test]
    async fn retry_applies_the_password_parameter() {
        let test_state = test_state();
        for (id, password, expected) in [
            ("with-password", Some("s3cr3t"), Some("s3cr3t")),
            ("empty-password", Some(""), None),
            ("no-password", None, None),
        ] {
            insert_retryable_history(&test_state, id);
            let req = SabApiRequest {
                value: Some(id.into()),
                password: password.map(str::to_string),
                ..SabApiRequest::default()
            };
            let response = handle_retry(&test_state.state, &req).0;
            assert_eq!(response["status"], serde_json::json!(true), "{response}");
            let qm = &test_state.state.queue_manager;
            let job = qm.get_jobs().pop().expect("retried job");
            assert_eq!(job.password.as_deref(), expected, "{id}");
            qm.remove_job(&job.id).expect("remove retried job");
        }
    }

    /// Once the retried job has left the queue, the history entry can be
    /// retried again.
    #[tokio::test]
    async fn retry_is_allowed_again_after_the_retried_job_leaves_the_queue() {
        let test_state = test_state();
        insert_retryable_history(&test_state, "failed-twice");
        let req = SabApiRequest {
            value: Some("failed-twice".into()),
            ..SabApiRequest::default()
        };
        let qm = &test_state.state.queue_manager;
        let first = handle_retry(&test_state.state, &req).0;
        assert_eq!(first["status"], serde_json::json!(true), "{first}");
        let job_id = qm.get_jobs()[0].id.clone();
        qm.remove_job(&job_id).expect("remove retried job");

        let second = handle_retry(&test_state.state, &req).0;
        assert_eq!(second["status"], serde_json::json!(true), "{second}");
        assert_ne!(second["nzo_ids"][0], first["nzo_ids"][0]);
        assert_eq!(qm.get_jobs().len(), 1);
    }

    /// `mode=retry_all` re-queues every retryable failed history entry and
    /// answers like SABnzbd 5.0.4 `_api_retry_all`: `{"status": [nzo_ids]}`.
    #[tokio::test]
    async fn retry_all_requeues_every_failed_history_entry() {
        let test_state = test_state();

        let empty = dispatch_mode(&test_state.state, "retry_all", &SabApiRequest::default()).0;
        assert_eq!(empty, serde_json::json!({ "status": [] }));

        for id in ["failed-one", "failed-two"] {
            let mut entry = history_entry(id, id, "tv", JobStatus::Failed, 60);
            entry.nzb_data = Some(SAMPLE_NZB.as_bytes().to_vec());
            test_state
                .state
                .queue_manager
                .with_db(|database| database.history_insert(&entry).expect("insert history"));
        }
        insert_history_status(&test_state, "completed-one", JobStatus::Completed, 30);

        let response = dispatch_mode(&test_state.state, "retry_all", &SabApiRequest::default()).0;
        let ids = response["status"].as_array().expect("status is a list");
        assert_eq!(ids.len(), 2, "response={response}");
        for id in ids {
            assert!(
                id.as_str().is_some_and(|id| id.starts_with("SABnzbd_nzo_")),
                "response={response}"
            );
        }
        assert_eq!(test_state.state.queue_manager.get_jobs().len(), 2);
        // Retried rows are removed from history so a repeat retry_all does not
        // enqueue duplicates.
        assert!(
            test_state
                .state
                .queue_manager
                .history_get("failed-one")
                .unwrap()
                .is_none()
        );
        assert!(
            test_state
                .state
                .queue_manager
                .history_get("failed-two")
                .unwrap()
                .is_none()
        );
        let repeat = dispatch_mode(&test_state.state, "retry_all", &SabApiRequest::default()).0;
        assert_eq!(repeat, serde_json::json!({ "status": [] }));
    }

    async fn set_keep_history_on_arr_delete(test_state: &TestState, keep: bool) {
        test_state
            .state
            .update_config_with(move |config| -> anyhow::Result<()> {
                config.general.keep_history_on_arr_delete = keep;
                Ok(())
            })
            .await
            .expect("update keep_history_on_arr_delete");
    }

    fn sab_history_ids(test_state: &TestState) -> Vec<String> {
        let response = dispatch_mode(&test_state.state, "history", &SabApiRequest::default()).0;
        response["history"]["slots"]
            .as_array()
            .expect("history slots")
            .iter()
            .map(|slot| slot["nzo_id"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    /// An *arr's "Remove Completed" (`del_files=1`) keeps the finished
    /// download and, by default, rustnzb's History row, marked with the
    /// client and hidden from the SABnzbd history the *arrs poll.
    #[tokio::test]
    async fn arr_history_delete_keeps_the_row_and_the_completed_files() {
        let test_state = test_state();
        let complete = test_state.state.config().general.complete_dir.clone();
        let output_dir = complete.join("tv").join("arr-removed");
        std::fs::create_dir_all(&output_dir).expect("create fixture output dir");
        std::fs::write(output_dir.join("file.mkv"), b"data").expect("write fixture file");
        insert_history_fixture(&test_state, "arr-removed", output_dir.clone());
        insert_history_fixture(
            &test_state,
            "arr-other",
            complete.join("tv").join("arr-other"),
        );
        assert_eq!(sab_history_ids(&test_state).len(), 2);

        let req = SabApiRequest {
            value: Some("SABnzbd_nzo_arr-removed".into()),
            del_files: Some("1".into()),
            client: Some("Sonarr".into()),
            ..SabApiRequest::default()
        };
        let response = handle_history_delete(&test_state.state, &req).0;
        assert_eq!(response["status"], serde_json::json!(true));
        assert!(
            output_dir.join("file.mkv").is_file(),
            "completed output survives"
        );

        let entry = test_state
            .state
            .queue_manager
            .history_get("arr-removed")
            .expect("read history")
            .expect("the History row is kept");
        let removal = entry.client_removal.expect("row is marked");
        assert_eq!(removal.removed_by, "Sonarr");
        assert!(!removal.files_deleted, "no files were deleted");
        assert!(
            history_ids(&test_state).contains(&"arr-removed".to_string()),
            "rustnzb's own history still lists the row"
        );
        let sab_ids = sab_history_ids(&test_state);
        assert_eq!(sab_ids.len(), 1, "the *arrs no longer see it: {sab_ids:?}");
        assert!(!sab_ids[0].contains("arr-removed"));

        // A repeat delete finds nothing left to remove for the *arr.
        let again = handle_history_delete(&test_state.state, &req).0;
        assert_eq!(again["status"], serde_json::json!(false));
    }

    /// An *arr's removeFailed keeps the History row but must still free the
    /// failed job's leftover partial download (WI-2173).
    #[tokio::test]
    async fn arr_history_delete_keeping_rows_removes_failed_partials() {
        let test_state = test_state();
        let incomplete = test_state.state.queue_manager.incomplete_dir();
        insert_history_status(&test_state, "arr-failed", JobStatus::Failed, 10);
        let work_dir = incomplete.join("arr-failed");
        std::fs::create_dir_all(&work_dir).expect("create leftover work dir");
        std::fs::write(work_dir.join("partial.rar"), b"partial").expect("write partial");

        let req = SabApiRequest {
            value: Some("SABnzbd_nzo_arr-failed".into()),
            client: Some("Sonarr".into()),
            ..SabApiRequest::default()
        };
        let response = handle_history_delete(&test_state.state, &req).0;
        assert_eq!(response["status"], serde_json::json!(true));
        assert!(!work_dir.exists(), "leftover partial download is removed");
        assert!(
            history_ids(&test_state).contains(&"arr-failed".to_string()),
            "the History row is kept"
        );
        assert!(incomplete.is_dir(), "the incomplete root itself is kept");
    }

    /// With the setting off, an *arr delete drops the row too, as SABnzbd
    /// does.
    #[tokio::test]
    async fn arr_history_delete_with_keep_off_removes_row_and_keeps_completed_files() {
        let test_state = test_state();
        set_keep_history_on_arr_delete(&test_state, false).await;
        let output_dir = test_state
            .state
            .config()
            .general
            .complete_dir
            .join("tv")
            .join("arr-gone");
        std::fs::create_dir_all(&output_dir).expect("create fixture output dir");
        insert_history_fixture(&test_state, "arr-gone", output_dir.clone());

        let req = SabApiRequest {
            value: Some("arr-gone".into()),
            del_files: Some("1".into()),
            client: Some("Radarr".into()),
            ..SabApiRequest::default()
        };
        let response = handle_history_delete(&test_state.state, &req).0;
        assert_eq!(response["status"], serde_json::json!(true));
        assert!(output_dir.exists(), "completed output survives");
        assert!(history_ids(&test_state).is_empty());
    }

    /// `value=completed` in keep mode marks every visible completed row.
    #[tokio::test]
    async fn arr_history_delete_by_status_keeps_rows() {
        let test_state = test_state();
        insert_history_status(&test_state, "job-done", JobStatus::Completed, 1);
        insert_history_status(&test_state, "job-failed", JobStatus::Failed, 2);
        let req = SabApiRequest {
            value: Some("completed".into()),
            ..SabApiRequest::default()
        };
        let response = handle_history_delete(&test_state.state, &req).0;
        assert_eq!(response["status"], serde_json::json!(true));
        assert_eq!(history_ids(&test_state).len(), 2);
        let sab_ids = sab_history_ids(&test_state);
        assert_eq!(sab_ids.len(), 1);
        assert!(sab_ids[0].contains("job-fail"));
    }

    /// The User-Agent product names the client.
    #[test]
    fn client_name_comes_from_the_user_agent() {
        let mut headers = HeaderMap::new();
        assert_eq!(client_name_from_headers(&headers), None);
        headers.insert(
            axum::http::header::USER_AGENT,
            "Sonarr/4.0.9.2244 (ubuntu 22.04)".parse().unwrap(),
        );
        assert_eq!(
            client_name_from_headers(&headers).as_deref(),
            Some("Sonarr")
        );
    }

    /// Without `del_files`, history delete only removes the DB record, as
    /// before.
    #[tokio::test]
    async fn history_delete_without_del_files_keeps_output_directory() {
        let test_state = test_state();
        let output_dir = test_state
            .state
            .config()
            .general
            .complete_dir
            .join("keep-files-job");
        std::fs::create_dir_all(&output_dir).expect("create fixture output dir");
        insert_history_fixture(&test_state, "keep-files-job", output_dir.clone());

        let req = SabApiRequest {
            value: Some("keep-files-job".into()),
            ..SabApiRequest::default()
        };
        let response = handle_history_delete(&test_state.state, &req).0;
        assert_eq!(response["status"], serde_json::json!(true));
        assert!(output_dir.exists());
    }

    const SAMPLE_NZB: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="test@example.com" date="1234567890" subject="test.rar (1/2)">
    <groups><group>alt.binaries.test</group></groups>
    <segments>
      <segment number="1" bytes="768000">article1@example.com</segment>
      <segment number="2" bytes="768000">article2@example.com</segment>
    </segments>
  </file>
</nzb>"#;

    /// Serves `body` once over a raw TCP listener bound to an ephemeral
    /// port, returning the URL to fetch it from.
    async fn spawn_nzb_server(body: &'static str) -> String {
        spawn_nzb_server_with_headers(body, "").await
    }

    /// Like [`spawn_nzb_server`], adding `extra_headers` (each line ending
    /// in `\r\n`) to the response.
    async fn spawn_nzb_server_with_headers(
        body: &'static str,
        extra_headers: &'static str,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral test server");
        let addr = listener.local_addr().expect("test server local addr");

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept test connection");
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/x-nzb\r\n{extra_headers}Connection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        });

        format!("http://{addr}/test.nzb")
    }

    /// NZB360 (and real SABnzbd) add downloads found via search as a plain
    /// GET `mode=addurl` request, since there's no file body to upload --
    /// only the POST/multipart path handled `cat` for that mode, so GET
    /// requests silently dropped the requested category.
    #[tokio::test]
    async fn addurl_over_get_applies_requested_category() {
        let test_state = test_state();
        let url = spawn_nzb_server(SAMPLE_NZB).await;

        let req = SabApiRequest {
            mode: Some("addurl".into()),
            name: Some(url),
            cat: Some("movies".into()),
            apikey: Some("contract-api-key".into()),
            ..SabApiRequest::default()
        };

        let response = h_sabnzbd_api_get(
            State(Arc::new(test_state.state)),
            Query(req),
            HeaderMap::new(),
        )
        .await
        .expect("addurl over GET should succeed")
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read response body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("parse JSON body");

        // The URL was parsed from the request (dispatch reached the addurl
        // handler), then refused by the SSRF guard because the test server is
        // on loopback -- so the response is a structured {status:false}, not a
        // "No URL provided" / "Unknown mode" fall-through.
        assert_eq!(value["status"], serde_json::json!(false));
        assert!(
            value["error"]
                .as_str()
                .unwrap_or_default()
                .contains("private/reserved"),
            "expected SSRF rejection, resp={value:?}"
        );
    }

    async fn json_body(response: axum::response::Response) -> serde_json::Value {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read response body");
        serde_json::from_slice(&body).expect("parse JSON body")
    }

    /// Prowlarr sends `mode=addurl` as a POST with every parameter in the
    /// query string and no body at all (#119). The multipart extractor used
    /// to reject that with `400 Invalid boundary` before the mode was read.
    #[tokio::test]
    async fn addurl_over_bare_post_uses_query_string() {
        let test_state = test_state();
        let url = spawn_nzb_server(SAMPLE_NZB).await;

        let req = SabApiRequest {
            mode: Some("addurl".into()),
            name: Some(url),
            cat: Some("prowlarr".into()),
            priority: Some("-100".into()),
            apikey: Some("contract-api-key".into()),
            output: Some("json".into()),
            ..SabApiRequest::default()
        };
        let request = Request::builder()
            .method("POST")
            .uri("/sabnzbd/api")
            .body(axum::body::Body::empty())
            .expect("build request");

        let response = h_sabnzbd_api_post(State(Arc::new(test_state.state)), Query(req), request)
            .await
            .expect("addurl over bare POST should succeed")
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);

        let value = json_body(response).await;
        // The URL was parsed from the request (dispatch reached the addurl
        // handler), then refused by the SSRF guard because the test server is
        // on loopback -- so the response is a structured {status:false}, not a
        // "No URL provided" / "Unknown mode" fall-through.
        assert_eq!(value["status"], serde_json::json!(false));
        assert!(
            value["error"]
                .as_str()
                .unwrap_or_default()
                .contains("private/reserved"),
            "expected SSRF rejection, resp={value:?}"
        );
    }

    async fn get_without_key(state: AppState, mode: &str) -> serde_json::Value {
        let req = SabApiRequest {
            mode: Some(mode.into()),
            ..SabApiRequest::default()
        };
        let response = h_sabnzbd_api_get(State(Arc::new(state)), Query(req), HeaderMap::new())
            .await
            .expect("GET response")
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        json_body(response).await
    }

    /// SABnzbd answers `mode=version` and `mode=auth` without an API key so
    /// clients can probe the server before they are configured
    /// (`sabnzbd/interface.py` exempts both from the key check).
    #[tokio::test]
    async fn version_and_auth_do_not_require_api_key() {
        let version = get_without_key(test_state().state, "version").await;
        assert_eq!(
            version["version"],
            serde_json::json!(SABNZBD_COMPAT_VERSION)
        );

        let auth = get_without_key(test_state().state, "auth").await;
        assert_eq!(auth, serde_json::json!({ "auth": "apikey" }));

        let keyless = test_state();
        let mut config = (*keyless.state.config()).clone();
        config.general.api_key = None;
        keyless.state.config.store(Arc::new(config));
        let auth = get_without_key(keyless.state, "auth").await;
        assert_eq!(auth, serde_json::json!({ "auth": "apikey" }));

        // Every other mode still requires the key.
        let queue = get_without_key(test_state().state, "queue").await;
        assert_eq!(queue["status"], serde_json::json!(false));
        assert_eq!(queue["error"], "API Key Incorrect");
    }

    /// NZBDonkey's connection test calls `mode=status` and reads the
    /// `status` object; it must match `fullstatus` and still need the key.
    #[tokio::test]
    async fn status_mode_matches_fullstatus_and_requires_api_key() {
        let test_state = test_state();
        let status = dispatch_mode(&test_state.state, "status", &SabApiRequest::default()).0;
        let full = dispatch_mode(&test_state.state, "fullstatus", &SabApiRequest::default()).0;
        assert!(status["status"].is_object(), "got {status}");
        assert_eq!(status, full);

        let denied = get_without_key(test_state.state, "status").await;
        assert_eq!(denied["status"], serde_json::json!(false));
        assert_eq!(denied["error"], "API Key Incorrect");
    }

    #[tokio::test]
    async fn version_over_bare_post_does_not_require_api_key() {
        let test_state = test_state();
        let req = SabApiRequest {
            mode: Some("version".into()),
            ..SabApiRequest::default()
        };
        let request = Request::builder()
            .method("POST")
            .uri("/sabnzbd/api")
            .body(axum::body::Body::empty())
            .expect("build request");
        let response = h_sabnzbd_api_post(State(Arc::new(test_state.state)), Query(req), request)
            .await
            .expect("version over bare POST")
            .into_response();
        let value = json_body(response).await;
        assert_eq!(value["version"], serde_json::json!(SABNZBD_COMPAT_VERSION));
    }

    /// Run a GET `mode=addurl` against a loopback fixture (admitted by the
    /// test state's explicit `fetch_allowed_hosts` entry) and return the
    /// response and the names of the queued jobs.
    async fn addurl_over_get(
        url: String,
        nzbname: Option<&str>,
    ) -> (serde_json::Value, Vec<String>) {
        let TestState { state, _tempdir } = test_state();
        // Loopback is not a private LAN address; admit the fixture only here,
        // through an explicit entry, instead of relaxing the guard globally.
        {
            let mut config = (*state.config()).clone();
            config.general.fetch_allowed_hosts = vec!["127.0.0.1".into()];
            state.config.store(std::sync::Arc::new(config));
        }
        let state = Arc::new(state);
        let req = SabApiRequest {
            mode: Some("addurl".into()),
            name: Some(url),
            nzbname: nzbname.map(str::to_string),
            apikey: Some("contract-api-key".into()),
            ..SabApiRequest::default()
        };
        let response = h_sabnzbd_api_get(State(state.clone()), Query(req), HeaderMap::new())
            .await
            .expect("addurl over GET")
            .into_response();
        let value = json_body(response).await;
        let names = state
            .queue_manager
            .get_jobs()
            .into_iter()
            .map(|job| job.name)
            .collect();
        (value, names)
    }

    /// A duplicate sent through `addurl` gets the same SABnzbd-style refusal
    /// as addfile, `status: true` with no `nzo_ids`, so the arr blocklists
    /// the release instead of re-grabbing it (WI-2165).
    #[tokio::test]
    async fn addurl_duplicate_gets_sabnzbd_refusal() {
        let TestState { state, _tempdir } = test_state();
        {
            let mut config = (*state.config()).clone();
            config.general.fetch_allowed_hosts = vec!["127.0.0.1".into()];
            state.config.store(std::sync::Arc::new(config));
        }
        state
            .queue_manager
            .set_duplicate_policy(crate::nzb_core::config::DuplicatePolicy::Skip);
        let state = Arc::new(state);
        let mut responses = Vec::new();
        for _ in 0..2 {
            let url = spawn_nzb_server(SAMPLE_NZB).await;
            let req = SabApiRequest {
                mode: Some("addurl".into()),
                name: Some(url),
                apikey: Some("contract-api-key".into()),
                ..SabApiRequest::default()
            };
            let response = h_sabnzbd_api_get(State(state.clone()), Query(req), HeaderMap::new())
                .await
                .expect("addurl over GET")
                .into_response();
            responses.push(json_body(response).await);
        }
        assert_eq!(
            responses[0]["status"],
            serde_json::json!(true),
            "first={}",
            responses[0]
        );
        assert_eq!(responses[0]["nzo_ids"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            responses[1],
            sab_duplicate_refusal(),
            "second={}",
            responses[1]
        );
        assert_eq!(state.queue_manager.get_jobs().len(), 1);
    }

    /// `mode=addurl&name=<URL>` used the whole URL as the job name, which
    /// `output_dir_for` rejects, so every successful fetch failed to
    /// enqueue. The name comes from the URL's last path segment instead,
    /// without `.nzb` or the query string.
    #[tokio::test]
    async fn addurl_names_job_from_url_path_not_the_url() {
        let url = spawn_nzb_server(SAMPLE_NZB).await;
        let (response, names) = addurl_over_get(format!("{url}?apikey=x&t=get"), None).await;
        assert_eq!(
            response["status"],
            serde_json::json!(true),
            "resp={response}"
        );
        assert_eq!(names, vec!["test".to_string()]);
    }

    #[tokio::test]
    async fn addurl_honours_nzbname() {
        let url = spawn_nzb_server(SAMPLE_NZB).await;
        let (response, names) = addurl_over_get(url, Some("My.Show.S01E01")).await;
        assert_eq!(
            response["status"],
            serde_json::json!(true),
            "resp={response}"
        );
        assert_eq!(names, vec!["My.Show.S01E01".to_string()]);
    }

    #[tokio::test]
    async fn addurl_uses_content_disposition_filename() {
        let url = spawn_nzb_server_with_headers(
            SAMPLE_NZB,
            "Content-Disposition: attachment; filename=\"Some.Release.nzb\"\r\n",
        )
        .await;
        let (response, names) = addurl_over_get(url, None).await;
        assert_eq!(
            response["status"],
            serde_json::json!(true),
            "resp={response}"
        );
        assert_eq!(names, vec!["Some.Release".to_string()]);
    }

    #[test]
    fn addurl_job_name_sources_in_sabnzbd_order() {
        let url = reqwest::Url::parse("https://indexer.example/get/My%20File.nzb?id=1").unwrap();
        assert_eq!(addurl_job_name(None, None, &url).0, "My File");
        assert_eq!(
            addurl_job_name(
                None,
                Some("attachment; filename*=UTF-8''Caf%C3%A9.nzb"),
                &url
            )
            .0,
            "Café"
        );
        assert_eq!(
            addurl_job_name(Some("Chosen.nzb"), Some("attachment; filename=x.nzb"), &url).0,
            "Chosen"
        );
        let braced =
            reqwest::Url::parse("https://indexer.example/get/Path%7B%7Bpathpw%7D%7D.nzb").unwrap();
        assert_eq!(
            addurl_job_name(Some("Chosen{{x}}"), None, &braced),
            ("Chosen{{x}}".to_string(), Some("pathpw".to_string())),
            "nzbname is split by the caller; the URL file name still supplies a password"
        );
        assert_eq!(
            addurl_job_name(None, None, &braced),
            ("Path".to_string(), Some("pathpw".to_string()))
        );
        let bare = reqwest::Url::parse("https://indexer.example/").unwrap();
        assert!(!addurl_job_name(None, None, &bare).0.contains('/'));
    }

    /// `nzbname` also overrides the job name for uploads, from the query
    /// string, a urlencoded body or a multipart field.
    #[tokio::test]
    async fn addfile_honours_nzbname_from_query_and_multipart() {
        for (query_name, field_name, expected) in [
            (Some("From.Query"), None, "From.Query"),
            (None, Some("From.Field"), "From.Field"),
        ] {
            let TestState { state, _tempdir } = test_state();
            let state = Arc::new(state);
            let boundary = "sabboundary";
            let mut body = String::new();
            body.push_str(&format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"mode\"\r\n\r\naddfile\r\n"
            ));
            if let Some(field) = field_name {
                body.push_str(&format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"nzbname\"\r\n\r\n{field}\r\n"
                ));
            }
            body.push_str(&format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"name\"; filename=\"upload.nzb\"\r\nContent-Type: application/x-nzb\r\n\r\n{SAMPLE_NZB}\r\n--{boundary}--\r\n"
            ));
            let req = SabApiRequest {
                apikey: Some("contract-api-key".into()),
                nzbname: query_name.map(str::to_string),
                ..SabApiRequest::default()
            };
            let request = Request::builder()
                .method("POST")
                .uri("/sabnzbd/api")
                .header(
                    CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(axum::body::Body::from(body))
                .expect("build request");
            let response = h_sabnzbd_api_post(State(state.clone()), Query(req), request)
                .await
                .expect("addfile over multipart")
                .into_response();
            let value = json_body(response).await;
            assert_eq!(value["status"], serde_json::json!(true), "resp={value}");
            let names: Vec<String> = state
                .queue_manager
                .get_jobs()
                .into_iter()
                .map(|job| job.name)
                .collect();
            assert_eq!(names, vec![expected.to_string()]);
        }
    }

    /// Non-upload modes must also work over a bare POST.
    #[tokio::test]
    async fn version_over_bare_post_dispatches() {
        let test_state = test_state();
        let req = SabApiRequest {
            mode: Some("version".into()),
            apikey: Some("contract-api-key".into()),
            ..SabApiRequest::default()
        };
        let request = Request::builder()
            .method("POST")
            .uri("/sabnzbd/api")
            .body(axum::body::Body::empty())
            .expect("build request");

        let response = h_sabnzbd_api_post(State(Arc::new(test_state.state)), Query(req), request)
            .await
            .expect("version over bare POST should succeed")
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let value = json_body(response).await;
        assert_eq!(value["version"], serde_json::json!(SABNZBD_COMPAT_VERSION));
    }

    /// `application/x-www-form-urlencoded` bodies carry the same fields as
    /// multipart ones and override the query string.
    #[tokio::test]
    async fn addurl_over_form_urlencoded_post_reads_body_fields() {
        let test_state = test_state();
        let url = spawn_nzb_server(SAMPLE_NZB).await;

        let req = SabApiRequest {
            apikey: Some("contract-api-key".into()),
            ..SabApiRequest::default()
        };
        let body = format!(
            "mode=addurl&name={}&cat=tv",
            url.replace(':', "%3A").replace('/', "%2F")
        );
        let request = Request::builder()
            .method("POST")
            .uri("/sabnzbd/api")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(body))
            .expect("build request");

        let response = h_sabnzbd_api_post(State(Arc::new(test_state.state)), Query(req), request)
            .await
            .expect("addurl over form POST should succeed")
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let value = json_body(response).await;
        // The URL was parsed from the request (dispatch reached the addurl
        // handler), then refused by the SSRF guard because the test server is
        // on loopback -- so the response is a structured {status:false}, not a
        // "No URL provided" / "Unknown mode" fall-through.
        assert_eq!(value["status"], serde_json::json!(false));
        assert!(
            value["error"]
                .as_str()
                .unwrap_or_default()
                .contains("private/reserved"),
            "expected SSRF rejection, resp={value:?}"
        );
    }

    /// A request that claims to be multipart but carries no boundary is still
    /// a client error, not a server error.
    #[tokio::test]
    async fn malformed_multipart_post_is_bad_request() {
        let test_state = test_state();
        let req = SabApiRequest {
            mode: Some("addfile".into()),
            apikey: Some("contract-api-key".into()),
            ..SabApiRequest::default()
        };
        let request = Request::builder()
            .method("POST")
            .uri("/sabnzbd/api")
            .header(CONTENT_TYPE, "multipart/form-data")
            .body(axum::body::Body::empty())
            .expect("build request");

        let response = match h_sabnzbd_api_post(
            State(Arc::new(test_state.state)),
            Query(req),
            request,
        )
        .await
        {
            Ok(_) => panic!("multipart without boundary should be rejected"),
            Err(err) => err.into_response(),
        };
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    // -- SABnzbd inline job passwords (`name{{pw}}`, `name/pw`) -----------

    const PASSWORD_META_NZB: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <head><meta type="password">meta-pw</meta></head>
  <file poster="test@example.com" date="1234567890" subject="test.rar (1/1)">
    <groups><group>alt.binaries.test</group></groups>
    <segments>
      <segment number="1" bytes="768000">article1@example.com</segment>
    </segments>
  </file>
</nzb>"#;

    /// Multipart `mode=addfile` uploading `nzb` as `file_name`.
    async fn addfile_named(
        query: SabApiRequest,
        fields: &[(&str, &str)],
        file_name: &str,
        nzb: &str,
    ) -> NzbJob {
        let TestState { state, _tempdir } = test_state();
        let state = Arc::new(state);
        let boundary = "sabboundary";
        let mut body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"mode\"\r\n\r\naddfile\r\n"
        );
        for (name, value) in fields {
            body.push_str(&format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            ));
        }
        body.push_str(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"name\"; filename=\"{file_name}\"\r\nContent-Type: application/x-nzb\r\n\r\n{nzb}\r\n--{boundary}--\r\n"
        ));
        let query = SabApiRequest {
            apikey: Some("contract-api-key".into()),
            ..query
        };
        let request = Request::builder()
            .method("POST")
            .uri("/sabnzbd/api")
            .header(
                CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(axum::body::Body::from(body))
            .expect("build request");
        let response = h_sabnzbd_api_post(State(state.clone()), Query(query), request)
            .await
            .expect("addfile over multipart")
            .into_response();
        let value = json_body(response).await;
        assert_eq!(value["status"], serde_json::json!(true), "resp={value}");
        let mut jobs = state.queue_manager.get_jobs();
        assert_eq!(jobs.len(), 1);
        jobs.remove(0)
    }

    /// SABnzbd moves `{{pw}}` and a trailing `/pw` out of `nzbname` into the
    /// job password; the braces never reach the job or folder name.
    #[tokio::test]
    async fn addfile_takes_inline_password_from_nzbname() {
        for nzbname in ["MyShow{{INLINEPW}}", "MyShow/INLINEPW", "MyShow / INLINEPW"] {
            let job = addfile_named(
                SabApiRequest {
                    nzbname: Some(nzbname.into()),
                    ..SabApiRequest::default()
                },
                &[],
                "upload.nzb",
                SAMPLE_NZB,
            )
            .await;
            assert_eq!(job.name, "MyShow", "{nzbname}");
            assert_eq!(job.password.as_deref(), Some("INLINEPW"), "{nzbname}");
            let folder = job.output_dir.file_name().unwrap().to_string_lossy();
            assert!(!folder.contains('{'), "{nzbname}: {folder}");
        }
    }

    /// The uploaded file name carries the password the same way.
    #[tokio::test]
    async fn addfile_takes_inline_password_from_file_name() {
        let job = addfile_named(
            SabApiRequest::default(),
            &[],
            "My.Release{{filepw}}.nzb",
            SAMPLE_NZB,
        )
        .await;
        assert_eq!(job.name, "My.Release");
        assert_eq!(job.password.as_deref(), Some("filepw"));

        // nzbname names the job; the file name still supplies the password.
        let job = addfile_named(
            SabApiRequest {
                nzbname: Some("Chosen".into()),
                ..SabApiRequest::default()
            },
            &[],
            "My.Release{{filepw}}.nzb",
            SAMPLE_NZB,
        )
        .await;
        assert_eq!(job.name, "Chosen");
        assert_eq!(job.password.as_deref(), Some("filepw"));
    }

    /// Explicit `password` > inline password > NZB `<meta type="password">`.
    #[tokio::test]
    async fn addfile_password_precedence() {
        let inline = addfile_named(
            SabApiRequest {
                nzbname: Some("Show{{inline-pw}}".into()),
                ..SabApiRequest::default()
            },
            &[],
            "upload.nzb",
            PASSWORD_META_NZB,
        )
        .await;
        assert_eq!(inline.password.as_deref(), Some("inline-pw"));

        let explicit = addfile_named(
            SabApiRequest {
                nzbname: Some("Show{{inline-pw}}".into()),
                ..SabApiRequest::default()
            },
            &[("password", "explicit-pw")],
            "upload.nzb",
            PASSWORD_META_NZB,
        )
        .await;
        assert_eq!(explicit.name, "Show");
        assert_eq!(explicit.password.as_deref(), Some("explicit-pw"));

        let meta =
            addfile_named(SabApiRequest::default(), &[], "Show.nzb", PASSWORD_META_NZB).await;
        assert_eq!(meta.password.as_deref(), Some("meta-pw"));
    }

    /// `addurl` applies the convention to `nzbname` and to the name taken
    /// from `Content-Disposition`.
    #[tokio::test]
    async fn addurl_takes_inline_password() {
        async fn add(url: String, nzbname: Option<&str>) -> NzbJob {
            let TestState { state, _tempdir } = test_state();
            {
                let mut config = (*state.config()).clone();
                config.general.fetch_allowed_hosts = vec!["127.0.0.1".into()];
                state.config.store(std::sync::Arc::new(config));
            }
            let state = Arc::new(state);
            let req = SabApiRequest {
                mode: Some("addurl".into()),
                name: Some(url),
                nzbname: nzbname.map(str::to_string),
                apikey: Some("contract-api-key".into()),
                ..SabApiRequest::default()
            };
            let response = h_sabnzbd_api_get(State(state.clone()), Query(req), HeaderMap::new())
                .await
                .expect("addurl over GET")
                .into_response();
            let value = json_body(response).await;
            assert_eq!(value["status"], serde_json::json!(true), "resp={value}");
            state.queue_manager.get_jobs().remove(0)
        }

        let job = add(spawn_nzb_server(SAMPLE_NZB).await, Some("Url.Show/urlpw")).await;
        assert_eq!(job.name, "Url.Show");
        assert_eq!(job.password.as_deref(), Some("urlpw"));

        let url = spawn_nzb_server_with_headers(
            SAMPLE_NZB,
            "Content-Disposition: attachment; filename=\"Disp.Show{{disppw}}.nzb\"\r\n",
        )
        .await;
        let job = add(url, None).await;
        assert_eq!(job.name, "Disp.Show");
        assert_eq!(job.password.as_deref(), Some("disppw"));
    }

    #[tokio::test]
    async fn handle_switch_by_id_excludes_terminal_jobs_and_preserves_other_order() {
        let test_state = test_state();
        let general = test_state.state.config().general.clone();
        let add_job = |id: &str, prio: Priority, status: JobStatus| {
            let mut job = queue_job(id, id, "tv", status);
            job.priority = prio;
            job.work_dir = general.incomplete_dir.join(id);
            job.output_dir = general.complete_dir.join(id);
            test_state
                .state
                .queue_manager
                .add_job(job, None)
                .expect("add job");
        };
        add_job("src-normal", Priority::Normal, JobStatus::Paused);
        add_job("mid-low", Priority::Low, JobStatus::Paused);
        add_job("dst-high", Priority::High, JobStatus::Paused);
        add_job("done-job", Priority::Normal, JobStatus::Paused);
        test_state
            .state
            .queue_manager
            .set_job_status_for_test("done-job", JobStatus::Completed);

        // Manually arrange [src-normal, mid-low, dst-high] across priority bands.
        test_state
            .state
            .queue_manager
            .move_job("src-normal", 0)
            .unwrap();
        test_state
            .state
            .queue_manager
            .move_job("mid-low", 1)
            .unwrap();
        test_state
            .state
            .queue_manager
            .move_job("dst-high", 2)
            .unwrap();

        // Switching to a terminal job ID must fail as not found.
        let req = SabApiRequest {
            value: Some("SABnzbd_nzo_src-normal".into()),
            value2: Some("SABnzbd_nzo_done-job".into()),
            ..SabApiRequest::default()
        };
        let resp = handle_switch(&test_state.state, &req).0;
        assert_eq!(resp["status"], serde_json::json!(false), "resp={resp}");

        // Switching src-normal onto dst-high adopts High priority and moves
        // src-normal without globally resorting mid-low past dst-high.
        let req = SabApiRequest {
            value: Some("SABnzbd_nzo_src-normal".into()),
            value2: Some("SABnzbd_nzo_dst-high".into()),
            ..SabApiRequest::default()
        };
        let resp = handle_switch(&test_state.state, &req).0;
        assert_eq!(resp["status"], serde_json::json!(true), "resp={resp}");
        let active_ids: Vec<String> = test_state
            .state
            .queue_manager
            .get_active_jobs()
            .into_iter()
            .map(|j| j.id)
            .collect();
        assert_eq!(active_ids, vec!["mid-low", "dst-high", "src-normal"]);
    }

    /// A finished job stays in the internal order for a moment but is not in
    /// the list clients see, so it must not shift the target position.
    #[tokio::test]
    async fn handle_switch_ignores_a_finished_job_ahead_of_the_target() {
        for destination in ["SABnzbd_nzo_job-b", "1"] {
            let test_state = test_state();
            let general = test_state.state.config().general.clone();
            let qm = &test_state.state.queue_manager;
            for id in ["finished", "job-a", "job-b", "job-c"] {
                let mut job = queue_job(id, id, "tv", JobStatus::Paused);
                job.work_dir = general.incomplete_dir.join(id);
                job.output_dir = general.complete_dir.join(id);
                qm.add_job(job, None).expect("add job");
            }
            qm.set_job_status_for_test("finished", JobStatus::Completed);

            let req = SabApiRequest {
                value: Some("SABnzbd_nzo_job-c".into()),
                value2: Some(destination.into()),
                ..SabApiRequest::default()
            };
            let resp = handle_switch(&test_state.state, &req).0;

            assert_eq!(resp["status"], serde_json::json!(true), "resp={resp}");
            assert_eq!(resp["result"]["position"], serde_json::json!(1));
            let active: Vec<String> = qm.get_active_jobs().into_iter().map(|j| j.id).collect();
            assert_eq!(active, ["job-a", "job-c", "job-b"], "value2={destination}");
        }
    }

    #[tokio::test]
    async fn post_form_queue_sort_forwards_sort_and_dir() {
        let test_state = test_state();
        let general = test_state.state.config().general.clone();
        for (id, name) in [("job-a", "Alpha"), ("job-z", "Zulu")] {
            let mut job = queue_job(id, name, "tv", JobStatus::Paused);
            job.work_dir = general.incomplete_dir.join(id);
            job.output_dir = general.complete_dir.join(id);
            test_state
                .state
                .queue_manager
                .add_job(job, None)
                .expect("add job");
        }

        let state = Arc::new(test_state.state);
        let request = Request::builder()
            .method("POST")
            .uri("/sabnzbd/api")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(
                "mode=queue&name=sort&sort=name&dir=desc&apikey=contract-api-key",
            ))
            .unwrap();
        let response = h_sabnzbd_api_post(
            State(state.clone()),
            Query(SabApiRequest::default()),
            request,
        )
        .await
        .expect("POST form sort")
        .into_response();
        let value = json_body(response).await;
        assert_eq!(value["status"], serde_json::json!(true), "resp={value}");
        let names: Vec<String> = state
            .queue_manager
            .get_active_jobs()
            .into_iter()
            .map(|j| j.name)
            .collect();
        assert_eq!(names, vec!["Zulu", "Alpha"]);
    }

    #[tokio::test]
    async fn addurl_scans_extracted_archive_member_password_even_with_nzbname() {
        use std::io::Write as _;

        let mut zip_buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut zip_buf);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("folder/Inner{{memberpw}}.nzb", options)
                .unwrap();
            zip.write_all(SAMPLE_NZB.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        let zip_bytes = zip_buf.into_inner();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = zip_bytes;
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf).await;
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            }
        });

        let TestState { state, _tempdir } = test_state();
        {
            let mut config = (*state.config()).clone();
            config.general.fetch_allowed_hosts = vec!["127.0.0.1".into()];
            state.config.store(Arc::new(config));
        }
        let state = Arc::new(state);
        let req = SabApiRequest {
            mode: Some("addurl".into()),
            name: Some(format!("http://{addr}/outer.zip")),
            nzbname: Some("Chosen".into()),
            apikey: Some("contract-api-key".into()),
            ..SabApiRequest::default()
        };
        let response = h_sabnzbd_api_get(State(state.clone()), Query(req), HeaderMap::new())
            .await
            .expect("addurl")
            .into_response();
        let value = json_body(response).await;
        assert_eq!(value["status"], serde_json::json!(true), "resp={value}");
        let job = state.queue_manager.get_jobs().remove(0);
        assert_eq!(job.name, "Chosen");
        assert_eq!(job.password.as_deref(), Some("memberpw"));
    }

    /// Every parameter of the request can come from a POST body and overrides
    /// the query string. `SabApiRequest` is destructured in full, so a new
    /// parameter that `set_field` does not know fails this test.
    #[test]
    fn post_body_fields_cover_and_override_every_parameter() {
        let query: SabApiRequest = serde_json::from_value(serde_json::json!({
            "value": "query", "search": "query", "del_files": "0", "start": 1,
        }))
        .unwrap();
        let mut params = SabPostParams {
            req: query,
            nzb_data: None,
            nzb_url: None,
        };
        for name in [
            "mode",
            "name",
            "value",
            "value2",
            "value3",
            "apikey",
            "key",
            "output",
            "cat",
            "category",
            "priority",
            "status",
            "search",
            "nzo_ids",
            "failed_only",
            "archive",
            "password",
            "del_files",
            "section",
            "keyword",
            "nzbname",
            "pp",
            "sort",
            "dir",
        ] {
            params.set_field(name, format!("body-{name}")).unwrap();
        }
        for (name, value) in [
            ("start", "10"),
            ("limit", "20"),
            ("last_history_update", "30"),
        ] {
            params.set_field(name, value.into()).unwrap();
            // An empty number keeps the value already there.
            params.set_field(name, String::new()).unwrap();
            assert!(params.set_field(name, "abc".into()).is_err(), "{name}");
        }
        params.set_field("script", "ignored".into()).unwrap();
        // An empty mode or password never replaces one that was sent.
        params.set_field("mode", String::new()).unwrap();
        params.set_field("password", String::new()).unwrap();
        assert_eq!(params.nzb_url.as_deref(), Some("body-value"));

        let SabApiRequest {
            mode,
            name,
            value,
            value2,
            value3,
            apikey,
            key,
            output,
            cat,
            category,
            priority,
            status,
            search,
            nzo_ids,
            start,
            limit,
            failed_only,
            archive,
            last_history_update,
            password,
            del_files,
            section,
            keyword,
            nzbname,
            pp,
            sort,
            dir,
            client,
        } = params.req;
        for (field, got) in [
            ("mode", mode),
            ("name", name),
            ("value", value),
            ("value2", value2),
            ("value3", value3),
            ("apikey", apikey),
            ("key", key),
            ("output", output),
            ("cat", cat),
            ("category", category),
            ("priority", priority),
            ("status", status),
            ("search", search),
            ("nzo_ids", nzo_ids),
            ("failed_only", failed_only),
            ("archive", archive),
            ("password", password),
            ("del_files", del_files),
            ("section", section),
            ("keyword", keyword),
            ("nzbname", nzbname),
            ("pp", pp),
            ("sort", sort),
            ("dir", dir),
        ] {
            assert_eq!(got, Some(format!("body-{field}")), "{field}");
        }
        assert_eq!((start, limit), (Some(10), Some(20)));
        assert_eq!(last_history_update, Some(30));
        // The client name comes from `User-Agent`, never from the body.
        assert_eq!(client, None);
    }
}
