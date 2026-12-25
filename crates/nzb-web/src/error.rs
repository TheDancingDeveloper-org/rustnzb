use axum::response::{IntoResponse, Response};
use http::StatusCode;
use serde::{Serialize, Serializer};

/// Error body returned by every native API handler that fails.
///
/// Serialized as `{ "error_kind", "human_readable", "status" }`; the HTTP
/// status carries the same code as `status`.
#[derive(Debug)]
pub struct ApiError {
    status: Option<StatusCode>,
    kind: ApiErrorKind,
}

/// Trait for converting Results into ApiErrors with a status code.
pub trait WithStatus<T> {
    fn with_status(self, status: StatusCode) -> Result<T, ApiError>;
}

/// Trait for converting Options into ApiErrors with a status code and message.
pub trait WithStatusError<T> {
    fn with_status_error<E: Into<ApiErrorKind>>(
        self,
        status: StatusCode,
        err: E,
    ) -> Result<T, ApiError>;
}

impl<T> WithStatusError<T> for Option<T> {
    fn with_status_error<E: Into<ApiErrorKind>>(
        self,
        status: StatusCode,
        err: E,
    ) -> Result<T, ApiError> {
        self.ok_or(ApiError {
            status: Some(status),
            kind: err.into(),
        })
    }
}

impl<T, RE> WithStatus<T> for Result<T, RE>
where
    ApiErrorKind: From<RE>,
{
    fn with_status(self, status: StatusCode) -> Result<T, ApiError> {
        self.map_err(|e| ApiError::from((status, ApiErrorKind::from(e))))
    }
}

impl ApiError {
    pub const fn not_found(msg: &'static str) -> Self {
        Self {
            status: Some(StatusCode::NOT_FOUND),
            kind: ApiErrorKind::Text(msg),
        }
    }

    pub const fn unauthorized() -> Self {
        Self {
            status: Some(StatusCode::UNAUTHORIZED),
            kind: ApiErrorKind::Unauthorized,
        }
    }

    /// 403 `error_kind: access_denied`. Refused before any login: the client
    /// is not admitted by the optional-login access rules.
    pub const fn access_denied(msg: &'static str) -> Self {
        Self {
            status: Some(StatusCode::FORBIDDEN),
            kind: ApiErrorKind::AccessDenied(msg),
        }
    }

    /// 403 `error_kind: step_up_required`. Distinct from 401 so clients do
    /// not treat a missing password confirmation as an expired session.
    pub const fn step_up_required() -> Self {
        Self {
            status: Some(StatusCode::FORBIDDEN),
            kind: ApiErrorKind::StepUpRequired,
        }
    }

    /// 403 `error_kind: step_up_forbidden`. An API key cannot step up.
    pub const fn step_up_forbidden() -> Self {
        Self {
            status: Some(StatusCode::FORBIDDEN),
            kind: ApiErrorKind::StepUpForbidden,
        }
    }

    pub const fn bad_request(msg: &'static str) -> Self {
        Self {
            status: Some(StatusCode::BAD_REQUEST),
            kind: ApiErrorKind::Text(msg),
        }
    }

    /// 409 for a create that collides with an existing entry, such as a
    /// category, server or feed that is already configured.
    pub fn conflict(msg: impl Into<String>) -> Self {
        Self {
            status: Some(StatusCode::CONFLICT),
            kind: ApiErrorKind::Message(msg.into()),
        }
    }

    /// 412 `error_kind: precondition_failed`. The `If-Match` tag is stale.
    pub fn precondition_failed(msg: impl Into<String>) -> Self {
        Self {
            status: Some(StatusCode::PRECONDITION_FAILED),
            kind: ApiErrorKind::PreconditionFailed(msg.into()),
        }
    }

    /// 428 `error_kind: precondition_required`. The request omitted `If-Match`.
    pub const fn precondition_required() -> Self {
        Self {
            status: Some(StatusCode::PRECONDITION_REQUIRED),
            kind: ApiErrorKind::PreconditionRequired,
        }
    }

    pub const fn admission_conflict() -> Self {
        Self {
            status: Some(StatusCode::CONFLICT),
            kind: ApiErrorKind::AdmissionConflict,
        }
    }

    /// A caller-supplied URL that the server-side fetch guard refuses
    /// (bad scheme, malformed, or a private/reserved/metadata destination).
    /// This is client input, so it is a 400 with `error_kind: url_rejected`.
    pub fn url_rejected(msg: impl Into<String>) -> Self {
        Self {
            status: Some(StatusCode::BAD_REQUEST),
            kind: ApiErrorKind::UrlRejected(msg.into()),
        }
    }

    /// A server-side fetch reached the remote host but it failed (error
    /// status, unreachable host): 502 with `error_kind: bad_gateway`.
    pub fn bad_gateway(msg: impl Into<String>) -> Self {
        Self {
            status: Some(StatusCode::BAD_GATEWAY),
            kind: ApiErrorKind::Message(msg.into()),
        }
    }

    pub fn status(&self) -> StatusCode {
        self.status.unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

impl From<crate::path_policy::PathPolicyError> for ApiError {
    fn from(error: crate::path_policy::PathPolicyError) -> Self {
        Self {
            status: Some(StatusCode::BAD_REQUEST),
            kind: ApiErrorKind::Message(error.to_string()),
        }
    }
}

impl utoipa::PartialSchema for ApiError {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        utoipa::openapi::ObjectBuilder::new()
            .property(
                "error_kind",
                utoipa::openapi::ObjectBuilder::new()
                    .schema_type(utoipa::openapi::schema::Type::String)
                    .description(Some("Stable machine-readable error code.")),
            )
            .required("error_kind")
            .property(
                "human_readable",
                utoipa::openapi::ObjectBuilder::new()
                    .schema_type(utoipa::openapi::schema::Type::String)
                    .description(Some("Human-readable explanation of the failure.")),
            )
            .required("human_readable")
            .property(
                "status",
                utoipa::openapi::ObjectBuilder::new()
                    .schema_type(utoipa::openapi::schema::Type::Integer)
                    .description(Some("HTTP status code; matches the response status.")),
            )
            .required("status")
            .into()
    }
}

impl utoipa::ToSchema for ApiError {
    fn name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("ApiError")
    }
}

#[derive(thiserror::Error, Debug)]
pub enum ApiErrorKind {
    #[error("job not found: {0}")]
    JobNotFound(String),
    #[error("server not found: {0}")]
    ServerNotFound(String),
    #[error("unauthorized")]
    Unauthorized,
    /// Refused by `web_access`; no login would help.
    #[error("{0}")]
    AccessDenied(&'static str),
    /// Sensitive write without a recent password confirmation. 403, not 401:
    /// the session is still valid, so the GUI must not refresh it.
    #[error("step-up re-authentication required")]
    StepUpRequired,
    /// Sensitive write attempted with an API key. The confirm header cannot
    /// satisfy this; only an interactive session can.
    #[error("step-up is not available to API-key clients")]
    StepUpForbidden,
    #[error("idempotency key is already bound to another NZB payload")]
    AdmissionConflict,
    #[error("If-Match precondition failed: {0}")]
    PreconditionFailed(String),
    #[error("If-Match header is required")]
    PreconditionRequired,
    #[error("{0}")]
    Text(&'static str),
    #[error("{0}")]
    Message(String),
    #[error("{0}")]
    UrlRejected(String),
    #[error(transparent)]
    Anyhow(#[from] anyhow::Error),
    #[error(transparent)]
    Core(#[from] crate::nzb_core::NzbError),
}

impl From<&'static str> for ApiErrorKind {
    fn from(value: &'static str) -> Self {
        Self::Text(value)
    }
}

impl From<String> for ApiErrorKind {
    fn from(value: String) -> Self {
        Self::Message(value)
    }
}

impl Serialize for ApiError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        struct SerializedError {
            error_kind: &'static str,
            human_readable: String,
            status: u16,
        }

        let serr = SerializedError {
            error_kind: match &self.kind {
                ApiErrorKind::JobNotFound(_)
                | ApiErrorKind::Core(crate::nzb_core::NzbError::JobNotFound(_)) => "job_not_found",
                ApiErrorKind::ServerNotFound(_)
                | ApiErrorKind::Core(crate::nzb_core::NzbError::ServerNotFound(_)) => {
                    "server_not_found"
                }
                ApiErrorKind::Unauthorized => "unauthorized",
                ApiErrorKind::AccessDenied(_) => "access_denied",
                ApiErrorKind::StepUpRequired => "step_up_required",
                ApiErrorKind::StepUpForbidden => "step_up_forbidden",
                ApiErrorKind::AdmissionConflict
                | ApiErrorKind::Core(crate::nzb_core::NzbError::AdmissionConflict) => {
                    "admission_conflict"
                }
                ApiErrorKind::PreconditionFailed(_) => "precondition_failed",
                ApiErrorKind::PreconditionRequired => "precondition_required",
                ApiErrorKind::UrlRejected(_) => "url_rejected",
                ApiErrorKind::Core(crate::nzb_core::NzbError::DuplicateNzb(_)) => "duplicate_nzb",
                // Otherwise classify by status so clients can tell a bad
                // request or missing resource from a server fault.
                _ => match self.status() {
                    StatusCode::BAD_REQUEST => "bad_request",
                    StatusCode::NOT_FOUND => "not_found",
                    StatusCode::CONFLICT => "conflict",
                    StatusCode::PAYLOAD_TOO_LARGE => "payload_too_large",
                    StatusCode::BAD_GATEWAY => "bad_gateway",
                    _ => "internal_error",
                },
            },
            human_readable: format!("{:#}", self.kind),
            status: self.status().as_u16(),
        };
        serr.serialize(serializer)
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(value: anyhow::Error) -> Self {
        Self {
            status: None,
            kind: ApiErrorKind::Anyhow(value),
        }
    }
}

impl From<axum::extract::multipart::MultipartError> for ApiError {
    /// A multipart body that cannot be read is the client's fault: axum
    /// reports 400 for a malformed body and 413 for one over the limit.
    fn from(e: axum::extract::multipart::MultipartError) -> Self {
        Self {
            status: Some(e.status()),
            kind: ApiErrorKind::Message(format!("Multipart error: {}", e.body_text())),
        }
    }
}

impl From<crate::nzb_core::NzbError> for ApiError {
    /// Map domain errors to the HTTP status that describes them: missing
    /// resources are 404, malformed input 400, conflicts 409, and only
    /// genuine server-side failures 500.
    fn from(e: crate::nzb_core::NzbError) -> Self {
        use crate::nzb_core::NzbError;
        let status = match &e {
            NzbError::JobNotFound(_)
            | NzbError::ServerNotFound(_)
            | NzbError::CategoryNotFound(_) => StatusCode::NOT_FOUND,
            NzbError::ParseError(_) | NzbError::InvalidNzb(_) => StatusCode::BAD_REQUEST,
            NzbError::AdmissionConflict | NzbError::DuplicateNzb(_) => StatusCode::CONFLICT,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self {
            status: Some(status),
            kind: ApiErrorKind::Core(e),
        }
    }
}

impl<E> From<(StatusCode, E)> for ApiError
where
    ApiErrorKind: From<E>,
{
    fn from(value: (StatusCode, E)) -> Self {
        Self {
            status: Some(value.0),
            kind: value.1.into(),
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.kind)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status();
        // Server-side failures (5xx) are otherwise invisible: the error is
        // serialized into the response body but never logged, so operators
        // running at debug level saw only tower_http's "status=500" with no
        // cause (rustnzb#129). Log it here so every 5xx surfaces its
        // underlying error.
        if status.is_server_error() {
            tracing::error!(status = %status, error = %format!("{:#}", self.kind), "API request failed");
        }
        let mut response = axum::Json(&self).into_response();
        *response.status_mut() = status;
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nzb_core::NzbError;

    #[test]
    fn domain_errors_map_to_client_statuses() {
        let cases = [
            (NzbError::JobNotFound("j".into()), 404, "job_not_found"),
            (
                NzbError::ServerNotFound("s".into()),
                404,
                "server_not_found",
            ),
            (NzbError::CategoryNotFound("c".into()), 404, "not_found"),
            (NzbError::InvalidNzb("x".into()), 400, "bad_request"),
            (NzbError::ParseError("x".into()), 400, "bad_request"),
            (NzbError::AdmissionConflict, 409, "admission_conflict"),
            (NzbError::Other("boom".into()), 500, "internal_error"),
        ];
        for (error, status, kind) in cases {
            let api = ApiError::from(error);
            assert_eq!(api.status().as_u16(), status);
            let json = serde_json::to_value(&api).unwrap();
            assert_eq!(json["error_kind"], kind);
            assert_eq!(json["status"], status);
        }
    }

    #[test]
    fn text_errors_are_classified_by_status() {
        let json = serde_json::to_value(ApiError::not_found("gone")).unwrap();
        assert_eq!(json["error_kind"], "not_found");
        let json = serde_json::to_value(ApiError::bad_request("bad")).unwrap();
        assert_eq!(json["error_kind"], "bad_request");
        let json = serde_json::to_value(ApiError::conflict("taken")).unwrap();
        assert_eq!(json["error_kind"], "conflict");
        assert_eq!(json["status"], 409);
        let json = serde_json::to_value(ApiError::precondition_failed("stale")).unwrap();
        assert_eq!(json["error_kind"], "precondition_failed");
        assert_eq!(json["status"], 412);
        let json = serde_json::to_value(ApiError::precondition_required()).unwrap();
        assert_eq!(json["error_kind"], "precondition_required");
        assert_eq!(json["status"], 428);
        let json = serde_json::to_value(ApiError::from((StatusCode::PAYLOAD_TOO_LARGE, "too big")))
            .unwrap();
        assert_eq!(json["error_kind"], "payload_too_large");
        assert_eq!(json["status"], 413);
    }

    #[test]
    fn fetch_errors_map_to_400_and_502() {
        let rejected = ApiError::url_rejected("URL scheme 'file' not allowed");
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
        let json = serde_json::to_value(&rejected).unwrap();
        assert_eq!(json["error_kind"], "url_rejected");
        assert_eq!(json["status"], 400);
        assert_eq!(json["human_readable"], "URL scheme 'file' not allowed");

        let upstream = ApiError::bad_gateway("URL returned HTTP 500");
        assert_eq!(upstream.status(), StatusCode::BAD_GATEWAY);
        let json = serde_json::to_value(&upstream).unwrap();
        assert_eq!(json["error_kind"], "bad_gateway");
        assert_eq!(json["status"], 502);
    }
}
